//! Kodi-style `.nfo` sidecar parsing.
//!
//! Kodi keeps metadata next to the media file as XML: `<movie>…</movie>` for
//! films and `<episodedetails>…</episodedetails>` for episodes. Oxide reads the
//! subset that is useful without artwork: title, year, plot, genres, rating,
//! runtime, directors, actors, and (for episodes) season/episode numbers.
//!
//! Sidecar lookup: `<file stem>.nfo` next to the media file first, then a
//! folder-level `movie.nfo` (the common "one film per folder" layout).

use std::path::{Path, PathBuf};

use super::meta::MediaKind;

/// Metadata parsed from an NFO sidecar. Every field is optional so the caller
/// can fall back to embedded tags / the filename for anything missing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NfoMetadata {
    /// Movie or episode, when the root element says so.
    pub kind: Option<MediaKind>,
    /// `<title>`
    pub title: Option<String>,
    /// `<originaltitle>`
    pub original_title: Option<String>,
    /// `<year>` (a plausible 4-digit year)
    pub year: Option<i32>,
    /// `<plot>` (or `<outline>`)
    pub plot: Option<String>,
    /// All `<genre>` elements, split on `/` and de-duplicated.
    pub genres: Vec<String>,
    /// `<rating>` on a 0–10 scale.
    pub rating: Option<f64>,
    /// `<runtime>` (minutes) converted to seconds.
    pub runtime_secs: Option<u32>,
    /// All `<director>` elements.
    pub directors: Vec<String>,
    /// Names of `<actor><name>…</name></actor>` elements.
    pub actors: Vec<String>,
    /// `<season>` (episodes only).
    pub season: Option<u32>,
    /// `<episode>` (episodes only).
    pub episode: Option<u32>,
    /// IMDb id (`tt1234567`) from `<imdbid>`, `<uniqueid type="imdb">`, or
    /// `<id>`. Used by the scraper for an exact lookup.
    pub imdb_id: Option<String>,
    /// TMDB id from `<tmdbid>` or `<uniqueid type="tmdb">`.
    pub tmdb_id: Option<u64>,
}

/// Errors from reading or parsing an NFO sidecar.
#[derive(thiserror::Error, Debug)]
pub enum NfoError {
    /// The file could not be read.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// The file is not well-formed XML.
    #[error("invalid nfo xml: {0}")]
    Xml(#[from] roxmltree::Error),
}

/// Parse NFO XML text into [`NfoMetadata`].
pub fn parse_nfo(text: &str) -> Result<NfoMetadata, NfoError> {
    // Strip a UTF-8 BOM if the file has one; roxmltree rejects it otherwise.
    let text = text.trim_start_matches('\u{feff}');
    let doc = roxmltree::Document::parse(text)?;
    let root = doc.root_element();
    let root_name = root.tag_name().name().to_ascii_lowercase();

    let kind = match root_name.as_str() {
        "movie" => Some(MediaKind::Movie),
        "episodedetails" => Some(MediaKind::Episode),
        _ => None,
    };

    let genres = split_genres(&children_text(root, "genre"));

    let rating = child_text(root, "rating").and_then(|s| parse_rating(&s));
    let runtime_secs = child_text(root, "runtime")
        .and_then(|s| parse_leading_u32(&s))
        .map(|minutes| minutes.saturating_mul(60));

    let actors = root
        .children()
        .filter(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case("actor"))
        .filter_map(|actor| child_text(actor, "name"))
        .collect();

    // Provider ids: explicit tags first, then `<uniqueid type="…">`, then a
    // bare `<id>` that looks like an IMDb id.
    let uniqueid = |kind: &str| -> Option<String> {
        root.children()
            .filter(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case("uniqueid"))
            .find(|n| {
                n.attribute("type")
                    .map(|t| t.eq_ignore_ascii_case(kind))
                    .unwrap_or(false)
            })
            .and_then(|n| n.text())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let imdb_id = child_text(root, "imdbid")
        .or_else(|| child_text(root, "imdb_id"))
        .or_else(|| uniqueid("imdb"))
        .or_else(|| child_text(root, "id"))
        .and_then(|s| parse_imdb_id(&s));
    let tmdb_id = child_text(root, "tmdbid")
        .or_else(|| child_text(root, "tmdb_id"))
        .or_else(|| uniqueid("tmdb"))
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|id| *id > 0);

    Ok(NfoMetadata {
        kind,
        title: child_text(root, "title"),
        original_title: child_text(root, "originaltitle")
            .or_else(|| child_text(root, "original_title")),
        year: child_text(root, "year").and_then(|s| parse_year(&s)),
        plot: child_text(root, "plot").or_else(|| child_text(root, "outline")),
        genres,
        rating,
        runtime_secs,
        directors: children_text(root, "director"),
        actors,
        season: child_text(root, "season").and_then(|s| parse_leading_u32(&s)),
        episode: child_text(root, "episode").and_then(|s| parse_leading_u32(&s)),
        imdb_id,
        tmdb_id,
    })
}

/// Validate an IMDb id: `tt` followed by at least six digits.
fn parse_imdb_id(s: &str) -> Option<String> {
    let s = s.trim();
    let digits = s.strip_prefix("tt")?;
    (digits.len() >= 6 && digits.chars().all(|c| c.is_ascii_digit())).then(|| s.to_string())
}

/// Read and parse an NFO file from disk (tolerant of non-UTF-8 bytes).
pub fn read_nfo(path: &Path) -> Result<NfoMetadata, NfoError> {
    let bytes = std::fs::read(path)?;
    let text = String::from_utf8_lossy(&bytes);
    parse_nfo(&text)
}

/// Locate the NFO sidecar for a media file, if any exists:
/// 1. `<file stem>.nfo` beside the media file;
/// 2. `movie.nfo` in the same folder.
pub fn find_nfo(media: &Path) -> Option<PathBuf> {
    let sidecar = media.with_extension("nfo");
    if sidecar.is_file() {
        return Some(sidecar);
    }
    let folder_movie = media.parent()?.join("movie.nfo");
    if folder_movie.is_file() {
        return Some(folder_movie);
    }
    None
}

/// Text of the first direct child element named `name` (case-insensitive).
fn child_text(node: roxmltree::Node<'_, '_>, name: &str) -> Option<String> {
    node.children()
        .find(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case(name))
        .and_then(|n| n.text())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Trimmed, non-empty texts of all direct child elements named `name`.
fn children_text(node: roxmltree::Node<'_, '_>, name: &str) -> Vec<String> {
    node.children()
        .filter(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case(name))
        .filter_map(|n| n.text())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Split raw genre strings on `/`, trim, drop empties, and de-duplicate while
/// keeping order.
fn split_genres(raw: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for chunk in raw {
        for part in chunk.split('/') {
            let part = part.trim();
            if !part.is_empty() && !out.iter().any(|g| g.eq_ignore_ascii_case(part)) {
                out.push(part.to_string());
            }
        }
    }
    out
}

/// Parse a year from a string like `"2008"`, `"2008-04-10"`, or `"© 2008"`.
fn parse_year(s: &str) -> Option<i32> {
    let digits: String = s.chars().filter(|c| c.is_ascii_digit()).take(4).collect();
    if digits.len() != 4 {
        return None;
    }
    let year: i32 = digits.parse().ok()?;
    (1800..=2200).contains(&year).then_some(year)
}

/// Parse a rating like `"7.8"`, `"7.8/10"`, or `"7,8"`.
fn parse_rating(s: &str) -> Option<f64> {
    let first = s.split('/').next()?.trim().replace(',', ".");
    let value: f64 = first.parse().ok()?;
    (value.is_finite() && value >= 0.0).then_some(value)
}

/// Parse the leading unsigned integer of a string (`"120 min"` → `120`).
fn parse_leading_u32(s: &str) -> Option<u32> {
    let digits: String = s
        .trim()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}
