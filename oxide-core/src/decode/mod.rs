//! Decode pipeline: metadata probing + sidecar video decoding.
//!
//! Oxide drives FFmpeg as an external process. This module wires that up:
//! [`ffmpeg`] locates the binaries, [`probe`] reads rich metadata via `ffprobe`,
//! and [`video`] streams decoded RGB24 frames out of a spawned `ffmpeg`.

pub mod audio;
pub mod ffmpeg;
pub mod playlist;
pub mod probe;
pub mod subtitle;
pub mod video;

pub use audio::{AudioPlayer, CHANNELS, SAMPLE_RATE};
pub use ffmpeg::{FFmpegBin, resolve};
pub use playlist::{load_playlist, parse_playlist};
pub use probe::{AudioTrackInfo, MediaInfo, SubtitleTrackInfo, probe};
pub use subtitle::{
    Cue, SubtitleTrack, find_subtitles, load_cues, load_embedded_cues, parse_subtitles,
};
pub use video::{MAX_DECODE_DIM, VideoDecoder, VideoFrame};

/// Build a [`std::process::Command`] for a console sidecar (`ffmpeg` /
/// `ffprobe`) that never opens or flashes a console window on Windows. Without
/// `CREATE_NO_WINDOW`, spawning a console-subsystem binary from this GUI app
/// pops up a terminal window (two per playback/seek: video + audio decode).
pub(crate) fn sidecar_command(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Normalise a requested playback speed: non-finite or non-positive values
/// mean normal speed, everything else is clamped to 0.25×–4× (the range
/// `atempo`/`fps` filter combinations used by the sidecars handle).
pub(crate) fn sanitize_speed(speed: f64) -> f64 {
    if speed.is_finite() && speed > 0.0 {
        speed.clamp(0.25, 4.0)
    } else {
        1.0
    }
}

/// Errors surfaced by the decode core.
#[derive(thiserror::Error, Debug)]
pub enum DecodeError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("unsupported or unreadable media: {0}")]
    Unsupported(String),
    #[error("audio error: {0}")]
    Audio(String),
}