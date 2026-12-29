//! SQLite-backed library storage (rusqlite, bundled SQLite).
//!
//! Three tables: `media` (one row per scanned file), `folders` (the folders
//! the user registered for scanning, so the library survives restarts) and
//! `settings` (small key/value preferences such as the TMDB API key).

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::meta::{MediaEntry, MediaKind};

/// Errors from the library store.
#[derive(thiserror::Error, Debug)]
pub enum LibError {
    /// SQLite reported an error.
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// Filesystem access failed.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// A handle to the local media library database.
pub struct Library {
    conn: Connection,
}

/// Schema (applied idempotently on every open).
const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS media (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    path         TEXT NOT NULL UNIQUE,
    kind         TEXT NOT NULL DEFAULT 'movie',
    title        TEXT NOT NULL DEFAULT '',
    season       INTEGER,
    episode      INTEGER,
    year         INTEGER,
    plot         TEXT,
    genres       TEXT NOT NULL DEFAULT '',
    rating       REAL,
    runtime_secs INTEGER,
    duration_secs REAL,
    width        INTEGER NOT NULL DEFAULT 0,
    height       INTEGER NOT NULL DEFAULT 0,
    has_video    INTEGER NOT NULL DEFAULT 0,
    has_audio    INTEGER NOT NULL DEFAULT 0,
    size_bytes   INTEGER NOT NULL DEFAULT 0,
    mtime        INTEGER NOT NULL DEFAULT 0,
    added_at     INTEGER NOT NULL DEFAULT 0,
    tmdb_id      INTEGER,
    scraped_at   INTEGER NOT NULL DEFAULT 0,
    nfo_mtime        INTEGER NOT NULL DEFAULT 0,
    nfo_size_bytes   INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_media_title ON media(title COLLATE NOCASE);
CREATE TABLE IF NOT EXISTS folders (
    path     TEXT PRIMARY KEY,
    added_at INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS settings (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
"#;

impl Library {
    /// Open (creating if needed) the library database at `path`.
    pub fn open(path: &Path) -> Result<Self, LibError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        Self::from_conn(Connection::open(path)?)
    }

    /// Open a throw-away in-memory library (tests / fallback).
    pub fn open_in_memory() -> Result<Self, LibError> {
        Self::from_conn(Connection::open_in_memory()?)
    }

    fn from_conn(conn: Connection) -> Result<Self, LibError> {
        // A second connection to the same file is opened when a scan runs on
        // a background thread: wait briefly for locks instead of failing
        // with SQLITE_BUSY, and let WAL mode keep readers unblocked while
        // the scanner writes. (On in-memory databases WAL is a no-op.)
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let _: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
        conn.execute_batch(SCHEMA)?;
        migrate(&conn)?;
        Ok(Self { conn })
    }

    /// Insert `entry` or update the existing row with the same path.
    ///
    /// Fills `entry.id` and `entry.added_at` from the stored row; on update
    /// the original `added_at` is preserved.
    pub fn upsert(&mut self, entry: &mut MediaEntry) -> Result<(), LibError> {
        let path = entry.path.to_string_lossy().into_owned();
        let genres = entry.genres.join(" / ");
        // Scrape markers are sticky: a plain rescan (which rebuilds the entry
        // from scratch, without tmdb_id/scraped_at) must not forget that the
        // row was scraped before.
        self.conn.execute(
            "INSERT INTO media (path, kind, title, season, episode, year, plot, genres, rating, runtime_secs,
                                 duration_secs, width, height, has_video, has_audio,
                                 size_bytes, mtime, added_at, tmdb_id, scraped_at,
                                 nfo_mtime, nfo_size_bytes)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22)
             ON CONFLICT(path) DO UPDATE SET
                kind = excluded.kind,
                title = excluded.title,
                season = excluded.season,
                episode = excluded.episode,
                year = excluded.year,
                plot = excluded.plot,
                genres = excluded.genres,
                rating = excluded.rating,
                runtime_secs = excluded.runtime_secs,
                duration_secs = excluded.duration_secs,
                width = excluded.width,
                height = excluded.height,
                has_video = excluded.has_video,
                has_audio = excluded.has_audio,
                size_bytes = excluded.size_bytes,
                mtime = excluded.mtime,
                tmdb_id = COALESCE(excluded.tmdb_id, media.tmdb_id),
                scraped_at = CASE WHEN excluded.scraped_at > 0
                                  THEN excluded.scraped_at ELSE media.scraped_at END,
                nfo_mtime = excluded.nfo_mtime,
                nfo_size_bytes = excluded.nfo_size_bytes",
            params![
                path,
                entry.kind.as_db(),
                entry.title,
                entry.season.map(|s| s as i64),
                entry.episode.map(|e| e as i64),
                entry.year,
                entry.plot,
                genres,
                entry.rating,
                entry.runtime_secs.map(i64::from),
                entry.duration_secs,
                i64::from(entry.width),
                i64::from(entry.height),
                entry.has_video as i64,
                entry.has_audio as i64,
                entry.size_bytes as i64,
                entry.mtime,
                unix_now(),
                entry.tmdb_id.map(|id| id as i64),
                entry.scraped_at,
                entry.nfo_mtime,
                entry.nfo_size_bytes,
            ],
        )?;

        // Read back the stored values (id, added_at, and the effective scrape
        // markers, which may come from the previous row on conflict).
        let (id, added_at, tmdb_id, scraped_at, nfo_mtime, nfo_size_bytes): (
            i64,
            i64,
            Option<i64>,
            i64,
            i64,
            i64,
        ) = self.conn.query_row(
            "SELECT id, added_at, tmdb_id, scraped_at, nfo_mtime, nfo_size_bytes
             FROM media WHERE path = ?1",
            params![path],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )?;
        entry.id = id;
        entry.added_at = added_at;
        entry.tmdb_id = tmdb_id.filter(|v| *v > 0).map(|v| v as u64);
        entry.scraped_at = scraped_at;
        entry.nfo_mtime = nfo_mtime;
        entry.nfo_size_bytes = nfo_size_bytes;
        self.apply_playback_state(entry);
        Ok(())
    }

    /// All entries, ordered by title (case-insensitive), then year and path.
    pub fn all(&self) -> Result<Vec<MediaEntry>, LibError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, path, kind, title, season, episode, year, plot, genres, rating, runtime_secs,
                    duration_secs, width, height, has_video, has_audio, size_bytes, mtime, added_at,
                    tmdb_id, scraped_at, nfo_mtime, nfo_size_bytes
             FROM media
             ORDER BY title COLLATE NOCASE, year, path",
        )?;
        let rows = stmt.query_map([], row_to_entry)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        drop(stmt);
        let (progress, watched, last_played) = self.playback_state()?;
        for entry in &mut out {
            let key = entry.path.to_string_lossy();
            entry.progress_secs = progress.get(key.as_ref()).copied();
            entry.watched = watched.contains(key.as_ref());
            entry.last_played_at = last_played.get(key.as_ref()).copied().unwrap_or(0);
        }
        Ok(out)
    }

    /// Look up one entry by its media path.
    pub fn find_by_path(&self, path: &Path) -> Result<Option<MediaEntry>, LibError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, path, kind, title, season, episode, year, plot, genres, rating, runtime_secs,
                    duration_secs, width, height, has_video, has_audio, size_bytes, mtime, added_at,
                    tmdb_id, scraped_at, nfo_mtime, nfo_size_bytes
             FROM media WHERE path = ?1",
        )?;
        let mut entry = stmt
            .query_row(params![path.to_string_lossy()], row_to_entry)
            .optional()?;
        if let Some(e) = entry.as_mut() {
            self.apply_playback_state(e);
        }
        Ok(entry)
    }

    /// Delete the entry for `path` (and its saved resume position, so a
    /// removed file does not resurrect its progress if it is scanned again
    /// later). Returns whether a row was removed.
    pub fn remove(&mut self, path: &Path) -> Result<bool, LibError> {
        let n = self.conn.execute(
            "DELETE FROM media WHERE path = ?1",
            params![path.to_string_lossy()],
        )?;
        delete_playback_state(&self.conn, &path.to_string_lossy())?;
        Ok(n > 0)
    }

    /// Drop entries whose media file no longer exists on disk.
    pub fn remove_missing(&mut self) -> Result<usize, LibError> {
        let paths: Vec<String> = {
            let mut stmt = self.conn.prepare("SELECT path FROM media")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        let mut removed = 0;
        for path in paths {
            if !Path::new(&path).is_file() {
                removed += self.conn.execute(
                    "DELETE FROM media WHERE path = ?1",
                    params![&path],
                )?;
                // Drop the orphaned playback state too, or the settings
                // table grows forever with progress for files long gone.
                delete_playback_state(&self.conn, &path)?;
            }
        }
        Ok(removed)
    }

    /// Number of entries in the library.
    pub fn count(&self) -> Result<usize, LibError> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM media", [], |row| row.get(0))?;
        Ok(n as usize)
    }

    /// Remember a scanned folder (idempotent).
    pub fn add_folder(&mut self, path: &Path) -> Result<(), LibError> {
        self.conn.execute(
            "INSERT INTO folders (path, added_at) VALUES (?1, ?2)
             ON CONFLICT(path) DO NOTHING",
            params![path.to_string_lossy(), unix_now()],
        )?;
        Ok(())
    }

    /// Drop a registered scan folder and the library entries under it.
    ///
    /// Returns how many media entries were removed along with the folder.
    pub fn remove_folder(&mut self, path: &Path) -> Result<usize, LibError> {
        self.conn.execute(
            "DELETE FROM folders WHERE path = ?1",
            params![path.to_string_lossy()],
        )?;
        let paths: Vec<String> = {
            let mut stmt = self.conn.prepare("SELECT path FROM media")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        let mut removed = 0;
        for p in paths {
            if Path::new(&p).starts_with(path) {
                removed += self.conn.execute(
                    "DELETE FROM media WHERE path = ?1",
                    params![&p],
                )?;
                delete_playback_state(&self.conn, &p)?;
            }
        }
        Ok(removed)
    }

    /// Registered scan folders, in registration order.
    pub fn folders(&self) -> Result<Vec<PathBuf>, LibError> {
        let mut stmt = self
            .conn
            .prepare("SELECT path FROM folders ORDER BY added_at, path")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(PathBuf::from(row?));
        }
        Ok(out)
    }

    /// Read a settings value (e.g. the TMDB API key), if set.
    pub fn setting(&self, key: &str) -> Result<Option<String>, LibError> {
        let value = self
            .conn
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(value.filter(|v| !v.is_empty()))
    }

    /// Store a settings value; an empty value removes the key.
    pub fn set_setting(&mut self, key: &str, value: &str) -> Result<(), LibError> {
        if value.is_empty() {
            self.conn
                .execute("DELETE FROM settings WHERE key = ?1", params![key])?;
        } else {
            self.conn.execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )?;
        }
        Ok(())
    }

    /// Saved playback position in seconds for `path`, if one was recorded.
    pub fn progress(&self, path: &Path) -> Result<Option<f64>, LibError> {
        let key = progress_key(path);
        let Some(value) = self.setting(&key)? else {
            return Ok(None);
        };
        Ok(value
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|secs| secs.is_finite() && *secs > 0.0))
    }

    /// Record the playback position for `path` so the next open resumes
    /// there. Zero, negative or non-finite values clear the saved position.
    pub fn set_progress(&mut self, path: &Path, secs: f64) -> Result<(), LibError> {
        let key = progress_key(path);
        if secs.is_finite() && secs > 0.0 {
            self.set_setting(&key, &format!("{secs:.3}"))
        } else {
            self.set_setting(&key, "")
        }
    }

    /// Mark `path` watched (or clear the mark). Watched state is a
    /// settings entry, independent of the media row, like progress.
    pub fn set_watched(&mut self, path: &Path, watched: bool) -> Result<(), LibError> {
        let key = watched_key(path);
        if watched {
            self.set_setting(&key, "1")
        } else {
            self.set_setting(&key, "")
        }
    }

    /// Whether `path` is currently marked watched.
    pub fn is_watched(&self, path: &Path) -> Result<bool, LibError> {
        Ok(self.setting(&watched_key(path))?.is_some_and(|v| v == "1"))
    }

    /// Record when `path` was last played (Unix seconds; 0 clears). Used
    /// to order the Continue Watching shelf most-recently-played first.
    pub fn set_last_played(&mut self, path: &Path, unix_secs: i64) -> Result<(), LibError> {
        let key = last_played_key(path);
        if unix_secs > 0 {
            self.set_setting(&key, &unix_secs.to_string())
        } else {
            self.set_setting(&key, "")
        }
    }

    /// Fill an entry's playback-state fields (watched / progress /
    /// last-played) from the settings table.
    fn apply_playback_state(&self, entry: &mut MediaEntry) {
        entry.progress_secs = self.progress(&entry.path).ok().flatten();
        entry.watched = self.is_watched(&entry.path).unwrap_or(false);
        entry.last_played_at = self
            .setting(&last_played_key(&entry.path))
            .ok()
            .flatten()
            .and_then(|v| v.trim().parse::<i64>().ok())
            .unwrap_or(0);
    }

    /// Playback state for every path at once (for `Library::all`): one
    /// settings scan instead of three queries per entry.
    fn playback_state(
        &self,
    ) -> Result<
        (
            std::collections::HashMap<String, f64>,
            std::collections::HashSet<String>,
            std::collections::HashMap<String, i64>,
        ),
        LibError,
    > {
        let mut progress = std::collections::HashMap::new();
        let mut watched = std::collections::HashSet::new();
        let mut last_played = std::collections::HashMap::new();
        let mut stmt = self.conn.prepare("SELECT key, value FROM settings")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (key, value) = row?;
            if let Some(path) = key.strip_prefix("progress:") {
                if let Ok(secs) = value.trim().parse::<f64>() {
                    if secs.is_finite() && secs > 0.0 {
                        progress.insert(path.to_string(), secs);
                    }
                }
            } else if let Some(path) = key.strip_prefix("watched:") {
                if value == "1" {
                    watched.insert(path.to_string());
                }
            } else if let Some(path) = key.strip_prefix("lastplayed:") {
                if let Ok(secs) = value.trim().parse::<i64>() {
                    if secs > 0 {
                        last_played.insert(path.to_string(), secs);
                    }
                }
            }
        }
        Ok((progress, watched, last_played))
    }
}

/// Settings key under which a media file's resume position is stored.
fn progress_key(path: &Path) -> String {
    format!("progress:{}", path.to_string_lossy())
}

/// Settings key for a media file's watched flag.
fn watched_key(path: &Path) -> String {
    format!("watched:{}", path.to_string_lossy())
}

/// Settings key for a media file's last-played timestamp (Unix seconds).
fn last_played_key(path: &Path) -> String {
    format!("lastplayed:{}", path.to_string_lossy())
}

/// Delete every playback-state settings entry for a path string (progress,
/// watched, last-played) — used when its library row goes away.
fn delete_playback_state(conn: &Connection, path: &str) -> rusqlite::Result<()> {
    for prefix in ["progress:", "watched:", "lastplayed:"] {
        conn.execute(
            "DELETE FROM settings WHERE key = ?1",
            params![format!("{prefix}{path}")],
        )?;
    }
    Ok(())
}

/// Bring databases created by older Oxide versions up to the current schema.
///
/// `CREATE TABLE IF NOT EXISTS` leaves existing tables untouched, so columns
/// added later (the scrape markers) are appended here when missing.
fn migrate(conn: &Connection) -> Result<(), LibError> {
    let mut stmt = conn.prepare("PRAGMA table_info(media)")?;
    let columns: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    drop(stmt);
    if !columns.iter().any(|c| c == "tmdb_id") {
        conn.execute_batch("ALTER TABLE media ADD COLUMN tmdb_id INTEGER")?;
    }
    if !columns.iter().any(|c| c == "scraped_at") {
        conn.execute_batch(
            "ALTER TABLE media ADD COLUMN scraped_at INTEGER NOT NULL DEFAULT 0",
        )?;
    }
    if !columns.iter().any(|c| c == "season") {
        conn.execute_batch("ALTER TABLE media ADD COLUMN season INTEGER")?;
    }
    if !columns.iter().any(|c| c == "episode") {
        conn.execute_batch("ALTER TABLE media ADD COLUMN episode INTEGER")?;
    }
    // NFO sidecar fingerprints (mtime in ns + size): rows migrated from an
    // older database read as 0 ("unknown"), so the next rescan re-probes
    // files that have a sidecar once and then records the real values.
    if !columns.iter().any(|c| c == "nfo_mtime") {
        conn.execute_batch("ALTER TABLE media ADD COLUMN nfo_mtime INTEGER NOT NULL DEFAULT 0")?;
    }
    if !columns.iter().any(|c| c == "nfo_size_bytes") {
        conn.execute_batch(
            "ALTER TABLE media ADD COLUMN nfo_size_bytes INTEGER NOT NULL DEFAULT 0",
        )?;
    }
    Ok(())
}

/// Current wall-clock time as Unix seconds (0 if the clock is before 1970).
pub(crate) fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Map one `media` row to a [`MediaEntry`].
fn row_to_entry(row: &Row<'_>) -> rusqlite::Result<MediaEntry> {
    let kind: String = row.get(2)?;
    let genres: String = row.get(8)?;
    let runtime_secs: Option<i64> = row.get(10)?;
    Ok(MediaEntry {
        id: row.get(0)?,
        path: PathBuf::from(row.get::<_, String>(1)?),
        kind: MediaKind::from_db(&kind).unwrap_or_default(),
        title: row.get(3)?,
        season: row.get::<_, Option<i64>>(4)?.map(|v| v as u32),
        episode: row.get::<_, Option<i64>>(5)?.map(|v| v as u32),
        year: row.get(6)?,
        plot: row.get(7)?,
        genres: genres
            .split(" / ")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        rating: row.get(9)?,
        runtime_secs: runtime_secs.map(|v| v.max(0) as u32),
        duration_secs: row.get(11)?,
        width: row.get::<_, i64>(12)?.max(0) as u32,
        height: row.get::<_, i64>(13)?.max(0) as u32,
        has_video: row.get::<_, i64>(14)? != 0,
        has_audio: row.get::<_, i64>(15)? != 0,
        size_bytes: row.get::<_, i64>(16)?.max(0) as u64,
        mtime: row.get(17)?,
        added_at: row.get(18)?,
        tmdb_id: row.get::<_, Option<i64>>(19)?.filter(|v| *v > 0).map(|v| v as u64),
        scraped_at: row.get(20)?,
        nfo_mtime: row.get(21)?,
        nfo_size_bytes: row.get(22)?,
        // Playback state lives in the settings table; `all`/`find_by_path`
        // fill these in after mapping the row.
        watched: false,
        progress_secs: None,
        last_played_at: 0,
    })
}
