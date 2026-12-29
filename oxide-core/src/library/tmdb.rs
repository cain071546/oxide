//! Opt-in TMDB scraper (the one place Oxide touches the network).
//!
//! Everything else in the library is local-only. Scraping is an explicit user
//! action: given a [`MediaEntry`], Oxide searches TMDB for the film, fetches
//! its details, and fills the gaps next to the media file using the same Kodi
//! conventions the local lookup already understands:
//!
//! - `<stem>-poster.jpg` — poster art (skipped when the folder has a poster);
//! - `<stem>-fanart.jpg` — backdrop art (skipped when the folder has fanart);
//! - `<stem>.nfo` — Kodi-style movie XML (only written when no NFO exists, so
//!   hand-curated sidecars are never overwritten);
//! - the entry's title / year / plot / genres / rating / runtime / `tmdb_id`.
//!
//! The API key is a TMDB v3 key (sent as `api_key=…`) or a v4 Read Access
//! Token (a JWT, sent as `Authorization: Bearer …`). It is supplied by the
//! caller; this module never reads environment variables or config files.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;

use super::art::{IMAGE_EXTS, find_poster};
use super::meta::{MediaEntry, MediaKind};
use super::nfo::{find_nfo, read_nfo};

/// Default TMDB API root (v3).
const DEFAULT_API_BASE: &str = "https://api.themoviedb.org/3";
/// Default TMDB image CDN root.
const DEFAULT_IMAGE_BASE: &str = "https://image.tmdb.org/t/p";
/// Poster rendition downloaded to `<stem>-poster.jpg` (780×1170 for 2:3 art).
const POSTER_SIZE: &str = "w780";
/// Backdrop rendition downloaded to `<stem>-fanart.jpg`.
const FANART_SIZE: &str = "w1280";
/// How many cast members are kept for the NFO.
const MAX_CAST: usize = 12;
/// `User-Agent` sent with TMDB requests.
const USER_AGENT: &str = concat!("Oxide/", env!("CARGO_PKG_VERSION"));
/// Largest HTTP response body accepted (JSON metadata is kilobytes; the
/// biggest legitimate payload is a `w1280` fanart JPEG). The cap keeps a
/// compromised or misbehaving endpoint (the bases are env-overridable)
/// from exhausting memory with an unbounded body.
const MAX_RESPONSE_BYTES: u64 = 32 * 1024 * 1024;

/// Errors from scraping (network, TMDB, or sidecar IO).
#[derive(thiserror::Error, Debug)]
pub enum ScrapeError {
    /// No API key was configured.
    #[error("TMDB API key is missing")]
    MissingKey,
    /// The request could not be sent or the response could not be read.
    #[error("network error: {0}")]
    Http(String),
    /// TMDB answered with a non-success status.
    #[error("TMDB error {status}: {message}")]
    Api {
        /// HTTP status code.
        status: u16,
        /// Message reported by TMDB, when available.
        message: String,
    },
    /// TMDB's answer was not the JSON we expected.
    #[error("could not read TMDB response: {0}")]
    Decode(String),
    /// A sidecar could not be written.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// TMDB had no plausible match for the query.
    #[error("no TMDB match for \"{title}\"")]
    NoMatch {
        /// Title that was searched for.
        title: String,
    },
    /// Only movie entries can be scraped.
    #[error("only movies can be scraped (this entry is {0})")]
    UnsupportedKind(&'static str),
}

/// What to look for when scraping one entry.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScrapeQuery {
    /// Title to search for.
    pub title: String,
    /// Release year, when known (used to rank/limit search results).
    pub year: Option<i32>,
    /// IMDb id from the NFO (`tt1234567`) — looked up first when present.
    pub imdb_id: Option<String>,
    /// TMDB id from the NFO or a previous scrape.
    pub tmdb_id: Option<u64>,
}

/// Movie metadata resolved from TMDB.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScrapedMovie {
    /// TMDB movie id.
    pub tmdb_id: u64,
    /// IMDb id (`tt…`), when TMDB has one.
    pub imdb_id: Option<String>,
    /// Localised (English) title.
    pub title: String,
    /// Original-language title.
    pub original_title: Option<String>,
    /// Release year (from `release_date`).
    pub year: Option<i32>,
    /// Overview / plot.
    pub plot: Option<String>,
    /// Tagline.
    pub tagline: Option<String>,
    /// Genre names.
    pub genres: Vec<String>,
    /// Average vote on a 0–10 scale (None when nobody voted).
    pub rating: Option<f64>,
    /// Number of votes.
    pub vote_count: Option<u32>,
    /// Runtime in seconds (from TMDB minutes).
    pub runtime_secs: Option<u32>,
    /// TMDB poster path, e.g. `/abc.jpg`.
    pub poster_path: Option<String>,
    /// TMDB backdrop path.
    pub backdrop_path: Option<String>,
    /// Director names.
    pub directors: Vec<String>,
    /// Top-billed cast names.
    pub actors: Vec<String>,
}

/// Which sidecars a scrape pass may create.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrapeOptions {
    /// Write `<stem>.nfo` when the file has no NFO yet.
    pub write_nfo: bool,
    /// Download `<stem>-poster.jpg` when the folder has no poster.
    pub download_poster: bool,
    /// Download `<stem>-fanart.jpg` when the folder has no fanart.
    pub download_fanart: bool,
}

impl Default for ScrapeOptions {
    fn default() -> Self {
        Self {
            write_nfo: true,
            download_poster: true,
            download_fanart: true,
        }
    }
}

/// Result of scraping one entry: the metadata plus any sidecars created.
#[derive(Debug, Clone, Default)]
pub struct ScrapeOutcome {
    /// Metadata resolved from TMDB.
    pub movie: ScrapedMovie,
    /// Poster written by this call (None when kept/skipped).
    pub poster_saved: Option<PathBuf>,
    /// Fanart written by this call (None when kept/skipped).
    pub fanart_saved: Option<PathBuf>,
    /// NFO written by this call (None when kept/skipped).
    pub nfo_saved: Option<PathBuf>,
    /// Non-fatal problems (e.g. the poster download failed while metadata and
    /// the NFO succeeded).
    pub warnings: Vec<String>,
}

/// A small blocking TMDB client (ureq + rustls).
pub struct TmdbClient {
    api_key: String,
    /// v4 JWT tokens travel in the `Authorization` header instead of `api_key`.
    bearer: bool,
    api_base: String,
    image_base: String,
    agent: ureq::Agent,
}

impl TmdbClient {
    /// Client talking to the real TMDB endpoints.
    pub fn new(api_key: impl Into<String>) -> Self {
        Self::with_bases(api_key, DEFAULT_API_BASE, DEFAULT_IMAGE_BASE)
    }

    /// Client with custom API/image roots (tests, local mock, proxies).
    pub fn with_bases(
        api_key: impl Into<String>,
        api_base: impl Into<String>,
        image_base: impl Into<String>,
    ) -> Self {
        let api_key = api_key.into().trim().to_string();
        // v4 Read Access Tokens are JWTs (header.payload.signature, starting
        // with the base64url of `{"`); v3 keys are 32 hex characters.
        let bearer = api_key.starts_with("eyJ") && api_key.matches('.').count() == 2;
        let agent = ureq::AgentBuilder::new()
            .user_agent(USER_AGENT)
            .timeout_connect(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build();
        Self {
            api_key,
            bearer,
            api_base: api_base.into().trim_end_matches('/').to_string(),
            image_base: image_base.into().trim_end_matches('/').to_string(),
            agent,
        }
    }

    /// Build an API URL for `path` with optional extra query parameters.
    fn api_url(&self, path: &str, params: &[(&str, &str)]) -> String {
        let mut url = format!(
            "{}/{}",
            self.api_base,
            path.trim_start_matches('/')
        );
        let mut sep = '?';
        if !self.bearer {
            url.push(sep);
            url.push_str("api_key=");
            url.push_str(&url_encode(&self.api_key));
            sep = '&';
        }
        for (key, value) in params {
            url.push(sep);
            url.push_str(&url_encode(key));
            url.push('=');
            url.push_str(&url_encode(value));
            sep = '&';
        }
        url
    }

    /// GET `url`, retrying once on 429, mapping HTTP errors to [`ScrapeError`].
    fn http_get(&self, url: &str) -> Result<Vec<u8>, ScrapeError> {
        let mut retried = false;
        loop {
            let mut req = self
                .agent
                .get(url)
                .set("Accept", "application/json, image/*;q=0.8");
            if self.bearer {
                req = req.set("Authorization", &format!("Bearer {}", self.api_key));
            }
            match req.call() {
                Ok(resp) => {
                    let mut buf = Vec::new();
                    resp.into_reader()
                        .take(MAX_RESPONSE_BYTES + 1)
                        .read_to_end(&mut buf)
                        .map_err(|e| ScrapeError::Http(format!("reading response: {e}")))?;
                    if buf.len() as u64 > MAX_RESPONSE_BYTES {
                        return Err(ScrapeError::Http(format!(
                            "response too large (>{MAX_RESPONSE_BYTES} bytes)"
                        )));
                    }
                    return Ok(buf);
                }
                Err(ureq::Error::Status(429, resp)) if !retried => {
                    retried = true;
                    // Honour Retry-After when TMDB sends one (seconds), else
                    // wait a short fixed time.
                    let wait = resp
                        .header("retry-after")
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .unwrap_or(2)
                        .clamp(1, 10);
                    std::thread::sleep(Duration::from_secs(wait));
                }
                Err(ureq::Error::Status(code, resp)) => {
                    let body = resp.into_string().unwrap_or_default();
                    let message = serde_json::from_str::<ApiError>(&body)
                        .ok()
                        .and_then(|e| e.status_message)
                        .filter(|m| !m.trim().is_empty())
                        .unwrap_or_else(|| body.trim().chars().take(160).collect());
                    return Err(ScrapeError::Api {
                        status: code,
                        message: if message.is_empty() {
                            "request failed".to_string()
                        } else {
                            message
                        },
                    });
                }
                Err(e) => return Err(ScrapeError::Http(e.to_string())),
            }
        }
    }

    /// GET a JSON API endpoint and deserialize it.
    fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        params: &[(&str, &str)],
    ) -> Result<T, ScrapeError> {
        if self.api_key.is_empty() {
            return Err(ScrapeError::MissingKey);
        }
        let url = self.api_url(path, params);
        let bytes = self.http_get(&url)?;
        serde_json::from_slice(&bytes)
            .map_err(|e| ScrapeError::Decode(format!("{path}: {e}")))
    }

    /// `/search/movie` — ranked candidates for `query` (optionally year-bound).
    fn search(&self, query: &str, year: Option<i32>) -> Result<Vec<SearchHit>, ScrapeError> {
        let mut params: Vec<(&str, &str)> = vec![
            ("query", query),
            ("include_adult", "false"),
            ("language", "en-US"),
        ];
        let year_text;
        if let Some(y) = year {
            year_text = y.to_string();
            params.push(("year", &year_text));
        }
        let resp: SearchResponse = self.get_json("search/movie", &params)?;
        Ok(resp.results)
    }

    /// `/find/{imdb_id}` — the movie with that IMDb id, if TMDB knows it.
    fn find_by_imdb(&self, imdb_id: &str) -> Result<Option<u64>, ScrapeError> {
        let resp: FindResponse = self.get_json(
            &format!("find/{}", url_encode(imdb_id)),
            &[("external_source", "imdb_id")],
        )?;
        Ok(resp.movie_results.into_iter().next().map(|hit| hit.id))
    }

    /// `/movie/{id}?append_to_response=credits`.
    fn details(&self, id: u64) -> Result<ScrapedMovie, ScrapeError> {
        let resp: MovieDetails = self.get_json(
            &format!("movie/{id}"),
            &[("append_to_response", "credits"), ("language", "en-US")],
        )?;
        Ok(resp.into_scraped())
    }

    /// Resolve a query to full movie metadata:
    /// TMDB id → IMDb id → search by title/year, best candidate wins.
    pub fn resolve(&self, query: &ScrapeQuery) -> Result<ScrapedMovie, ScrapeError> {
        if self.api_key.is_empty() {
            return Err(ScrapeError::MissingKey);
        }

        // 1. A TMDB id we already know (from the NFO or an earlier scrape).
        if let Some(id) = query.tmdb_id {
            match self.details(id) {
                Ok(movie) => return Ok(movie),
                Err(ScrapeError::Api { status: 404, .. }) => {}
                Err(e) => return Err(e),
            }
        }

        // 2. IMDb id from the NFO is exact — no fuzzy title match needed.
        if let Some(imdb_id) = query.imdb_id.as_deref() {
            if let Some(id) = self.find_by_imdb(imdb_id)? {
                if let Ok(movie) = self.details(id) {
                    return Ok(movie);
                }
            }
        }

        // 3. Search by title (bound to the year first; TMDB's year filter is
        // strict, so retry without it when it filters everything out).
        let title = query.title.trim();
        if title.is_empty() {
            return Err(ScrapeError::NoMatch {
                title: query.title.clone(),
            });
        }
        let mut hits = self.search(title, query.year)?;
        if hits.is_empty() && query.year.is_some() {
            hits = self.search(title, None)?;
        }
        let hit = choose_best(&hits, title, query.year).ok_or_else(|| ScrapeError::NoMatch {
            title: title.to_string(),
        })?;
        self.details(hit.id)
    }

    /// Download an image from the TMDB CDN (`size` e.g. `w780`, `path` e.g.
    /// `/abc.jpg`).
    pub fn download_image(&self, size: &str, path: &str) -> Result<Vec<u8>, ScrapeError> {
        let url = format!(
            "{}/{}/{}",
            self.image_base,
            size,
            path.trim_start_matches('/')
        );
        self.http_get(&url)
    }
}

/// Determine what to search for from a library entry (NFO + filename).
pub fn query_for_entry(entry: &MediaEntry) -> ScrapeQuery {
    let mut query = ScrapeQuery {
        title: entry.title.trim().to_string(),
        year: entry.year,
        imdb_id: None,
        tmdb_id: entry.tmdb_id,
    };

    // IMDb/TMDB ids (and a trusted title/year) from the NFO, when present.
    if let Some(nfo_path) = find_nfo(&entry.path) {
        if let Ok(nfo) = read_nfo(&nfo_path) {
            query.imdb_id = nfo.imdb_id;
            if query.tmdb_id.is_none() {
                query.tmdb_id = nfo.tmdb_id;
            }
            if query.title.is_empty() {
                if let Some(t) = nfo.title {
                    query.title = t;
                }
            }
            if query.year.is_none() {
                query.year = nfo.year;
            }
        }
    }

    // A clean title/year parsed from the filename is a better query than a
    // raw release name when the entry has no NFO metadata.
    let stem = entry
        .path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let raw_title = query.title.clone();
    let (parsed_title, parsed_year) = parse_title_year(&raw_title);
    if !parsed_title.is_empty() && parsed_title != raw_title {
        query.title = parsed_title;
    }
    if query.year.is_none() {
        query.year = parsed_year;
    }
    if (query.title.is_empty() || query.title == stem) && !stem.is_empty() {
        let (stem_title, stem_year) = parse_title_year(&stem);
        if !stem_title.is_empty() {
            query.title = stem_title;
        }
        if query.year.is_none() {
            query.year = stem_year;
        }
    }

    query
}

static SIDECAR_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Write `bytes` to `path` only if `path` does not already exist, atomically:
/// the data lands in a temp file in the same directory first and is renamed
/// into place, so an interrupted scrape (crash, power loss, killed process)
/// can never leave a half-written `.nfo`/poster behind — which mattered
/// because an existing-but-corrupt sidecar also suppresses re-downloads.
/// Returns whether the file was written.
fn write_sidecar_if_absent(path: &Path, bytes: &[u8]) -> std::io::Result<bool> {
    if path.exists() {
        return Ok(false);
    }
    let seq = SIDECAR_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "sidecar".to_string());
    let tmp = path.with_file_name(format!(
        ".{file_name}.tmp-{}-{seq}",
        std::process::id()
    ));
    let result = (|| -> std::io::Result<bool> {
        fs::write(&tmp, bytes)?;
        // The file may have appeared while we wrote the temp copy; never
        // overwrite it.
        if path.exists() {
            return Ok(false);
        }
        match fs::rename(&tmp, path) {
            Ok(()) => Ok(true),
            Err(e) => {
                // Windows rename can refuse when the destination appeared
                // (or is briefly locked): report the failure (the temp
                // cleanup below removes the partial copy) rather than
                // clobbering anything.
                Err(e)
            }
        }
    })();
    let _ = fs::remove_file(&tmp);
    result
}

/// Scrape one entry: resolve metadata on TMDB, then create any missing
/// sidecars. Existing NFOs and artwork are never overwritten. Sidecar write
/// or image-download problems are reported in `warnings`; only a failure to
/// resolve the movie itself is an error.
pub fn scrape_entry(
    client: &TmdbClient,
    entry: &MediaEntry,
    opts: &ScrapeOptions,
) -> Result<ScrapeOutcome, ScrapeError> {
    if entry.kind != MediaKind::Movie {
        return Err(ScrapeError::UnsupportedKind(entry.kind.label()));
    }
    let query = query_for_entry(entry);
    let movie = client.resolve(&query)?;
    let mut outcome = ScrapeOutcome {
        movie,
        ..ScrapeOutcome::default()
    };

    let Some(dir) = entry.path.parent() else {
        return Ok(outcome);
    };
    let stem = entry
        .path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "movie".to_string());

    if opts.write_nfo && find_nfo(&entry.path).is_none() {
        let path = entry.path.with_extension("nfo");
        match write_sidecar_if_absent(&path, render_nfo(&outcome.movie).as_bytes()) {
            Ok(true) => outcome.nfo_saved = Some(path),
            Ok(false) => {}
            Err(e) => outcome
                .warnings
                .push(format!("NFO not written: {e}")),
        }
    }

    if opts.download_poster && find_poster(&entry.path).is_none() {
        if let Some(remote) = outcome.movie.poster_path.clone() {
            match client.download_image(POSTER_SIZE, &remote) {
                Ok(bytes) if !bytes.is_empty() => {
                    let path = dir.join(format!("{stem}-poster.jpg"));
                    match write_sidecar_if_absent(&path, &bytes) {
                        Ok(true) => outcome.poster_saved = Some(path),
                        Ok(false) => {}
                        Err(e) => outcome
                            .warnings
                            .push(format!("poster not saved: {e}")),
                    }
                }
                Ok(_) => outcome
                    .warnings
                    .push("poster not saved: empty response".to_string()),
                Err(e) => outcome.warnings.push(format!("poster: {e}")),
            }
        }
    }

    if opts.download_fanart && find_fanart(&entry.path).is_none() {
        if let Some(remote) = outcome.movie.backdrop_path.clone() {
            match client.download_image(FANART_SIZE, &remote) {
                Ok(bytes) if !bytes.is_empty() => {
                    let path = dir.join(format!("{stem}-fanart.jpg"));
                    match write_sidecar_if_absent(&path, &bytes) {
                        Ok(true) => outcome.fanart_saved = Some(path),
                        Ok(false) => {}
                        Err(e) => outcome
                            .warnings
                            .push(format!("fanart not saved: {e}")),
                    }
                }
                Ok(_) => outcome
                    .warnings
                    .push("fanart not saved: empty response".to_string()),
                Err(e) => outcome.warnings.push(format!("fanart: {e}")),
            }
        }
    }

    Ok(outcome)
}

/// Copy scraped metadata onto a library entry (ready to be upserted).
pub fn apply_scraped(entry: &mut MediaEntry, movie: &ScrapedMovie) {
    if !movie.title.trim().is_empty() {
        entry.title = movie.title.clone();
    }
    if movie.year.is_some() {
        entry.year = movie.year;
    }
    if movie.plot.is_some() {
        entry.plot = movie.plot.clone();
    }
    if !movie.genres.is_empty() {
        entry.genres = movie.genres.clone();
    }
    if movie.rating.is_some() {
        entry.rating = movie.rating;
    }
    if movie.runtime_secs.is_some() {
        entry.runtime_secs = movie.runtime_secs;
    }
    entry.tmdb_id = Some(movie.tmdb_id);
    entry.scraped_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
}

/// Parse a clean title and release year out of a release/folder name:
///
/// - `"A Bug's Life (1998)"` → `("A Bug's Life", Some(1998))`
/// - `"A Million Ways to Die in the West 2014 1080p BluRay x264"` →
///   `("A Million Ways to Die in the West", Some(2014))`
/// - `"Blade.Runner.2049.2017.1080p"` → `("Blade Runner 2049", Some(2017))`
/// - `"1917 (2019)"` → `("1917", Some(2019))`
/// - `"Some Film 1080p WEB-DL"` → `("Some Film", None)`
///
/// The *last* plausible year token is used, so titles containing a year
/// (`1917`, `Blade Runner 2049`, `2001: A Space Odyssey`) survive intact.
pub fn parse_title_year(text: &str) -> (String, Option<i32>) {
    let text = text.trim();
    if text.is_empty() {
        return (String::new(), None);
    }
    let max_year = current_year() + 2;

    // Collect 4-digit year tokens (standalone, value 1900..=max_year).
    let bytes = text.as_bytes();
    let mut year_tokens: Vec<(usize, usize, i32)> = Vec::new();
    let mut i = 0;
    while i + 4 <= bytes.len() {
        let start = i;
        let is_digits = bytes[i..i + 4].iter().all(u8::is_ascii_digit);
        let bounded_left = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let bounded_right = start + 4 == bytes.len() || !bytes[start + 4].is_ascii_alphanumeric();
        if is_digits && bounded_left && bounded_right {
            if let Ok(value) = text[start..start + 4].parse::<i32>() {
                if (1900..=max_year).contains(&value) {
                    year_tokens.push((start, start + 4, value));
                    i += 4;
                    continue;
                }
            }
        }
        i += 1;
    }

    // Last year that has a non-empty title in front of it.
    for &(start, end, year) in year_tokens.iter().rev() {
        let title = clean_title(&text[..start], true);
        if !title.is_empty() {
            // Keep anything meaningful after the year? Release names put only
            // quality/edition tags there, so drop it.
            let _ = end;
            return (title, Some(year));
        }
    }

    // No year: cut at the first quality/release tag and keep the rest as title.
    // Release names without spaces use dots/underscores as word separators.
    let dotted = !text.contains(char::is_whitespace) && (text.contains('.') || text.contains('_'));
    let mut cut: Option<usize> = None;
    let mut start = 0usize;
    for (idx, ch) in text.char_indices() {
        let is_sep = if dotted {
            ch == '.' || ch == '_'
        } else {
            ch.is_whitespace()
        };
        if is_sep {
            if idx > start && is_release_tag(&text[start..idx]) {
                cut = Some(start);
                break;
            }
            start = idx + ch.len_utf8();
        }
    }
    if cut.is_none() && start < text.len() && is_release_tag(&text[start..]) {
        cut = Some(start);
    }
    let head = cut.map(|c| &text[..c]).unwrap_or(text);
    // Dots/underscores are separators only in release-style names (when the
    // string has no spaces to speak of, like "Some.Film.1080p").
    let release_style = !head.contains(char::is_whitespace) && (head.contains('.') || head.contains('_'));
    (clean_title(head, release_style), None)
}

/// Normalize a title fragment: trim separators, convert release-style
/// dot/underscore separators to spaces (when `release_style`), collapse runs
/// of whitespace.
fn clean_title(raw: &str, release_style: bool) -> String {
    let mut s: String = if release_style {
        raw.chars()
            .map(|c| if c == '.' || c == '_' { ' ' } else { c })
            .collect()
    } else {
        raw.to_string()
    };
    // Trim brackets/dashes/underscores/dots/whitespace from both ends.
    let is_edge = |c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '(' | ')' | '[' | ']' | '{' | '}' | '-' | '_' | '.' | ',' | ':' | ';' | '+' | '~' | '|'
            )
    };
    let trimmed = s.trim_matches(is_edge);
    // Collapse whitespace runs.
    let mut out = String::with_capacity(trimmed.len());
    let mut last_ws = false;
    for c in trimmed.chars() {
        if c.is_whitespace() {
            if !last_ws {
                out.push(' ');
            }
            last_ws = true;
        } else {
            out.push(c);
            last_ws = false;
        }
    }
    s = out.trim().to_string();
    s
}

/// Release/quality tokens that mark the end of the title in a filename.
fn is_release_tag(token: &str) -> bool {
    let t: String = token
        .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .to_ascii_lowercase();
    const TAGS: &[&str] = &[
        "1080p", "720p", "2160p", "480p", "4k", "bluray", "blu-ray", "brrip", "bdrip", "webrip",
        "web-dl", "webdl", "web", "hdtv", "dvdrip", "hdrip", "x264", "x265", "h264", "h265",
        "hevc", "avc", "aac", "aac2", "ac3", "eac3", "dts", "dts-hd", "truehd", "atmos", "flac",
        "mp3", "remux", "hdr", "hdr10", "10bit", "8bit", "proper", "repack", "extended", "unrated",
        "xvid", "divx", "yify", "yts", "rarbg", "amzn", "nf", "dsnp", "hmax",
    ];
    TAGS.contains(&t.as_str())
}

/// Current UTC year derived from the system clock.
fn current_year() -> i32 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    1970 + (secs / 31_557_600) as i32
}

/// Percent-encode a query value (RFC 3986 unreserved characters pass through).
fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Locate fanart for a media file (Kodi layout):
/// `<stem>-fanart.<ext>`, any `*-fanart.<ext>` in the folder, or
/// `fanart.<ext>` / `backdrop.<ext>`.
fn find_fanart(media: &Path) -> Option<PathBuf> {
    let dir = media.parent()?;
    let stem = media.file_stem()?;
    for ext in IMAGE_EXTS {
        let exact = dir.join(format!("{}-fanart.{ext}", stem.to_string_lossy()));
        if exact.is_file() {
            return Some(exact);
        }
    }
    let mut folder_fanart: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            if IMAGE_EXTS
                .iter()
                .any(|ext| name.ends_with(&format!("-fanart.{ext}")))
            {
                folder_fanart.push(path);
            }
        }
    }
    folder_fanart.sort();
    if let Some(first) = folder_fanart.into_iter().next() {
        return Some(first);
    }
    for base in ["fanart", "backdrop"] {
        for ext in IMAGE_EXTS {
            let candidate = dir.join(format!("{base}.{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// NFO rendering
// ---------------------------------------------------------------------------

/// Escape text for XML character data / attributes and drop characters XML
/// 1.0 does not allow.
fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        // XML 1.0 forbids most C0 control characters (tab/LF/CR are fine).
        if (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r') {
            continue;
        }
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

/// Append one indented `<tag>value</tag>` line to an NFO body.
fn push_tag(out: &mut String, tag: &str, value: &str) {
    out.push_str("  <");
    out.push_str(tag);
    out.push('>');
    out.push_str(&xml_escape(value));
    out.push_str("</");
    out.push_str(tag);
    out.push_str(">\n");
}

/// Render Kodi-style `<movie>` XML for `movie` (the subset Oxide parses plus
/// the ids Kodi/TinyMediaManager understand).
pub fn render_nfo(movie: &ScrapedMovie) -> String {
    let mut s = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<movie>\n");

    push_tag(&mut s, "title", &movie.title);
    if let Some(t) = movie.original_title.as_deref().filter(|t| !t.trim().is_empty()) {
        push_tag(&mut s, "originaltitle", t);
    }
    if let Some(y) = movie.year {
        push_tag(&mut s, "year", &y.to_string());
    }
    if let Some(p) = movie.plot.as_deref().filter(|p| !p.trim().is_empty()) {
        push_tag(&mut s, "plot", p);
    }
    if let Some(t) = movie.tagline.as_deref().filter(|t| !t.trim().is_empty()) {
        push_tag(&mut s, "tagline", t);
    }
    if let Some(secs) = movie.runtime_secs.filter(|s| *s > 0) {
        push_tag(&mut s, "runtime", &(secs / 60).max(1).to_string());
    }
    if let Some(r) = movie.rating {
        push_tag(&mut s, "rating", &format!("{r:.1}"));
    }
    if let Some(v) = movie.vote_count {
        push_tag(&mut s, "votes", &v.to_string());
    }
    for genre in &movie.genres {
        push_tag(&mut s, "genre", genre);
    }
    for director in &movie.directors {
        push_tag(&mut s, "director", director);
    }
    for actor in &movie.actors {
        s.push_str("  <actor>\n");
        s.push_str(&format!("    <name>{}</name>\n", xml_escape(actor)));
        s.push_str("  </actor>\n");
    }
    push_tag(&mut s, "tmdbid", &movie.tmdb_id.to_string());
    if let Some(imdb) = movie.imdb_id.as_deref().filter(|i| !i.trim().is_empty()) {
        push_tag(&mut s, "imdbid", imdb);
    }
    s.push_str("  <uniqueid type=\"tmdb\" default=\"true\">");
    s.push_str(&movie.tmdb_id.to_string());
    s.push_str("</uniqueid>\n");
    if let Some(imdb) = movie.imdb_id.as_deref().filter(|i| !i.trim().is_empty()) {
        s.push_str(&format!(
            "  <uniqueid type=\"imdb\">{}</uniqueid>\n",
            xml_escape(imdb)
        ));
    }
    s.push_str("</movie>\n");
    s
}

// ---------------------------------------------------------------------------
// Candidate matching
// ---------------------------------------------------------------------------

/// One `/search/movie` (or `/find`) result.
#[derive(Debug, Clone, Deserialize)]
struct SearchHit {
    id: u64,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    original_title: Option<String>,
    #[serde(default)]
    release_date: Option<String>,
    #[serde(default)]
    popularity: Option<f64>,
    #[serde(default)]
    vote_average: Option<f64>,
}

impl SearchHit {
    fn year(&self) -> Option<i32> {
        year_from_date(self.release_date.as_deref())
    }
}

#[derive(Debug, Deserialize)]
struct SearchResponse {
    #[serde(default)]
    results: Vec<SearchHit>,
}

#[derive(Debug, Deserialize)]
struct FindResponse {
    #[serde(default)]
    movie_results: Vec<SearchHit>,
}

#[derive(Debug, Deserialize)]
struct ApiError {
    #[serde(default)]
    status_message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Genre {
    #[serde(default)]
    name: String,
}

#[derive(Debug, Deserialize)]
struct CastMember {
    #[serde(default)]
    name: String,
    #[serde(default)]
    order: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct CrewMember {
    #[serde(default)]
    name: String,
    #[serde(default)]
    job: String,
}

#[derive(Debug, Default, Deserialize)]
struct Credits {
    #[serde(default)]
    cast: Vec<CastMember>,
    #[serde(default)]
    crew: Vec<CrewMember>,
}

#[derive(Debug, Deserialize)]
struct MovieDetails {
    id: u64,
    #[serde(default)]
    imdb_id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    original_title: Option<String>,
    #[serde(default)]
    overview: Option<String>,
    #[serde(default)]
    tagline: Option<String>,
    #[serde(default)]
    release_date: Option<String>,
    #[serde(default)]
    runtime: Option<u32>,
    #[serde(default)]
    vote_average: Option<f64>,
    #[serde(default)]
    vote_count: Option<u32>,
    #[serde(default)]
    poster_path: Option<String>,
    #[serde(default)]
    backdrop_path: Option<String>,
    #[serde(default)]
    genres: Option<Vec<Genre>>,
    #[serde(default)]
    credits: Option<Credits>,
}

fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn year_from_date(date: Option<&str>) -> Option<i32> {
    let digits: String = date?
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .take(4)
        .collect();
    if digits.len() != 4 {
        return None;
    }
    let year: i32 = digits.parse().ok()?;
    (1800..=2200).contains(&year).then_some(year)
}

impl MovieDetails {
    fn into_scraped(self) -> ScrapedMovie {
        let title = non_empty(self.title)
            .or_else(|| non_empty(self.original_title.clone()))
            .unwrap_or_default();
        let original_title = non_empty(self.original_title).filter(|t| *t != title);
        let year = year_from_date(self.release_date.as_deref());
        let rating = match (self.vote_average, self.vote_count) {
            (Some(avg), Some(count)) if count > 0 && avg.is_finite() && avg > 0.0 => Some(avg),
            _ => None,
        };
        let runtime_secs = self
            .runtime
            .filter(|m| *m > 0)
            .map(|m| m.saturating_mul(60));
        let mut genres: Vec<String> = Vec::new();
        for g in self.genres.unwrap_or_default() {
            let name = g.name.trim().to_string();
            if !name.is_empty() && !genres.iter().any(|x| x.eq_ignore_ascii_case(&name)) {
                genres.push(name);
            }
        }
        let mut directors: Vec<String> = Vec::new();
        let mut actors: Vec<String> = Vec::new();
        if let Some(credits) = self.credits {
            for member in &credits.crew {
                let name = member.name.trim();
                if member.job.eq_ignore_ascii_case("director")
                    && !name.is_empty()
                    && !directors.iter().any(|d| d.eq_ignore_ascii_case(name))
                {
                    directors.push(name.to_string());
                }
            }
            let mut cast: Vec<&CastMember> = credits
                .cast
                .iter()
                .filter(|c| !c.name.trim().is_empty())
                .collect();
            cast.sort_by_key(|c| c.order.unwrap_or(u32::MAX));
            for member in cast {
                let name = member.name.trim();
                if actors.len() >= MAX_CAST {
                    break;
                }
                if !actors.iter().any(|a| a.eq_ignore_ascii_case(name)) {
                    actors.push(name.to_string());
                }
            }
        }
        ScrapedMovie {
            tmdb_id: self.id,
            imdb_id: non_empty(self.imdb_id),
            title,
            original_title,
            year,
            plot: non_empty(self.overview),
            tagline: non_empty(self.tagline),
            genres,
            rating,
            vote_count: self.vote_count,
            runtime_secs,
            poster_path: non_empty(self.poster_path),
            backdrop_path: non_empty(self.backdrop_path),
            directors,
            actors,
        }
    }
}

/// Normalize a title for comparison: lowercase alphanumerics, single spaces.
fn normalize_title(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_space = false;
    for ch in s.chars() {
        if ch.is_alphanumeric() {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.extend(ch.to_lowercase());
        } else {
            pending_space = true;
        }
    }
    out
}

/// Strip a leading English article for comparison ("The Matrix" = "Matrix").
fn strip_article(normalized: &str) -> &str {
    for article in ["the ", "a ", "an "] {
        if let Some(rest) = normalized.strip_prefix(article) {
            return rest;
        }
    }
    normalized
}

/// Levenshtein edit distance between two strings (in characters).
fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur: Vec<usize> = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// Jaccard similarity of the word sets of two normalized titles.
fn token_jaccard(a: &str, b: &str) -> f64 {
    let words = |s: &str| -> Vec<String> {
        let mut v: Vec<String> = s.split_whitespace().map(str::to_string).collect();
        v.sort();
        v.dedup();
        v
    };
    let wa = words(a);
    let wb = words(b);
    if wa.is_empty() || wb.is_empty() {
        return 0.0;
    }
    let common = wa.iter().filter(|w| wb.contains(w)).count();
    let union = wa.len() + wb.len() - common;
    common as f64 / union as f64
}

/// Similarity (0–1) between two titles: exact / article-insensitive match is
/// 1.0, otherwise a blend of edit-distance ratio and word overlap.
pub fn title_similarity(a: &str, b: &str) -> f64 {
    let na = normalize_title(a);
    let nb = normalize_title(b);
    if na.is_empty() || nb.is_empty() {
        return 0.0;
    }
    if na == nb {
        return 1.0;
    }
    let sa = strip_article(&na);
    let sb = strip_article(&nb);
    if sa == sb {
        return 1.0;
    }
    // "spiderman" vs "spider man": ignore word splits entirely as well.
    if sa.replace(' ', "") == sb.replace(' ', "") {
        return 1.0;
    }
    let longest = sa.chars().count().max(sb.chars().count()).max(1);
    let lev = 1.0 - levenshtein(sa, sb) as f64 / longest as f64;
    let jac = token_jaccard(sa, sb);
    (0.55 * lev + 0.45 * jac).clamp(0.0, 1.0)
}

/// Whether a candidate is a plausible match for a title (+ optional year).
fn is_plausible(sim: f64, query_year: Option<i32>, hit_year: Option<i32>) -> bool {
    if sim >= 0.86 {
        return true;
    }
    match (query_year, hit_year) {
        (Some(q), Some(h)) if (q - h).abs() <= 1 => sim >= 0.5,
        _ => sim >= 0.68,
    }
}

/// Pick the best search hit for `title`/`year`, or `None` when nothing is
/// plausible (better to report "no match" than to write wrong metadata).
fn choose_best<'a>(hits: &'a [SearchHit], title: &str, year: Option<i32>) -> Option<&'a SearchHit> {
    let mut best: Option<(&SearchHit, f64)> = None;
    for hit in hits {
        let mut sim = title_similarity(title, hit.title.as_deref().unwrap_or(""));
        if let Some(orig) = &hit.original_title {
            sim = sim.max(title_similarity(title, orig));
        }
        if !is_plausible(sim, year, hit.year()) {
            continue;
        }
        let mut score = sim * 100.0;
        if let (Some(q), Some(h)) = (year, hit.year()) {
            score += match (q - h).abs() {
                0 => 40.0,
                1 => 25.0,
                2 => 8.0,
                _ => -40.0,
            };
        }
        // Small popularity/vote tie-breakers for same-title remakes.
        score += hit.popularity.unwrap_or(0.0).clamp(0.0, 100.0) * 0.05;
        score += hit.vote_average.unwrap_or(0.0).clamp(0.0, 10.0) * 0.2;
        if best.map(|(_, b)| score > b).unwrap_or(true) {
            best = Some((hit, score));
        }
    }
    best.map(|(hit, _)| hit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_titles_and_years_from_release_names() {
        assert_eq!(
            parse_title_year("A Bug's Life (1998)"),
            ("A Bug's Life".to_string(), Some(1998))
        );
        assert_eq!(
            parse_title_year("A Million Ways to Die in the West 2014 1080p BluRay x264"),
            ("A Million Ways to Die in the West".to_string(), Some(2014))
        );
        assert_eq!(
            parse_title_year("Blade.Runner.2049.2017.1080p.BluRay"),
            ("Blade Runner 2049".to_string(), Some(2017))
        );
        assert_eq!(
            parse_title_year("1917 (2019)"),
            ("1917".to_string(), Some(2019))
        );
        assert_eq!(
            parse_title_year("2001 A Space Odyssey (1968)"),
            ("2001 A Space Odyssey".to_string(), Some(1968))
        );
        assert_eq!(
            parse_title_year("The Matrix 1999 REMASTERED 2160p"),
            ("The Matrix".to_string(), Some(1999))
        );
        assert_eq!(
            parse_title_year("Some Film 1080p WEB-DL x265"),
            ("Some Film".to_string(), None)
        );
        assert_eq!(
            parse_title_year("Some.Film.720p.BluRay"),
            ("Some Film".to_string(), None)
        );
        // A bare year-only token is not treated as a year without a title.
        assert_eq!(parse_title_year("1917"), ("1917".to_string(), None));
        assert_eq!(
            parse_title_year("2049"),
            ("2049".to_string(), None)
        );
        assert_eq!(parse_title_year(""), (String::new(), None));
    }

    #[test]
    fn similarity_handles_articles_punctuation_and_remakes() {
        assert_eq!(title_similarity("The Matrix", "Matrix"), 1.0);
        assert_eq!(title_similarity("A Bug's Life", "A Bugs Life"), 1.0);
        assert!(title_similarity("Dune", "Dune: Part Two") < 0.8);
        assert!(title_similarity("Dune", "Totally Different Film") < 0.3);
        // UK vs US title: similar enough to match when the year agrees, but
        // not on its own.
        let hp = title_similarity(
            "Harry Potter and the Philosopher's Stone",
            "Harry Potter and the Sorcerer's Stone",
        );
        assert!(hp > 0.6 && hp < 0.86, "uk/us title similarity = {hp}");
        assert!(is_plausible(hp, Some(2001), Some(2001)));
        // Exact punctuation + case differences collapse to 1.0.
        assert_eq!(
            title_similarity("Spider-Man: No Way Home", "spiderman no way home"),
            1.0
        );
    }

    #[test]
    fn url_encoding_escapes_query_values() {
        assert_eq!(url_encode("A Bug's Life & More"), "A%20Bug%27s%20Life%20%26%20More");
        assert_eq!(url_encode("tt1234567"), "tt1234567");
    }

    #[test]
    fn api_url_puts_v3_key_in_query_and_v4_token_in_header() {
        let v3 = TmdbClient::new("0123456789abcdef0123456789abcdef");
        assert!(!v3.bearer);
        let url = v3.api_url("search/movie", &[("query", "Dune"), ("year", "2021")]);
        assert_eq!(
            url,
            "https://api.themoviedb.org/3/search/movie?api_key=0123456789abcdef0123456789abcdef&query=Dune&year=2021"
        );

        let v4 = TmdbClient::new("eyJhbGciOiJIUzI1NiJ9.eyJleHAiOjB9.signature");
        assert!(v4.bearer);
        let url = v4.api_url("search/movie", &[("query", "Dune")]);
        assert_eq!(
            url,
            "https://api.themoviedb.org/3/search/movie?query=Dune"
        );
    }

    #[test]
    fn choose_best_prefers_matching_title_and_year() {
        let hit = |id, title: &str, date: &str, pop: f64| SearchHit {
            id,
            title: Some(title.to_string()),
            original_title: None,
            release_date: Some(date.to_string()),
            popularity: Some(pop),
            vote_average: Some(7.0),
        };
        let hits = vec![
            hit(1, "Dune", "1984-12-14", 30.0),
            hit(2, "Dune", "2021-09-15", 90.0),
            hit(3, "Dune: Part Two", "2024-02-27", 120.0),
            hit(4, "Totally Unrelated", "2021-01-01", 500.0),
        ];
        // The year disambiguates the two "Dune" films.
        assert_eq!(choose_best(&hits, "Dune", Some(2021)).map(|h| h.id), Some(2));
        assert_eq!(choose_best(&hits, "Dune", Some(1984)).map(|h| h.id), Some(1));
        // No year: popularity decides between same-title films.
        assert_eq!(choose_best(&hits, "Dune", None).map(|h| h.id), Some(2));
        // A different movie is never forced onto an unrelated title.
        assert_eq!(choose_best(&hits, "Completely Different", None).map(|h| h.id), None);
        assert_eq!(choose_best(&hits, "Completely Different", Some(2021)).map(|h| h.id), None);
    }

    #[test]
    fn choose_best_uses_original_title_and_close_year() {
        let hits = vec![SearchHit {
            id: 7,
            title: Some("Spirited Away".to_string()),
            original_title: Some("Sen to Chihiro no kamikakushi".to_string()),
            release_date: Some("2001-07-20".to_string()),
            popularity: Some(50.0),
            vote_average: Some(8.5),
        }];
        assert_eq!(
            choose_best(&hits, "Sen to Chihiro no kamikakushi", None).map(|h| h.id),
            Some(7)
        );
        // Festival vs wide release: one year off is tolerated.
        assert_eq!(
            choose_best(&hits, "Spirited Away", Some(2002)).map(|h| h.id),
            Some(7)
        );
    }

    #[test]
    fn scraped_details_map_genres_credits_and_rating() {
        let json = r#"{
            "id": 603,
            "imdb_id": "tt0133093",
            "title": "The Matrix",
            "original_title": "The Matrix",
            "overview": "A hacker learns the truth.",
            "tagline": "Welcome to the Real World.",
            "release_date": "1999-03-30",
            "runtime": 136,
            "vote_average": 8.221,
            "vote_count": 25000,
            "poster_path": "/poster.jpg",
            "backdrop_path": "/backdrop.jpg",
            "genres": [{"id": 28, "name": "Action"}, {"id": 878, "name": "Science Fiction"}],
            "credits": {
                "cast": [
                    {"name": "Carrie-Anne Moss", "order": 2},
                    {"name": "Keanu Reeves", "order": 0},
                    {"name": "Laurence Fishburne", "order": 1},
                    {"name": "", "order": 3}
                ],
                "crew": [
                    {"name": "Lana Wachowski", "job": "Director"},
                    {"name": "Lilly Wachowski", "job": "Director"},
                    {"name": "Joel Silver", "job": "Producer"},
                    {"name": "Lana Wachowski", "job": "Writer"}
                ]
            }
        }"#;
        let details: MovieDetails = serde_json::from_str(json).expect("details fixture parses");
        let movie = details.into_scraped();
        assert_eq!(movie.tmdb_id, 603);
        assert_eq!(movie.imdb_id.as_deref(), Some("tt0133093"));
        assert_eq!(movie.title, "The Matrix");
        assert_eq!(movie.original_title, None, "same as title → omitted");
        assert_eq!(movie.year, Some(1999));
        assert_eq!(movie.runtime_secs, Some(136 * 60));
        assert_eq!(movie.rating, Some(8.221));
        assert_eq!(movie.genres, vec!["Action", "Science Fiction"]);
        assert_eq!(movie.directors, vec!["Lana Wachowski", "Lilly Wachowski"]);
        assert_eq!(
            movie.actors,
            vec!["Keanu Reeves", "Laurence Fishburne", "Carrie-Anne Moss"]
        );
        assert_eq!(movie.poster_path.as_deref(), Some("/poster.jpg"));
        assert_eq!(movie.backdrop_path.as_deref(), Some("/backdrop.jpg"));
    }

    #[test]
    fn details_without_votes_have_no_rating() {
        let json = r#"{"id": 1, "title": "Obscure", "vote_average": 0.0, "vote_count": 0}"#;
        let details: MovieDetails = serde_json::from_str(json).expect("minimal details parse");
        let movie = details.into_scraped();
        assert_eq!(movie.rating, None);
        assert_eq!(movie.vote_count, Some(0));
        assert_eq!(movie.runtime_secs, None);
        assert!(movie.genres.is_empty());
        assert!(movie.actors.is_empty());
    }

    #[test]
    fn sidecar_writes_are_atomic_and_never_overwrite() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("film-poster.jpg");
        assert!(write_sidecar_if_absent(&path, b"poster-bytes").expect("first write"));
        assert_eq!(fs::read(&path).expect("read back"), b"poster-bytes");
        // Second write must refuse and leave the original intact.
        assert!(!write_sidecar_if_absent(&path, b"other").expect("second write reported"));
        assert_eq!(fs::read(&path).expect("read back"), b"poster-bytes");
        // No temp debris left behind.
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .expect("read dir")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(leftovers, vec!["film-poster.jpg".to_string()]);
    }

    #[test]
    fn nfo_rendering_roundtrips_through_the_parser() {
        let movie = ScrapedMovie {
            tmdb_id: 603,
            imdb_id: Some("tt0133093".to_string()),
            title: "The Matrix & <Friends>".to_string(),
            original_title: Some("The Matrix".to_string()),
            year: Some(1999),
            plot: Some("A hacker learns the truth.\nLine two.".to_string()),
            tagline: Some("Welcome to the Real World.".to_string()),
            genres: vec!["Action".into(), "Science Fiction".into()],
            rating: Some(8.2),
            vote_count: Some(25000),
            runtime_secs: Some(136 * 60),
            poster_path: None,
            backdrop_path: None,
            directors: vec!["Lana Wachowski".into(), "Lilly Wachowski".into()],
            actors: vec!["Keanu Reeves".into(), "Carrie-Anne Moss".into()],
        };
        let xml = render_nfo(&movie);
        assert!(xml.contains("<title>The Matrix &amp; &lt;Friends&gt;</title>"), "{xml}");
        let parsed = super::super::nfo::parse_nfo(&xml).expect("rendered nfo is valid xml");
        assert_eq!(parsed.kind, Some(MediaKind::Movie));
        assert_eq!(parsed.title.as_deref(), Some("The Matrix & <Friends>"));
        assert_eq!(parsed.original_title.as_deref(), Some("The Matrix"));
        assert_eq!(parsed.year, Some(1999));
        assert_eq!(parsed.plot.as_deref(), Some("A hacker learns the truth.\nLine two."));
        assert_eq!(parsed.genres, vec!["Action", "Science Fiction"]);
        assert_eq!(parsed.rating, Some(8.2));
        assert_eq!(parsed.runtime_secs, Some(136 * 60));
        assert_eq!(parsed.directors, vec!["Lana Wachowski", "Lilly Wachowski"]);
        assert_eq!(parsed.actors, vec!["Keanu Reeves", "Carrie-Anne Moss"]);
        assert_eq!(parsed.tmdb_id, Some(603));
        assert_eq!(parsed.imdb_id.as_deref(), Some("tt0133093"));
    }
}
