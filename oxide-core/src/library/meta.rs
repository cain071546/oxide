//! Library data model: entry kinds and the merged metadata entry.

use std::path::PathBuf;

/// What kind of media a library entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MediaKind {
    /// A film or other standalone video.
    #[default]
    Movie,
    /// An episode of a series (NFO `<episodedetails>`).
    Episode,
    /// A music track / audio file.
    Audio,
}

impl MediaKind {
    /// Stable string used in the database.
    pub fn as_db(self) -> &'static str {
        match self {
            MediaKind::Movie => "movie",
            MediaKind::Episode => "episode",
            MediaKind::Audio => "audio",
        }
    }

    /// Parse the database representation (unknown values become `None`).
    pub fn from_db(s: &str) -> Option<Self> {
        match s {
            "movie" => Some(MediaKind::Movie),
            "episode" => Some(MediaKind::Episode),
            "audio" => Some(MediaKind::Audio),
            _ => None,
        }
    }

    /// Short human label for the UI.
    pub fn label(self) -> &'static str {
        match self {
            MediaKind::Movie => "movie",
            MediaKind::Episode => "episode",
            MediaKind::Audio => "track",
        }
    }
}

/// One library item: file facts (from `probe`) merged with metadata
/// (NFO sidecar first, then embedded tags, then the filename).
#[derive(Debug, Clone, Default)]
pub struct MediaEntry {
    /// Database row id (`0` when not stored yet).
    pub id: i64,
    /// Absolute path to the media file.
    pub path: PathBuf,
    /// Movie / episode / audio.
    pub kind: MediaKind,
    /// Display title.
    pub title: String,
    /// Release year, if known.
    pub year: Option<i32>,
    /// Plot / description.
    pub plot: Option<String>,
    /// Genres (already split into individual names).
    pub genres: Vec<String>,
    /// Rating on a 0–10 scale (from NFO).
    pub rating: Option<f64>,
    /// Runtime in seconds (NFO runtime, in minutes, converted).
    pub runtime_secs: Option<u32>,
    /// Actual media duration probed from the file.
    pub duration_secs: Option<f64>,
    /// Video width in pixels (0 if none).
    pub width: u32,
    /// Video height in pixels (0 if none).
    pub height: u32,
    /// Whether the file has a video stream.
    pub has_video: bool,
    /// Whether the file has an audio stream.
    pub has_audio: bool,
    /// File size in bytes.
    pub size_bytes: u64,
    /// File modification time (Unix seconds).
    pub mtime: i64,
    /// When the entry was first added to the library (Unix seconds).
    pub added_at: i64,
    /// TMDB movie id, set once the entry has been scraped (None = never).
    pub tmdb_id: Option<u64>,
    /// When the entry was last scraped from TMDB (Unix seconds; 0 = never).
    pub scraped_at: i64,
}

impl MediaEntry {
    /// Duration in seconds: probed duration, else NFO runtime.
    pub fn effective_duration_secs(&self) -> Option<f64> {
        self.duration_secs
            .or_else(|| self.runtime_secs.map(|s| s as f64))
    }

    /// Whether this entry changed on disk compared to `self`'s stored facts.
    pub fn is_same_file(&self, size_bytes: u64, mtime: i64) -> bool {
        self.size_bytes == size_bytes && self.mtime == mtime
    }

    /// Lowercase haystack used for in-memory search filtering.
    pub fn matches(&self, needle_lower: &str) -> bool {
        if needle_lower.is_empty() {
            return true;
        }
        self.title.to_lowercase().contains(needle_lower)
            || self
                .genres
                .iter()
                .any(|g| g.to_lowercase().contains(needle_lower))
            || self
                .year
                .map(|y| y.to_string().contains(needle_lower))
                .unwrap_or(false)
    }
}
