//! Folder scanning: discover media files and merge their metadata.
//!
//! For every media file three sources are combined, in decreasing priority:
//! 1. the Kodi `.nfo` sidecar (title, year, plot, genres, rating, runtime);
//! 2. embedded container tags read by `ffprobe` (title, genre, date, comment);
//! 3. the filename (title fallback).
//!
//! File facts (duration, resolution, stream presence, size, mtime) always come
//! from the probe / filesystem. Files whose size and mtime — and whose NFO
//! sidecar's mtime/size — did not change since the last scan are skipped
//! without spawning `ffprobe`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::UNIX_EPOCH;

use super::db::Library;
use super::meta::{MediaEntry, MediaKind};
use super::nfo::{find_nfo, read_nfo};
use crate::decode::FFmpegBin;
use crate::decode::probe::probe;

/// Video file extensions the scanner recognises (lowercase, no dot).
pub const VIDEO_EXTS: &[&str] = &[
    "mp4", "mkv", "avi", "mov", "webm", "wmv", "m4v", "mpg", "mpeg", "ts", "mts", "m2ts", "flv",
    "ogv", "vob", "asf", "f4v", "divx", "3g2", "3gp",
];

/// Audio file extensions the scanner recognises (lowercase, no dot).
pub const AUDIO_EXTS: &[&str] = &[
    "mp3", "flac", "wav", "ogg", "opus", "m4a", "aac", "wma", "aiff", "aif", "alac", "ape", "wv",
    "dsf",
];

/// Whether `ext` (lowercase, no dot) is a recognised video extension.
pub fn is_video_ext(ext: &str) -> bool {
    VIDEO_EXTS.contains(&ext)
}

/// Whether `ext` (lowercase, no dot) is a recognised audio extension.
pub fn is_audio_ext(ext: &str) -> bool {
    AUDIO_EXTS.contains(&ext)
}

/// What one scan pass did.
#[derive(Debug, Clone, Default)]
pub struct ScanReport {
    /// Media files found under the scanned root(s).
    pub found: usize,
    /// Files newly added to the library.
    pub added: usize,
    /// Existing entries whose file changed and were re-probed.
    pub updated: usize,
    /// Files unchanged since the last scan (skipped without probing).
    pub skipped: usize,
    /// Entries removed because their file disappeared (full rescan only).
    pub removed: usize,
    /// The scan stopped early because cancellation was requested. A
    /// cancelled rescan does not prune missing entries (unvisited folders
    /// would look "missing").
    pub cancelled: bool,
    /// Non-fatal per-file problems (unreadable, bad NFO, unprobeable).
    pub errors: Vec<String>,
}

impl ScanReport {
    /// Fold another report's counters into this one (used by `rescan_all`).
    fn merge(&mut self, other: ScanReport) {
        self.found += other.found;
        self.added += other.added;
        self.updated += other.updated;
        self.skipped += other.skipped;
        self.removed += other.removed;
        self.cancelled |= other.cancelled;
        self.errors.extend(other.errors);
    }

    /// One-line human summary for the status bar.
    pub fn summary(&self) -> String {
        let mut s = format!(
            "{} added, {} updated, {} unchanged",
            self.added, self.updated, self.skipped
        );
        if self.removed > 0 {
            s.push_str(&format!(", {} removed", self.removed));
        }
        if !self.errors.is_empty() {
            s.push_str(&format!(", {} problems", self.errors.len()));
        }
        s
    }
}

/// Scan `root` recursively and upsert every discovered media file into `lib`.
pub fn scan_into(lib: &mut Library, root: &Path, bin: &FFmpegBin) -> ScanReport {
    scan_into_with_progress(lib, root, bin, &mut |_| {}, &AtomicBool::new(false))
}

/// Like [`scan_into`], but reports each media file just before it is probed
/// (`progress`) and stops promptly when `cancel` is set — both exist so a
/// caller on a background thread can keep a UI responsive and cancellable
/// while a large tree is probed file by file.
pub fn scan_into_with_progress(
    lib: &mut Library,
    root: &Path,
    bin: &FFmpegBin,
    progress: &mut dyn FnMut(&Path),
    cancel: &AtomicBool,
) -> ScanReport {
    let mut report = ScanReport::default();
    // Follow symlinked files and folders: libraries built from symlinks
    // (common for "all in one place" collections) used to be skipped
    // silently because a symlink's own file type is neither file nor dir.
    // WalkDir reports link loops as errors instead of looping forever.
    for dirent in walkdir::WalkDir::new(root).follow_links(true) {
        if cancel.load(Ordering::Relaxed) {
            report.cancelled = true;
            break;
        }
        let dirent = match dirent {
            Ok(d) => d,
            Err(e) => {
                // Unreadable subtrees used to be skipped silently; surface
                // them as problems instead of a mysteriously short scan.
                let where_ = e
                    .path()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| root.display().to_string());
                report.errors.push(format!("{where_}: {e}"));
                continue;
            }
        };
        if !dirent.file_type().is_file() {
            continue;
        }
        let path = dirent.path();
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if !is_video_ext(&ext) && !is_audio_ext(&ext) {
            continue;
        }
        report.found += 1;
        progress(path);
        scan_one(lib, path, &ext, bin, &mut report);
    }
    report
}

/// Rescan every registered folder, then drop entries whose file disappeared.
pub fn rescan_all(lib: &mut Library, folders: &[PathBuf], bin: &FFmpegBin) -> ScanReport {
    rescan_all_with_progress(lib, folders, bin, &mut |_| {}, &AtomicBool::new(false))
}

/// [`rescan_all`] with per-file progress and cancellation (see
/// [`scan_into_with_progress`]). A cancelled rescan leaves the library as-is
/// apart from the entries already upserted — in particular it never prunes.
pub fn rescan_all_with_progress(
    lib: &mut Library,
    folders: &[PathBuf],
    bin: &FFmpegBin,
    progress: &mut dyn FnMut(&Path),
    cancel: &AtomicBool,
) -> ScanReport {
    let mut report = ScanReport::default();
    for root in folders {
        if cancel.load(Ordering::Relaxed) {
            report.cancelled = true;
            break;
        }
        report.merge(scan_into_with_progress(lib, root, bin, progress, cancel));
        if report.cancelled {
            break;
        }
    }
    if !report.cancelled {
        match lib.remove_missing() {
            Ok(n) => report.removed = n,
            Err(e) => report.errors.push(format!("remove missing: {e}")),
        }
    }
    report
}

/// Probe and upsert one file, updating `report` counters.
fn scan_one(lib: &mut Library, path: &Path, ext: &str, bin: &FFmpegBin, report: &mut ScanReport) {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) => {
            report.errors.push(format!("{}: {e}", path.display()));
            return;
        }
    };
    let size_bytes = meta.len();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    // Fingerprint of the NFO sidecar (0/0 when there is none): editing a
    // sidecar alone must invalidate the cached entry, or rescans would
    // keep showing the old title/plot/rating forever.
    let (nfo_mtime, nfo_size_bytes) = find_nfo(path)
        .and_then(|p| std::fs::metadata(&p).ok())
        .map(|m| {
            let mtime_ns = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos() as i64)
                .unwrap_or(0);
            (mtime_ns, m.len() as i64)
        })
        .unwrap_or((0, 0));

    // Unchanged since the last scan? Skip without spawning ffprobe.
    let existed = match lib.find_by_path(path) {
        Ok(Some(existing))
            if existing.is_same_file_and_nfo(size_bytes, mtime, nfo_mtime, nfo_size_bytes) =>
        {
            report.skipped += 1;
            return;
        }
        Ok(Some(_)) => true,
        Ok(None) => false,
        Err(e) => {
            report.errors.push(format!("{}: {e}", path.display()));
            return;
        }
    };

    let info = probe(path, bin);
    if !info.has_video && !info.has_audio {
        report
            .errors
            .push(format!("{}: no playable streams", path.display()));
        return;
    }

    // NFO sidecar (optional). A broken NFO is reported but does not block the
    // file: metadata falls back to embedded tags / filename.
    let nfo = match find_nfo(path) {
        Some(nfo_path) => match read_nfo(&nfo_path) {
            Ok(n) => Some(n),
            Err(e) => {
                report.errors.push(format!("{}: {e}", nfo_path.display()));
                None
            }
        },
        None => None,
    };
    let nfo = nfo.as_ref();

    let is_video = is_video_ext(ext);
    let mut kind = if is_video {
        MediaKind::Movie
    } else {
        MediaKind::Audio
    };
    if is_video {
        if let Some(k) = nfo.and_then(|n| n.kind) {
            kind = k;
        }
    }

    let tags = &info.tags;
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Untitled".to_string());

    // Auto-detect episodes from filename patterns (S01E02, 1x02, …) when no
    // NFO sidecar has already assigned a kind. NFO metadata takes priority.
    let (season_from_name, episode_from_name) = if nfo.is_none() {
        parse_season_episode(&stem).unwrap_or((0, 0))
    } else {
        (0, 0)
    };
    if is_video && kind == MediaKind::Movie && season_from_name > 0 && episode_from_name > 0 {
        kind = MediaKind::Episode;
    }

    let title = nfo
        .and_then(|n| n.title.clone())
        .or_else(|| tags.title.clone())
        .unwrap_or(stem);

    let year = nfo
        .and_then(|n| n.year)
        .or_else(|| tags.date.as_deref().and_then(year_from_date));

    let plot = nfo
        .and_then(|n| n.plot.clone())
        .or_else(|| tags.comment.clone());

    let genres = match nfo {
        Some(n) if !n.genres.is_empty() => n.genres.clone(),
        _ => tags
            .genre
            .as_deref()
            .map(split_tag_genres)
            .unwrap_or_default(),
    };

    let mut entry = MediaEntry {
        id: 0,
        path: path.to_path_buf(),
        kind,
        title,
        season: nfo.and_then(|n| n.season).or(if season_from_name > 0 { Some(season_from_name) } else { None }),
        episode: nfo.and_then(|n| n.episode).or(if episode_from_name > 0 { Some(episode_from_name) } else { None }),
        year,
        plot,
        genres,
        rating: nfo.and_then(|n| n.rating),
        runtime_secs: nfo.and_then(|n| n.runtime_secs),
        duration_secs: info.duration.map(|d| d.as_secs_f64()),
        width: info.width,
        height: info.height,
        has_video: info.has_video,
        has_audio: info.has_audio,
        size_bytes,
        mtime,
        added_at: 0,
        tmdb_id: None,
        scraped_at: 0,
        nfo_mtime,
        nfo_size_bytes,
        // Filled back from the settings table by `upsert` (a rescan must
        // not forget watched/progress state).
        watched: false,
        progress_secs: None,
        last_played_at: 0,
    };

    match lib.upsert(&mut entry) {
        Ok(()) => {
            if existed {
                report.updated += 1;
            } else {
                report.added += 1;
            }
        }
        Err(e) => report.errors.push(format!("{}: {e}", path.display())),
    }
}

/// Extract a plausible 4-digit year from a tag date string (`"2009-05-01"`).
fn year_from_date(s: &str) -> Option<i32> {
    let digits: String = s.chars().filter(|c| c.is_ascii_digit()).take(4).collect();
    if digits.len() != 4 {
        return None;
    }
    let year: i32 = digits.parse().ok()?;
    (1800..=2200).contains(&year).then_some(year)
}

/// Split a raw genre tag (`"Animation; Short"`, `"Rock/Pop"`) into names.
fn split_tag_genres(raw: &str) -> Vec<String> {
    raw.split([';', '/'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Parse season and episode numbers from a filename stem.
///
/// Recognises common patterns:
/// - `S01E02`, `s01e02`, `S1E2`, `01x02`
/// - `1x02`, `1X02`
/// - `Season 1 Episode 2`, `season 1 episode 2`
///
/// Returns `(season, episode)` when a plausible pattern is found.
fn parse_season_episode(stem: &str) -> Option<(u32, u32)> {
    let lower = stem.to_lowercase();

    // S01E02 / s01e02 / S1E2 / 01x02 — split on non-alphanumerics, find a token
    // like "s01e02" or "1x02" where the first char is a digit or 's', last is a digit.
    for token in lower.split_terminator(|c: char| !c.is_alphanumeric()) {
        let token = token.trim();
        if token.len() < 3 || token.len() > 6 {
            continue;
        }
        let sep_pos = token.find('e').or_else(|| token.find('x'))?;
        let season_str = &token[..sep_pos];
        let episode_str = &token[sep_pos + 1..];
        // Season may be "s01" or just "01".
        let season_str = season_str.strip_prefix('s').unwrap_or(season_str);
        if season_str.is_empty() || episode_str.is_empty() {
            continue;
        }
        let season = season_str.parse::<u32>().ok()?;
        let episode = episode_str.parse::<u32>().ok()?;
        if season > 0 && episode > 0 && season <= 99 && episode <= 99 {
            return Some((season, episode));
        }
    }

    // "season 1 episode 2" / "season 1, episode 2"
    if let Some(s_pos) = lower.find("season") {
        let after = &lower[s_pos + 6..];
        let season_digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !season_digits.is_empty() {
            let season = season_digits.parse::<u32>().ok()?;
            let rest = after[season_digits.len()..].trim_start();
            if let Some(e_pos) = rest.find("episode") {
                let after_e = &rest[e_pos + 7..];
                let episode_digits: String = after_e
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                if !episode_digits.is_empty() {
                    let episode = episode_digits.parse::<u32>().ok()?;
                    if season > 0 && episode > 0 && season <= 99 && episode <= 99 {
                        return Some((season, episode));
                    }
                }
            }
        }
    }

    None
}
