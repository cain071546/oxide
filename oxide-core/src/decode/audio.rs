//! Sidecar audio playback: a rodio `Sink` fed by an `ffmpeg` PCM sidecar.
//!
//! Mirrors the video strategy: spawn `ffmpeg … -vn -ar 48000 -ac 2 -f f32le pipe:1`,
//! read raw interleaved `f32` PCM from its stdout in a background thread, and push
//! it into a bounded channel. A custom rodio [`Source`] (`PcmSource`) drains that
//! channel so rodio's resampler and the sound card's real-time clock pace playback.
//!
//! Seeking restarts the sidecar (rodio's `try_seek` is `NotSupported` for custom
//! sources), exactly like the video decoder does. `Sink::clear()` removes the old
//! source synchronously before a fresh sidecar is appended, so restart-on-seek is
//! race-free.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use rodio::{OutputStream, Sink, Source};

use super::ffmpeg::FFmpegBin;
use super::DecodeError;

/// PCM sample rate we ask `ffmpeg` to output (Hz). rodio resamples to the device.
pub const SAMPLE_RATE: u32 = 48_000;

/// PCM channel count we ask `ffmpeg` to output (stereo, interleaved L,R,…).
pub const CHANNELS: u16 = 2;

/// Number of PCM chunks buffered between the feeder thread and rodio.
/// Each chunk is 512 stereo frames (~11 ms), so 32 ≈ 340 ms of cushion —
/// enough to ride out feeder/scheduler hiccups without audible gaps, at
/// trivial memory cost. (Buffer *capacity*, not prefill: startup latency
/// is unchanged.)
const PCM_BUFFER: usize = 32;

/// Bytes read from the sidecar per chunk (1024 `f32` samples = 512 stereo frames).
const READ_CHUNK: usize = 4096;

/// One interleaved PCM chunk: `L,R,L,R,…` as `f32` samples.
type Chunk = Vec<f32>;

/// A rodio [`Source`] that yields interleaved `f32` PCM pulled from the feeder.
struct PcmSource {
    /// Channel from the feeder; `recv()` blocks when empty. Dropping it lets the
    /// feeder thread notice (send error) and exit.
    rx: Receiver<Chunk>,
    /// Samples of the chunk currently being drained.
    current: std::vec::IntoIter<f32>,
    /// Total interleaved samples delivered so far (shared with the player).
    played: Arc<AtomicU64>,
}

impl PcmSource {
    fn new(rx: Receiver<Chunk>, played: Arc<AtomicU64>) -> Self {
        Self {
            rx,
            current: Vec::new().into_iter(),
            played,
        }
    }

    /// Take the next sample from the current chunk or pull a fresh chunk.
    fn pull(&mut self) -> Option<f32> {
        loop {
            if let Some(sample) = self.current.next() {
                return Some(sample);
            }
            let chunk = self.rx.recv().ok()?;
            self.current = chunk.into_iter();
        }
    }
}

impl Source for PcmSource {
    fn current_frame_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> u16 {
        CHANNELS
    }

    fn sample_rate(&self) -> u32 {
        SAMPLE_RATE
    }

    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

impl Iterator for PcmSource {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        let sample = self.pull()?;
        self.played.fetch_add(1, Ordering::Relaxed);
        Some(sample)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (0, None)
    }
}

/// A live audio playback session: an output stream, a sink, and a PCM sidecar.
pub struct AudioPlayer {
    /// Kept alive for as long as the sink should be audible.
    _stream: OutputStream,
    /// rodio's mixer control for the current source.
    sink: Sink,
    /// The currently running `ffmpeg` PCM sidecar.
    child: Option<Child>,
    /// Media file being played (needed to respawn the sidecar on seek).
    path: PathBuf,
    /// Resolved FFmpeg binaries (needed to respawn the sidecar on seek).
    bin: FFmpegBin,
    /// Interleaved samples delivered by the *current* source (reset on seek).
    played: Arc<AtomicU64>,
    /// Playback offset (seconds) of the current source's first sample.
    anchor: f64,
    /// Total duration of the media, if known.
    duration: Option<Duration>,
    /// Whether the sink is currently unpaused.
    playing: bool,
    /// Absolute container stream index of the selected audio track
    /// (`None` = ffmpeg's default audio stream).
    track_index: Option<usize>,
    /// Playback rate (1.0 = normal). The sidecar applies it with `atempo`
    /// (pitch-preserving), and [`AudioPlayer::position`] scales the
    /// delivered-sample count by it.
    speed: f64,
}

impl AudioPlayer {
    /// Create the output stream and start playing `path`'s audio from `seek`.
    ///
    /// `track_index` selects an audio stream by absolute container index
    /// (see [`super::probe::AudioTrackInfo`]); `None` lets ffmpeg pick its
    /// default audio stream.
    pub fn open(
        path: &Path,
        bin: &FFmpegBin,
        duration: Option<Duration>,
        seek: Option<f64>,
        track_index: Option<usize>,
        speed: f64,
    ) -> Result<Self, DecodeError> {
        Self::open_inner(path, bin, duration, seek, track_index, speed, true)
    }

    /// Like [`AudioPlayer::open`], but the sink starts paused. Transactional
    /// callers that spawn a replacement player before tearing the old one
    /// down (track/file switches) use this so the new file cannot blip
    /// audibly over the outgoing stream during the swap window; they call
    /// [`AudioPlayer::play`] once the swap is committed.
    pub fn open_paused(
        path: &Path,
        bin: &FFmpegBin,
        duration: Option<Duration>,
        seek: Option<f64>,
        track_index: Option<usize>,
        speed: f64,
    ) -> Result<Self, DecodeError> {
        Self::open_inner(path, bin, duration, seek, track_index, speed, false)
    }

    fn open_inner(
        path: &Path,
        bin: &FFmpegBin,
        duration: Option<Duration>,
        seek: Option<f64>,
        track_index: Option<usize>,
        speed: f64,
        autoplay: bool,
    ) -> Result<Self, DecodeError> {
        let (stream, handle) = OutputStream::try_default()
            .map_err(|e| DecodeError::Audio(format!("no audio output device: {e}")))?;
        let sink = Sink::try_new(&handle)
            .map_err(|e| DecodeError::Audio(format!("cannot open audio output: {e}")))?;

        let mut player = Self {
            _stream: stream,
            sink,
            child: None,
            path: path.to_path_buf(),
            bin: bin.clone(),
            played: Arc::new(AtomicU64::new(0)),
            anchor: seek.unwrap_or(0.0).max(0.0),
            duration,
            playing: false,
            track_index,
            speed: super::sanitize_speed(speed),
        };
        player.start_source(seek)?;
        if autoplay {
            player.play();
        } else {
            // A fresh rodio sink starts unpaused; make the paused start
            // explicit so nothing is heard before the caller commits.
            player.sink.pause();
        }
        Ok(player)
    }

    /// Spawn the PCM sidecar and append a fresh [`PcmSource`] to the sink.
    fn start_source(&mut self, seek: Option<f64>) -> Result<(), DecodeError> {
        let child = spawn_sidecar(&self.path, &self.bin, seek, self.track_index, self.speed)?;
        self.attach_source(child)
    }

    /// Take ownership of an already-spawned sidecar: wire its stdout to a
    /// feeder thread and append a fresh [`PcmSource`] to the sink.
    fn attach_source(&mut self, mut child: Child) -> Result<(), DecodeError> {
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| DecodeError::Audio("sidecar has no stdout".into()))?;
        self.child = Some(child);

        let (tx, rx) = mpsc::sync_channel::<Chunk>(PCM_BUFFER);
        spawn_feeder(stdout, tx);

        let played = Arc::new(AtomicU64::new(0));
        self.played = played.clone();
        self.sink.append(PcmSource::new(rx, played));
        Ok(())
    }

    /// Kill the current sidecar (if any) and block until its source is removed.
    fn stop_source(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        // `clear()` blocks until the old source is dropped from the mixer, then
        // pauses the sink — so append + `play()` below is race-free.
        self.sink.clear();
    }

    /// Start or resume audio playback.
    pub fn play(&mut self) {
        if !self.playing {
            self.playing = true;
            self.sink.play();
        }
    }

    /// Pause audio playback (position stays frozen while paused).
    pub fn pause(&mut self) {
        if self.playing {
            self.playing = false;
            self.sink.pause();
        }
    }

    /// Stop the sidecar and silence the sink. The player is not reusable after.
    pub fn stop(&mut self) {
        self.playing = false;
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.sink.stop();
    }

    /// Restart the sidecar at `t` seconds and keep the current play/pause state.
    ///
    /// The replacement sidecar is spawned *before* the current one is torn
    /// down, so a spawn failure leaves the playing source (and position)
    /// completely untouched instead of stranding the player silent at the
    /// seek target with no source attached.
    pub fn seek_to(&mut self, t: f64) -> Result<(), DecodeError> {
        let t = t.max(0.0);
        let child = spawn_sidecar(&self.path, &self.bin, Some(t), self.track_index, self.speed)?;
        self.stop_source();
        self.anchor = t;
        match self.attach_source(child) {
            Ok(()) => {
                if self.playing {
                    self.sink.play();
                }
                Ok(())
            }
            Err(e) => {
                self.playing = false;
                Err(e)
            }
        }
    }

    /// Switch to another audio track (absolute container stream index),
    /// restarting the sidecar at the current position and keeping the
    /// play/pause state. On failure the previous track stays selected.
    pub fn set_track(&mut self, track_index: Option<usize>) -> Result<(), DecodeError> {
        if self.track_index == track_index {
            return Ok(());
        }
        let pos = self.position();
        let previous = self.track_index;
        self.track_index = track_index;
        if let Err(e) = self.seek_to(pos) {
            self.track_index = previous;
            return Err(e);
        }
        Ok(())
    }

    /// Absolute container stream index of the current audio track, if a
    /// specific one was selected.
    pub fn track_index(&self) -> Option<usize> {
        self.track_index
    }

    /// Current playback rate (1.0 = normal).
    pub fn speed(&self) -> f64 {
        self.speed
    }

    /// Seek to `t` seconds *and* switch to playback rate `speed` in one
    /// respawn, keeping the play/pause state. On failure the previous
    /// rate (and the playing source) stay in effect. Unlike calling
    /// [`AudioPlayer::seek_to`] and [`AudioPlayer::set_speed`] separately,
    /// both streams restart at exactly `t`, so no A/V offset creeps in
    /// from the time the first respawn took.
    pub fn seek_to_at_speed(&mut self, t: f64, speed: f64) -> Result<(), DecodeError> {
        let speed = super::sanitize_speed(speed);
        let previous = self.speed;
        self.speed = speed;
        if let Err(e) = self.seek_to(t) {
            self.speed = previous;
            return Err(e);
        }
        Ok(())
    }

    /// Change the playback rate, restarting the sidecar at the current
    /// position with `atempo` (pitch is preserved) and keeping the
    /// play/pause state. On failure the previous rate stays in effect.
    pub fn set_speed(&mut self, speed: f64) -> Result<(), DecodeError> {
        let speed = super::sanitize_speed(speed);
        if (self.speed - speed).abs() < f64::EPSILON {
            return Ok(());
        }
        let pos = self.position();
        let previous = self.speed;
        self.speed = speed;
        if let Err(e) = self.seek_to(pos) {
            self.speed = previous;
            Err(e)
        } else {
            Ok(())
        }
    }

    /// Set output volume (`0.0` = silent, `1.0` = unity), clamped to that
    /// range so a caller bug cannot push the sink into distortion.
    pub fn set_volume(&mut self, volume: f32) {
        let volume = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.sink.set_volume(volume);
    }

    /// Playback position in seconds. At a playback rate other than 1.0 the
    /// sidecar delivers proportionally fewer/more samples per media second
    /// (`atempo`), so the delivered-sample count is scaled back by the rate.
    pub fn position(&self) -> f64 {
        let frames = self.played.load(Ordering::Relaxed) as f64
            / (SAMPLE_RATE as f64 * CHANNELS as f64);
        let pos = self.anchor + frames * self.speed;
        match self.duration {
            Some(d) => pos.min(d.as_secs_f64()),
            None => pos,
        }
    }

    /// Whether the sink is currently unpaused.
    pub fn is_playing(&self) -> bool {
        self.playing
    }

    /// True once the sink ran dry (source reached EOF or was stopped).
    pub fn is_finished(&self) -> bool {
        self.sink.empty()
    }

    /// Media duration, if known.
    pub fn duration(&self) -> Option<Duration> {
        self.duration
    }
}

impl Drop for AudioPlayer {
    fn drop(&mut self) {
        self.playing = false;
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Spawn `ffmpeg` decoding the file's audio to raw 48 kHz stereo `f32le` on stdout.
///
/// With `track_index` set, only that container stream (`-map 0:<index>`) is
/// decoded; otherwise ffmpeg picks its default audio stream.
fn spawn_sidecar(
    path: &Path,
    bin: &FFmpegBin,
    seek: Option<f64>,
    track_index: Option<usize>,
    speed: f64,
) -> Result<Child, DecodeError> {
    let mut cmd = super::sidecar_command(&bin.ffmpeg);
    cmd.arg("-hide_banner").arg("-loglevel").arg("error");
    if let Some(seek) = seek {
        cmd.arg("-ss").arg(format!("{seek:.6}"));
    }
    cmd.arg("-i").arg(path).arg("-vn"); // audio only
    if let Some(index) = track_index {
        cmd.arg("-map").arg(format!("0:{index}"));
    }
    let speed = super::sanitize_speed(speed);
    if (speed - 1.0).abs() > f64::EPSILON {
        cmd.arg("-af").arg(atempo_chain(speed));
    }
    cmd.arg("-ar").arg(SAMPLE_RATE.to_string())
        .arg("-ac").arg(CHANNELS.to_string())
        .arg("-f").arg("f32le")
        .arg("pipe:1") // explicit stdout
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(Stdio::null());
    cmd.spawn()
        .map_err(|e| DecodeError::Audio(format!("spawn ffmpeg: {e}")))
}

/// Build an `atempo` filter chain for `speed`. A single `atempo` accepts
/// 0.5–2.0, so rates outside that are decomposed into factors inside it
/// (4.0 = 2.0×2.0, 0.25 = 0.5×0.5). `speed` is sanitised by the caller.
fn atempo_chain(speed: f64) -> String {
    let mut stages = Vec::new();
    let mut remaining = speed;
    while remaining > 2.0 {
        stages.push("atempo=2.0".to_string());
        remaining /= 2.0;
    }
    while remaining < 0.5 {
        stages.push("atempo=0.5".to_string());
        remaining /= 0.5;
    }
    stages.push(format!("atempo={remaining:.5}"));
    stages.join(",")
}

/// Background thread: read `f32le` bytes from `stdout`, batch them, and send
/// chunks into the bounded channel (blocking send = natural backpressure).
fn spawn_feeder(stdout: impl Read + Send + 'static, tx: SyncSender<Chunk>) {
    thread::spawn(move || {
        let mut reader = std::io::BufReader::with_capacity(1 << 20, stdout);
        let mut buf = vec![0u8; READ_CHUNK];
        let mut pending: Vec<u8> = Vec::with_capacity(READ_CHUNK + 4);
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) | Err(_) => break, // EOF or pipe closed
                Ok(n) => n,
            };
            pending.extend_from_slice(&buf[..n]);

            // Only whole `f32`s can be decoded; carry a partial sample over.
            let full = pending.len() - (pending.len() % 4);
            if full == 0 {
                continue;
            }
            let mut samples = Vec::with_capacity(full / 4);
            for bytes in pending[..full].chunks_exact(4) {
                samples.push(f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
            }
            pending.drain(..full);

            if tx.send(samples).is_err() {
                break; // receiver dropped (seek / stop): nothing left to feed
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn tune_fixture() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("tools")
            .join("testMedia")
            .join("tune.flac")
    }

    /// Poll `f` until it returns true or `timeout` elapses.
    fn wait_until(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if f() {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        f()
    }

    #[test]
    fn atempo_chains_stay_inside_single_filter_limits() {
        assert_eq!(atempo_chain(1.5), "atempo=1.50000");
        assert_eq!(atempo_chain(0.75), "atempo=0.75000");
        assert_eq!(atempo_chain(2.0), "atempo=2.00000");
        assert_eq!(atempo_chain(4.0), "atempo=2.0,atempo=2.00000");
        assert_eq!(atempo_chain(3.0), "atempo=2.0,atempo=1.50000");
        assert_eq!(atempo_chain(0.25), "atempo=0.5,atempo=0.50000");
        assert_eq!(atempo_chain(0.3), "atempo=0.5,atempo=0.60000");
    }

    #[test]
    fn failed_seek_and_track_switch_keep_the_playing_source() {
        let bin = super::super::ffmpeg::resolve().expect("ffmpeg resolves");
        let mut player =
            AudioPlayer::open(&tune_fixture(), &bin, None, None, None, 1.0).expect("audio opens");
        assert!(wait_until(Duration::from_secs(3), || player.position() > 0.2));

        // Break respawning: every sidecar spawn now fails at exec time.
        player.bin.ffmpeg = PathBuf::from("definitely-missing-ffmpeg.exe");

        let before = player.position();
        assert!(player.seek_to(3.0).is_err(), "seek reports the spawn failure");
        assert!(player.is_playing(), "still playing after failed seek");
        assert!(
            wait_until(Duration::from_secs(3), || player.position() > before + 0.15),
            "position keeps advancing from {} (got {})",
            before,
            player.position()
        );

        assert!(player.set_track(Some(7)).is_err(), "track switch reports failure");
        assert_eq!(player.track_index(), None, "previous track stays selected");
        assert!(player.is_playing(), "still playing after failed track switch");
        player.stop();
    }
}
