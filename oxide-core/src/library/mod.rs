//! Local media library: metadata model, NFO parsing, SQLite storage, scanning.
//!
//! - [`meta`] — [`MediaEntry`] / [`MediaKind`] data model;
//! - [`art`] — local cover-art (`*-poster.*`) lookup next to each file;
//! - [`nfo`] — Kodi-style `.nfo` XML sidecar parser;
//! - [`db`] — SQLite-backed [`Library`] store (rusqlite, bundled);
//! - [`scan`] — folder scanning + metadata merge into the store;
//! - [`tmdb`] — opt-in TMDB scraper ([`TmdbClient`]) that fills in missing
//!   metadata/artwork/NFOs when the user explicitly asks for it.
//!
//! Apart from the explicit, user-triggered TMDB scrape, everything here is
//! local-only: metadata comes from the files themselves (NFO sidecars,
//! embedded tags via `ffprobe`) — never from the network.

pub mod art;
pub mod db;
pub mod meta;
pub mod nfo;
pub mod scan;
pub mod tmdb;

pub use art::{IMAGE_EXTS, find_poster};

pub use db::{LibError, Library};
pub use meta::{MediaEntry, MediaKind};
pub use nfo::{NfoError, NfoMetadata, find_nfo, parse_nfo, read_nfo};
pub use scan::{
    AUDIO_EXTS, ScanReport, VIDEO_EXTS, rescan_all, rescan_all_with_progress, scan_into,
    scan_into_with_progress,
};
pub use tmdb::{
    ScrapeError, ScrapeOptions, ScrapeOutcome, ScrapeQuery, ScrapedMovie, TmdbClient,
    apply_scraped, query_for_entry, render_nfo, scrape_entry,
};
