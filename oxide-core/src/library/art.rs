//! Local cover-art lookup.
//!
//! Oxide keeps artwork next to the media in the same folder, using the
//! Kodi/TinyMediaManager naming convention the user already has on disk:
//!
//! - `<video-stem>-poster.jpg` — the exact match for `Aliens.mp4` →
//!   `Aliens-poster.jpg`, `300 (2007) 1080p AAC.mp4` →
//!   `300 (2007) 1080p AAC-poster.jpg`;
//! - any other `*-poster.<img>` file in the folder (covers the few posters
//!   whose stem doesn't quite match the video, e.g. `X.mp4-poster.jpg` or a
//!   missing quality suffix);
//! - generic `poster.<img>` / `folder.<img>` / `cover.<img>`;
//! - `<video-stem>.<img>` as a last resort.
//!
//! Lookup is purely local filesystem probing — no network.
use std::path::{Path, PathBuf};

/// Image extensions recognised as poster artwork (without the dot).
pub const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "webp", "bmp"];

/// Generic poster file names (without extension), checked after `*-poster`.
const GENERIC_POSTER_NAMES: &[&str] = &["poster", "folder", "cover"];

/// Whether `ext` (lowercase, no dot) is a recognised poster image extension.
pub fn is_image_ext(ext: &str) -> bool {
    IMAGE_EXTS.contains(&ext)
}

/// Find the cover art for `media`, if the folder contains any.
pub fn find_poster(media: &Path) -> Option<PathBuf> {
    let dir = media.parent()?;
    let stem = media.file_stem()?;

    // 1. Exact `<stem>-poster.<ext>`.
    for ext in IMAGE_EXTS {
        let candidate = dir.join(format!("{}-poster.{ext}", stem.to_string_lossy()));
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    // 2. Any `*-poster.<ext>` in the same folder (deterministic: sorted).
    let mut folder_posters: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() || !is_image_ext(&ext_of(&path)) {
                continue;
            }
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if name.ends_with("-poster.jpg")
                || name.ends_with("-poster.jpeg")
                || name.ends_with("-poster.png")
                || name.ends_with("-poster.webp")
                || name.ends_with("-poster.bmp")
            {
                folder_posters.push(path);
            }
        }
    }
    folder_posters.sort();
    if let Some(first) = folder_posters.into_iter().next() {
        return Some(first);
    }

    // 3. Generic names: `poster.jpg`, `folder.jpg`, `cover.jpg`, …
    for base in GENERIC_POSTER_NAMES {
        for ext in IMAGE_EXTS {
            let candidate = dir.join(format!("{base}.{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    // 4. Same-stem image: `<stem>.jpg`.
    for ext in IMAGE_EXTS {
        let candidate = media.with_extension(ext);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    None
}

/// Lowercase extension of `path` without the dot (empty if none).
fn ext_of(path: &Path) -> String {
    path.extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}
