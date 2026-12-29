//! Sidecar video decoding.
//!
//! We spawn `ffmpeg … -f rawvideo -pix_fmt rgb24 -` and read decoded frames from
//! its stdout in a background thread. Frames are pushed into a bounded channel;
//! the UI drains it at the video's frame rate. Because the channel is bounded,
//! FFmpeg naturally stalls when the UI falls behind — backpressure replaces the
//! need for a manual clock.
//!
//! Output is packed **RGB24** (3 bytes/pixel), which maps cleanly onto egui's
//! `ColorImage::from_rgb`.

use std::io::Read;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use super::ffmpeg::FFmpegBin;
use super::DecodeError;

/// A single decoded video frame (packed RGB24).
#[derive(Debug, Clone)]
pub struct VideoFrame {
    /// Packed RGB bytes, `width * height * 3` long.
    pub rgb: Vec<u8>,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Zero-based sequence number (useful for position / seek bookkeeping).
    pub index: u64,
}

/// Total decoded-frame bytes buffered before backpressure (the pipe stalls).
/// Sized in bytes, not frames: a 1080p RGB frame is ~6 MB while a 720p one
/// is ~3 MB, so a flat frame count either starves 1080p (8 frames ≈ 330 ms
/// at 24 fps — one UI hitch and the picture stalls) or wastes memory at
/// 720p. ~48 MB ≈ 8×1080p frames but ~18×720p frames.
/// (The channel is bounded by frame *count*; see `frame_buffer_frames`.)
const FRAME_BUFFER_BYTES: usize = 48 * 1024 * 1024;
/// Never buffer fewer than this many frames, even for huge frames.
const FRAME_BUFFER_MIN: usize = 4;
/// Never buffer more than this many frames, even for tiny ones.
const FRAME_BUFFER_MAX: usize = 32;

/// Frames to buffer for a frame of `frame_bytes` backpressure-sized chunks.
fn frame_buffer_frames(frame_bytes: usize) -> usize {
    if frame_bytes == 0 {
        return FRAME_BUFFER_MIN;
    }
    (FRAME_BUFFER_BYTES / frame_bytes).clamp(FRAME_BUFFER_MIN, FRAME_BUFFER_MAX)
}

/// Longest output edge (pixels) for decoded frames. Each frame is converted
/// RGB→RGBA and uploaded to the GPU synchronously on the UI thread, so
/// frame *pixels* are the playback-jank budget: a 2560-wide frame cost
/// ~11 MB of conversion+upload per frame. 1920 keeps 1080p sources native
/// and caps 1440p/4K at a still-sharp-for-video size. Raise this if you
/// would rather have pixels than smoothness on a beefy GPU.
pub const MAX_DECODE_DIM: u32 = 1920;

/// Scale `(width, height)` down so the long edge fits [`MAX_DECODE_DIM`],
/// preserving aspect. Dimensions at or under the cap pass through unchanged.
fn scaled_dims(width: u32, height: u32) -> (u32, u32) {
    let longest = width.max(height);
    if longest == 0 || longest <= MAX_DECODE_DIM {
        return (width, height);
    }
    let scale = MAX_DECODE_DIM as f64 / longest as f64;
    let out_w = ((width as f64 * scale).round() as u32).max(2);
    let out_h = ((height as f64 * scale).round() as u32).max(2);
    (out_w, out_h)
}

/// A live video decode session.
pub struct VideoDecoder {
    rx: Receiver<VideoFrame>,
    child: Child,
    /// Output frame width (after downscaling, see [`MAX_DECODE_DIM`]).
    width: u32,
    /// Output frame height (after downscaling).
    height: u32,
    fps: f64,
    finished: bool,
    /// Frames fully read from the sidecar so far (for hwaccel fallback).
    emitted: Arc<AtomicU64>,
    /// Whether this session was spawned with `-hwaccel`.
    hwaccel: bool,
}

impl VideoDecoder {
    /// Spawn FFmpeg and begin decoding `path` into RGB24 frames.
    ///
    /// `width`/`height`/`fps` should come from [`super::probe::probe`]; they are
    /// used to size the frame buffer and pace playback. Frames larger than
    /// [`MAX_DECODE_DIM`] on the long edge are downscaled by the sidecar.
    /// `seek` is an optional start offset in seconds (fast input seek via `-ss`
    /// before `-i`). `hwaccel` optionally requests a hardware decoder
    /// (e.g. `"d3d11va"` on Windows); callers should retry with `None` if the
    /// session ends without emitting any frames. `speed` is the playback
    /// rate (1.0 = normal); the `fps` filter is scaled by it and the stored
    /// frame rate is the *effective* rate, so [`VideoDecoder::frame_duration`]
    /// matches what the pipe actually delivers.
    pub fn open(
        path: &std::path::Path,
        bin: &FFmpegBin,
        width: u32,
        height: u32,
        fps: f64,
        seek: Option<f64>,
        hwaccel: Option<&str>,
        speed: f64,
    ) -> Result<Self, DecodeError> {
        // A zero dimension would make frame_bytes 0: read_exact(0) succeeds
        // immediately forever and the reader thread would spin emitting
        // empty frames. Reject instead of spawning that loop.
        if width == 0 || height == 0 {
            return Err(DecodeError::Unsupported(format!(
                "invalid video dimensions {width}x{height}"
            )));
        }
        let speed = super::sanitize_speed(speed);
        let (out_w, out_h) = scaled_dims(width, height);
        let frame_bytes = (out_w as usize)
            .checked_mul(out_h as usize)
            .and_then(|v| v.checked_mul(3))
            .ok_or(DecodeError::Unsupported("frame too large".into()))?;

        let mut cmd = super::sidecar_command(&bin.ffmpeg);
        cmd.arg("-hide_banner")
            .arg("-loglevel").arg("error");
        if let Some(accel) = hwaccel {
            cmd.arg("-hwaccel").arg(accel);
        }
        if let Some(seek) = seek {
            cmd.arg("-ss").arg(format!("{seek:.6}"));
        }
        let needs_scale = (out_w, out_h) != (width, height);
        let cmd = cmd.arg("-i").arg(path).arg("-an"); // video only
        // Normalize to a constant frame rate at the probed average fps:
        // rawvideo pipes carry no timestamps, so the UI paces frames at a
        // fixed interval — for VFR sources (phone captures, screen
        // recordings) that lies. The `fps` filter drops/dupes in ffmpeg
        // (cheap, C-side) so the pipe really is CFR at the nominal rate.
        // No-op for CFR sources beyond ±1 frame of rounding.
        let mut filters: Vec<String> = Vec::new();
        if fps > 0.0 && fps.is_finite() {
            // Scale by playback speed: at 2× the pipe must deliver frames
            // at twice the rate for the UI's (scaled) pacing to stay live.
            filters.push(format!("fps={:.5}", fps * speed));
        }
        if needs_scale {
            filters.push(format!("scale={out_w}:{out_h}"));
        }
        let cmd = if filters.is_empty() {
            cmd
        } else {
            cmd.arg("-vf").arg(filters.join(","))
        };
        let mut child = cmd
            .arg("-f").arg("rawvideo")
            .arg("-pix_fmt").arg("rgb24")
            .arg("pipe:1") // explicit stdout
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| DecodeError::Unsupported(format!("spawn ffmpeg: {e}")))?;

        let stdout = child
            .stdout
            .take()
            .ok_or(DecodeError::Unsupported("no stdout".into()))?;

        let (tx, rx) = mpsc::sync_channel::<VideoFrame>(frame_buffer_frames(frame_bytes));
        let emitted = Arc::new(AtomicU64::new(0));
        let reader_emitted = emitted.clone();

        thread::spawn(move || {
            let mut reader = std::io::BufReader::with_capacity(1 << 20, stdout);
            let mut buf = vec![0u8; frame_bytes];
            let mut index = 0u64;
            loop {
                if reader.read_exact(&mut buf).is_err() {
                    break; // EOF / process ended
                }
                let frame = VideoFrame {
                    rgb: std::mem::replace(&mut buf, vec![0u8; frame_bytes]),
                    width: out_w,
                    height: out_h,
                    index,
                };
                index += 1;
                reader_emitted.fetch_add(1, Ordering::Relaxed);
                // Blocking send: applies backpressure when the UI is behind.
                if tx.send(frame).is_err() {
                    break; // receiver dropped
                }
            }
        });

        Ok(Self {
            rx,
            child,
            width: out_w,
            height: out_h,
            // Effective rate the pipe delivers (see the `fps` filter above).
            fps: if fps > 0.0 && fps.is_finite() {
                fps * speed
            } else {
                fps
            },
            finished: false,
            emitted,
            hwaccel: hwaccel.is_some(),
        })
    }

    /// Frame width in pixels.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Frame height in pixels.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Nominal frame rate.
    pub fn fps(&self) -> f64 {
        self.fps
    }

    /// Duration of one frame at this decoder's rate.
    pub fn frame_duration(&self) -> Duration {
        if self.fps > 0.0 {
            Duration::from_secs_f64(1.0 / self.fps)
        } else {
            Duration::from_secs_f64(1.0 / 30.0)
        }
    }

    /// Try to take the next decoded frame without blocking.
    ///
    /// Returns `None` when no frame is ready *yet* (the decoder thread may still
    /// be working). Use [`VideoDecoder::is_finished`] to tell "not yet" apart
    /// from " playback ended".
    pub fn try_recv_frame(&mut self) -> Option<VideoFrame> {
        match self.rx.try_recv() {
            Ok(frame) => Some(frame),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.finished = true;
                None
            }
        }
    }

    /// Whether the decode session has ended (EOF or receiver dropped).
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// Frames fully read from the sidecar so far. Zero (with `is_finished`)
    /// means the session never produced a picture — e.g. the requested
    /// hardware decoder is unavailable for this file.
    pub fn frames_emitted(&self) -> u64 {
        self.emitted.load(Ordering::Relaxed)
    }

    /// Whether this session was spawned with a `-hwaccel` decoder.
    pub fn uses_hwaccel(&self) -> bool {
        self.hwaccel
    }

    /// Force the underlying FFmpeg process to stop.
    pub fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.finished = true;
    }
}

impl Drop for VideoDecoder {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::super::ffmpeg::FFmpegBin;
    use super::{
        FRAME_BUFFER_MAX, FRAME_BUFFER_MIN, MAX_DECODE_DIM, VideoDecoder, frame_buffer_frames,
        scaled_dims,
    };
    use std::path::{Path, PathBuf};

    #[test]
    fn at_or_under_cap_is_unchanged() {
        assert_eq!(scaled_dims(640, 360), (640, 360));
        assert_eq!(scaled_dims(1920, 800), (1920, 800));
        assert_eq!(scaled_dims(1920, 1080), (1920, 1080));
        assert_eq!(scaled_dims(0, 0), (0, 0));
    }

    #[test]
    fn four_k_is_capped_preserving_aspect() {
        assert_eq!(scaled_dims(3840, 2160), (1920, 1080));
        assert_eq!(scaled_dims(2560, 1440), (1920, 1080));
        // Ultrawide: long edge is the width.
        assert_eq!(scaled_dims(3440, 1440), (MAX_DECODE_DIM, 804));
        // Just over the cap shrinks slightly, never below 2px.
        let (w, h) = scaled_dims(1921, 10);
        assert_eq!(w, MAX_DECODE_DIM);
        assert!(h >= 2);
    }

    #[test]
    fn zero_dimensions_are_rejected_without_spawning() {
        let bin = FFmpegBin {
            ffmpeg: PathBuf::from("definitely-missing-ffmpeg.exe"),
            ffprobe: None,
        };
        for (w, h) in [(0, 360), (640, 0), (0, 0)] {
            let err = VideoDecoder::open(Path::new("x.mp4"), &bin, w, h, 30.0, None, None, 1.0)
                .err()
                .expect("zero dimensions rejected");
            assert!(err.to_string().contains("dimensions"), "{err}");
        }
    }

    #[test]
    fn frame_buffer_is_byte_budgeted_and_clamped() {
        // 1080p RGB ≈ 6.2 MB → 8 frames; 720p ≈ 2.8 MB → 18.
        assert_eq!(frame_buffer_frames(1920 * 1080 * 3), 8);
        assert_eq!(frame_buffer_frames(1280 * 720 * 3), 18);
        // Absurd sizes clamp at the floor; tiny frames at the ceiling.
        assert_eq!(frame_buffer_frames(100 * 1024 * 1024), FRAME_BUFFER_MIN);
        assert_eq!(frame_buffer_frames(1024), FRAME_BUFFER_MAX);
        assert_eq!(frame_buffer_frames(0), FRAME_BUFFER_MIN);
    }
}