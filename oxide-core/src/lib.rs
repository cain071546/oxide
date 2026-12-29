//! Oxide core — decode pipeline + library/metadata. No UI dependencies.
//!
//! This crate is intentionally UI-free so the decode + library logic can be
//! reused (and unit-tested) without pulling egui/wgpu into the dependency tree.

pub mod decode;
pub mod library;

pub use decode::{
    AudioPlayer, DecodeError, MediaInfo, VideoDecoder, VideoFrame,
    ffmpeg::{FFmpegBin, resolve},
    probe::probe,
};
pub use library::{
    LibError, Library, MediaEntry, MediaKind, ScanReport, ScrapeError, ScrapeOptions, ScrapedMovie,
    TmdbClient,
};