//! End-to-end decode verification against the generated sample clip.
//!
//! These tests exercise the real sidecar path (spawn ffmpeg, read frames) so the
//! decode pipeline is validated against actual decoded bytes, not just mocks.

use std::path::PathBuf;
use std::time::Duration;

use oxide_core::decode::ffmpeg::resolve;
use oxide_core::decode::probe::probe;
use oxide_core::decode::video::VideoDecoder;

/// Absolute path to the generated test clip (tools/testMedia/sample.mp4).
fn sample_clip() -> PathBuf {
    // CARGO_MANIFEST_DIR is oxide-core/, so the clip lives one level up in tools/.
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("..");
    p.push("tools");
    p.push("testMedia");
    p.push("sample.mp4");
    p
}

#[test]
fn resolve_finds_ffmpeg_binaries() {
    let bin = resolve().expect("ffmpeg should resolve via repo tools/ or PATH");
    assert!(bin.ffmpeg.exists(), "ffmpeg binary exists");
    assert!(
        bin.ffprobe.as_ref().map(|p| p.exists()).unwrap_or(true),
        "ffprobe binary exists (when resolved)"
    );
}

#[test]
fn probe_reads_sample_metadata() {
    let path = sample_clip();
    assert!(path.exists(), "sample clip present at {}", path.display());

    let bin = resolve().expect("ffmpeg resolves");
    let info = probe(&path, &bin);
    assert_eq!(info.width, 640, "width");
    assert_eq!(info.height, 360, "height");
    // 30 fps test pattern.
    assert!(info.fps > 29.0 && info.fps < 31.0, "fps ~ 30, got {}", info.fps);
    // 5 second clip.
    let dur = info.duration.expect("duration present");
    assert!(
        dur.as_secs_f64() > 4.5 && dur.as_secs_f64() < 5.5,
        "duration ~ 5s, got {dur:?}"
    );
}

#[test]
fn decode_emits_all_frames_at_correct_size() {
    let path = sample_clip();
    let bin = resolve().unwrap();
    let info = probe(&path, &bin);
    assert_eq!(info.width, 640);

    let mut dec = VideoDecoder::open(
        &path,
        &bin,
        info.width,
        info.height,
        info.fps,
        None,
        None,
        1.0,
    )
    .expect("decoder opens");

    let frame_bytes = (info.width as usize) * (info.height as usize) * 3;
    let mut count = 0u64;
    let mut first_rgb: Vec<u8> = Vec::new();

    // Drain with a deadline so a stuck decoder cannot hang the suite forever.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(frame) = dec.try_recv_frame() {
            assert_eq!(frame.rgb.len(), frame_bytes, "frame byte length");
            assert_eq!(frame.width, info.width);
            assert_eq!(frame.height, info.height);
            if count == 0 {
                first_rgb = frame.rgb.clone();
            }
            count += 1;
        } else if dec.is_finished() {
            break;
        } else if std::time::Instant::now() > deadline {
            panic!("decode stalled before finishing");
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    // 5s * 30fps = 150 frames (allow a small margin for encoder rounding).
    assert!(count >= 140 && count <= 160, "frame count ~150, got {count}");
    assert!(!first_rgb.is_empty(), "captured a first frame");
}

#[test]
fn seek_to_midpoint_produces_frames() {
    let path = sample_clip();
    let bin = resolve().unwrap();
    let info = probe(&path, &bin);
    assert_eq!(info.width, 640);

    // Seek to 2s (well within the 5s clip).
    let mut dec =
        VideoDecoder::open(&path, &bin, info.width, info.height, info.fps, Some(2.0), None, 1.0)
        .expect("decoder opens with seek");

    let frame_bytes = (info.width as usize) * (info.height as usize) * 3;
    let mut count = 0u64;
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(frame) = dec.try_recv_frame() {
            assert_eq!(frame.rgb.len(), frame_bytes);
            count += 1;
        } else if dec.is_finished() {
            break;
        } else if std::time::Instant::now() > deadline {
            panic!("seek decode stalled");
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    // From a 2s seek of a 5s clip we expect roughly (5-2)*30 = 90 frames.
    assert!(count >= 80 && count <= 100, "seek frame count ~90, got {count}");
}

#[test]
fn probe_and_extract_embedded_subtitle_tracks() {
    let bin = resolve().expect("ffmpeg resolves");
    let dir = tempfile::tempdir().expect("tempdir");
    let out = dir.path().join("with_subs.mkv");
    let srt = sample_clip().with_file_name("sample.srt");
    assert!(srt.is_file(), "srt fixture present at {}", srt.display());

    // Mux the sample clip with the SRT as an embedded English subtitle
    // track (marked default, like a typical release MKV).
    let status = std::process::Command::new(&bin.ffmpeg)
        .args(["-y", "-loglevel", "error", "-i"])
        .arg(sample_clip())
        .arg("-i")
        .arg(&srt)
        .args(["-map", "0", "-map", "1:0", "-c", "copy", "-c:s", "srt"])
        .args(["-metadata:s:s:0", "language=eng"])
        .args(["-disposition:s:0", "default"])
        .arg(&out)
        .status()
        .expect("ffmpeg runs");
    assert!(status.success(), "fixture mux succeeded");

    let info = probe(&out, &bin);
    assert!(info.has_video && info.has_audio, "base streams survive the mux");
    assert_eq!(info.subtitle_tracks.len(), 1, "one embedded subtitle track");
    let track = &info.subtitle_tracks[0];
    assert_eq!(track.codec, "subrip");
    assert_eq!(track.language.as_deref(), Some("eng"));
    assert!(track.is_default, "disposition.default read from the probe");
    assert!(!track.is_forced);
    assert!(
        track.label(0).contains("eng") && track.label(0).contains("subrip"),
        "label: {}",
        track.label(0)
    );

    // Extraction converts the stream to cues with absolute timings.
    let cues = oxide_core::decode::load_embedded_cues(&out, &bin, track.index)
        .expect("embedded cues extract");
    assert_eq!(cues.len(), 2, "both fixture cues: {cues:?}");
    assert_eq!(cues[0].start, Duration::from_millis(500));
    assert!(cues[0].text.contains("Subtitle overlay test"));
    assert_eq!(cues[1].text, "Second cue line.");

    // A bogus stream index fails cleanly instead of hanging/erroring raw.
    assert!(
        oxide_core::decode::load_embedded_cues(&out, &bin, 99).is_err(),
        "out-of-range stream index is an error"
    );
}

#[test]
fn probe_ignores_attached_pic_cover_art() {
    // A FLAC with embedded cover art carries a mjpeg "video" stream flagged
    // attached_pic. Probing must not report it as video (the player would
    // try to play a still image as a 1-frame movie, and library cards would
    // claim a resolution for an audio track).
    let bin = resolve().expect("ffmpeg resolves");
    let audio = sample_clip().with_file_name("tune.flac");
    let poster = sample_clip()
        .parent()
        .expect("testMedia dir")
        .join("library")
        .join("Sample Film (2024)")
        .join("sample-poster.jpg");
    assert!(audio.is_file(), "audio fixture present at {}", audio.display());
    assert!(poster.is_file(), "poster fixture present at {}", poster.display());

    let dir = tempfile::tempdir().expect("tempdir");
    let out = dir.path().join("cover.flac");
    let status = std::process::Command::new(&bin.ffmpeg)
        .args(["-y", "-loglevel", "error", "-i"])
        .arg(&audio)
        .arg("-i")
        .arg(&poster)
        .args(["-map", "0:a", "-map", "1:v", "-c:a", "flac", "-c:v", "mjpeg"])
        .arg("-disposition:v")
        .arg("attached_pic")
        .arg(&out)
        .status()
        .expect("ffmpeg runs");
    assert!(status.success(), "fixture encode succeeded");
    // Sanity: ffprobe really sees a video stream, so the assertion below is
    // about the disposition filter, not a missing stream.
    let raw = std::process::Command::new(bin.ffprobe.as_ref().expect("ffprobe"))
        .args(["-v", "error", "-show_entries", "stream=codec_type", "-of", "csv"])
        .arg(&out)
        .output()
        .expect("ffprobe runs");
    let raw = String::from_utf8_lossy(&raw.stdout);
    assert!(raw.contains("video"), "fixture has a video stream:\n{raw}");

    let info = probe(&out, &bin);
    assert!(info.has_audio, "cover-art FLAC reports its audio");
    assert!(!info.has_video, "attached pic is not video");
    assert_eq!(info.width, 0);
    assert_eq!(info.height, 0);
}