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
    /// Season number for episodes (`None` for movies/audio).
    pub season: Option<u32>,
    /// Episode number for episodes (`None` for movies/audio).
    pub episode: Option<u32>,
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
    /// Modification time of the NFO sidecar at scan time, in Unix
    /// *nanoseconds* (0 = no NFO sidecar existed). Together with
    /// `nfo_size_bytes` this lets a rescan notice NFO-only edits — a
    /// sidecar rewritten while the media file itself is untouched —
    /// without re-probing every file that has a sidecar. (Nanoseconds,
    /// unlike the media `mtime` in seconds, so a same-second edit with
    /// the same length is still detected.)
    pub nfo_mtime: i64,
    /// Size in bytes of the NFO sidecar at scan time (0 = none).
    pub nfo_size_bytes: i64,
    /// Whether the viewer has finished this item (set on natural end,
    /// cleared when a new in-progress position is saved or via the UI's
    /// "mark as not watched"). Runtime state loaded from the settings
    /// table by `Library::all`/`find_by_path`, not a media column.
    pub watched: bool,
    /// Saved resume position in seconds, when mid-watch (`None` = not in
    /// progress). Same settings-table provenance as `watched`.
    pub progress_secs: Option<f64>,
    /// Unix seconds of the last progress save / finish (0 = never played
    /// in a tracked session). Orders the Continue Watching shelf.
    pub last_played_at: i64,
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

    /// Like [`MediaEntry::is_same_file`], but also requires the NFO sidecar
    /// fingerprint (mtime in nanoseconds + size) to be unchanged, so an
    /// edited, added or deleted `.nfo` next to an untouched media file is
    /// not skipped by the incremental scan.
    pub fn is_same_file_and_nfo(
        &self,
        size_bytes: u64,
        mtime: i64,
        nfo_mtime: i64,
        nfo_size_bytes: i64,
    ) -> bool {
        self.is_same_file(size_bytes, mtime)
            && self.nfo_mtime == nfo_mtime
            && self.nfo_size_bytes == nfo_size_bytes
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
