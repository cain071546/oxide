//! Scraper verification against a local mock TMDB server.
//!
//! Nothing here touches the real internet: a tiny loopback HTTP server answers
//! the TMDB endpoints with canned JSON/image bodies, so the full request →
//! parse → match → download → sidecar path is exercised offline.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use oxide_core::library::db::Library;
use oxide_core::library::meta::{MediaEntry, MediaKind};
use oxide_core::library::nfo::read_nfo;
use oxide_core::library::tmdb::{
    ScrapeError, ScrapeOptions, ScrapeQuery, TmdbClient, apply_scraped, parse_title_year,
    query_for_entry, scrape_entry,
};

// ---------------------------------------------------------------------------
// Mock HTTP server
// ---------------------------------------------------------------------------

struct MockResponse {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
}

fn json(status: u16, body: &str) -> MockResponse {
    MockResponse {
        status,
        content_type: "application/json",
        body: body.as_bytes().to_vec(),
    }
}

fn image(body: &[u8]) -> MockResponse {
    MockResponse {
        status: 200,
        content_type: "image/jpeg",
        body: body.to_vec(),
    }
}

/// Loopback HTTP server. `handler` receives the request path (with query) and
/// returns the response. Every request head is recorded for assertions.
struct MockServer {
    base: String,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockServer {
    fn start(handler: impl Fn(&str) -> MockResponse + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        listener.set_nonblocking(true).expect("nonblocking listener");
        let addr = listener.local_addr().expect("local addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let handler = Arc::new(handler);
        let reqs = requests.clone();
        let stop_worker = stop.clone();
        let handle = std::thread::spawn(move || {
            while !stop_worker.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 8192];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let head = String::from_utf8_lossy(&buf[..n]).into_owned();
                        let path = head
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("/")
                            .to_string();
                        reqs.lock().expect("requests lock").push(head);
                        let resp = handler(&path);
                        let reason = match resp.status {
                            200 => "OK",
                            401 => "Unauthorized",
                            404 => "Not Found",
                            429 => "Too Many Requests",
                            _ => "Error",
                        };
                        let head_out = format!(
                            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            resp.status,
                            reason,
                            resp.content_type,
                            resp.body.len()
                        );
                        let _ = stream.write_all(head_out.as_bytes());
                        let _ = stream.write_all(&resp.body);
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        MockServer {
            base: format!("http://{addr}"),
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn client(&self, key: &str) -> TmdbClient {
        TmdbClient::with_bases(key, format!("{}/3", self.base), format!("{}/t/p", self.base))
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().expect("requests lock").clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

// ---------------------------------------------------------------------------
// TMDB fixtures
// ---------------------------------------------------------------------------

const SEARCH_2021: &str = r#"{
  "page": 1,
  "results": [
    {"id": 841, "title": "Dune", "original_title": "Dune", "release_date": "1984-12-14", "popularity": 35.0, "vote_average": 6.2},
    {"id": 438631, "title": "Dune", "original_title": "Dune", "release_date": "2021-09-15", "popularity": 120.5, "vote_average": 7.8},
    {"id": 693134, "title": "Dune: Part Two", "original_title": "Dune: Part Two", "release_date": "2024-02-27", "popularity": 200.0, "vote_average": 8.2},
    {"id": 999, "title": "Dune Drifters", "original_title": "Dune Drifters", "release_date": "2021-01-01", "popularity": 1.0, "vote_average": 3.0}
  ],
  "total_results": 4
}"#;

const DETAILS_DUNE_2021: &str = r#"{
  "id": 438631,
  "imdb_id": "tt1160419",
  "title": "Dune",
  "original_title": "Dune",
  "overview": "Paul Atreides, a brilliant and gifted young man born into a great destiny, must travel to the most dangerous planet in the universe.",
  "tagline": "Beyond fear, destiny awaits.",
  "release_date": "2021-09-15",
  "runtime": 155,
  "vote_average": 7.79,
  "vote_count": 12000,
  "poster_path": "/poster.jpg",
  "backdrop_path": "/backdrop.jpg",
  "genres": [{"id": 878, "name": "Science Fiction"}, {"id": 12, "name": "Adventure"}],
  "credits": {
    "cast": [
      {"name": "Timothée Chalamet", "order": 0},
      {"name": "Rebecca Ferguson", "order": 1},
      {"name": "Zendaya", "order": 2}
    ],
    "crew": [
      {"name": "Denis Villeneuve", "job": "Director"},
      {"name": "Jon Spaihts", "job": "Screenplay"}
    ]
  }
}"#;

const FIND_DUNE: &str = r#"{
  "movie_results": [
    {"id": 438631, "title": "Dune", "original_title": "Dune", "release_date": "2021-09-15", "popularity": 120.5, "vote_average": 7.8}
  ],
  "person_results": [],
  "tv_results": []
}"#;

const FAKE_POSTER: &[u8] = b"FAKE-POSTER-JPEG-BYTES";
const FAKE_FANART: &[u8] = b"FAKE-FANART-JPEG-BYTES";

/// Handler for the "Dune" fixture scenario.
fn dune_handler(path: &str) -> MockResponse {
    let (route, query) = path.split_once('?').unwrap_or((path, ""));
    match route {
        "/3/search/movie" => {
            if query.contains("query=Dune") {
                // 2021 is the only year TMDB returns Dune for in this fixture.
                if query.contains("year=2021") || !query.contains("year=") {
                    json(200, SEARCH_2021)
                } else {
                    json(200, r#"{"results":[]}"#)
                }
            } else {
                json(200, r#"{"results":[]}"#)
            }
        }
        "/3/movie/438631" => json(200, DETAILS_DUNE_2021),
        "/3/find/tt1160419" => json(200, FIND_DUNE),
        "/t/p/w780/poster.jpg" => image(FAKE_POSTER),
        "/t/p/w1280/backdrop.jpg" => image(FAKE_FANART),
        _ => json(404, r#"{"status_message":"not found"}"#),
    }
}

fn dune_entry(root: &Path) -> MediaEntry {
    // Raw filename-style title: no NFO, no tags, no year column.
    MediaEntry {
        path: root.join("Dune (2021) 1080p BluRay x264.mp4"),
        kind: MediaKind::Movie,
        title: "Dune (2021) 1080p BluRay x264".to_string(),
        ..MediaEntry::default()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn scrape_writes_nfo_poster_and_fanart_and_updates_the_entry() {
    let server = MockServer::start(dune_handler);
    let dir = tempfile::tempdir().expect("tempdir");
    let mut entry = dune_entry(dir.path());
    fs::write(&entry.path, b"not-a-real-video").expect("touch media file");

    // Query derivation: clean title + year out of the raw filename title.
    let query = query_for_entry(&entry);
    assert_eq!(query.title, "Dune");
    assert_eq!(query.year, Some(2021));
    assert!(query.imdb_id.is_none() && query.tmdb_id.is_none());

    let client = server.client("v3-test-key");
    let outcome = scrape_entry(&client, &entry, &ScrapeOptions::default()).expect("scrape succeeds");

    // Metadata resolved from the 2021 film, not the 1984 one or Part Two.
    let movie = &outcome.movie;
    assert_eq!(movie.tmdb_id, 438631);
    assert_eq!(movie.title, "Dune");
    assert_eq!(movie.year, Some(2021));
    assert_eq!(movie.imdb_id.as_deref(), Some("tt1160419"));
    assert_eq!(movie.runtime_secs, Some(155 * 60));
    assert_eq!(movie.rating, Some(7.79));
    assert_eq!(movie.genres, vec!["Science Fiction", "Adventure"]);
    assert_eq!(movie.directors, vec!["Denis Villeneuve"]);
    assert_eq!(movie.actors.len(), 3);
    assert!(movie.plot.as_deref().unwrap_or("").contains("Paul Atreides"));
    assert!(outcome.warnings.is_empty(), "warnings: {:?}", outcome.warnings);

    // Sidecars created next to the media file, using Kodi naming.
    let stem = "Dune (2021) 1080p BluRay x264";
    let nfo_path = dir.path().join(format!("{stem}.nfo"));
    let poster_path = dir.path().join(format!("{stem}-poster.jpg"));
    let fanart_path = dir.path().join(format!("{stem}-fanart.jpg"));
    assert_eq!(outcome.nfo_saved.as_deref(), Some(nfo_path.as_path()));
    assert_eq!(outcome.poster_saved.as_deref(), Some(poster_path.as_path()));
    assert_eq!(outcome.fanart_saved.as_deref(), Some(fanart_path.as_path()));
    assert_eq!(fs::read(&poster_path).expect("poster"), FAKE_POSTER);
    assert_eq!(fs::read(&fanart_path).expect("fanart"), FAKE_FANART);

    // The NFO is valid XML in the format the scanner already parses.
    let nfo = read_nfo(&nfo_path).expect("written nfo parses");
    assert_eq!(nfo.title.as_deref(), Some("Dune"));
    assert_eq!(nfo.year, Some(2021));
    assert_eq!(nfo.genres, vec!["Science Fiction", "Adventure"]);
    assert_eq!(nfo.rating, Some(7.8));
    assert_eq!(nfo.runtime_secs, Some(155 * 60));
    assert_eq!(nfo.directors, vec!["Denis Villeneuve"]);
    assert_eq!(nfo.actors.len(), 3);
    assert_eq!(nfo.imdb_id.as_deref(), Some("tt1160419"));
    assert_eq!(nfo.tmdb_id, Some(438631));

    // Local art lookup now finds the downloaded poster.
    assert_eq!(
        oxide_core::library::find_poster(&entry.path),
        Some(poster_path.clone())
    );

    // Metadata copied onto the entry.
    apply_scraped(&mut entry, movie);
    assert_eq!(entry.title, "Dune");
    assert_eq!(entry.year, Some(2021));
    assert_eq!(entry.rating, Some(7.79));
    assert_eq!(entry.runtime_secs, Some(155 * 60));
    assert_eq!(entry.genres, vec!["Science Fiction", "Adventure"]);
    assert_eq!(entry.tmdb_id, Some(438631));
    assert!(entry.scraped_at > 0);
    assert!(entry.plot.is_some());

    // Requests used the API key and ask for credits in the same call.
    let reqs = server.requests();
    assert!(
        reqs[0].starts_with("GET /3/search/movie?api_key=v3-test-key&query=Dune&include_adult=false&language=en-US&year=2021"),
        "first request: {}",
        reqs[0].lines().next().unwrap_or("")
    );
    assert!(reqs
        .iter()
        .any(|r| r.starts_with("GET /3/movie/438631?api_key=v3-test-key&append_to_response=credits")));
    assert!(reqs.iter().any(|r| r.starts_with("GET /t/p/w780/poster.jpg")));
    assert!(reqs.iter().any(|r| r.starts_with("GET /t/p/w1280/backdrop.jpg")));
}

#[test]
fn scrape_persists_scrape_markers_and_rescan_does_not_forget_them() {
    let server = MockServer::start(dune_handler);
    let dir = tempfile::tempdir().expect("tempdir");
    let mut entry = dune_entry(dir.path());
    fs::write(&entry.path, b"x").expect("touch media file");
    entry.size_bytes = 1;
    entry.mtime = 1_700_000_000;

    let mut lib = Library::open_in_memory().expect("library opens");
    lib.upsert(&mut entry).expect("insert plain entry");
    assert_eq!(entry.tmdb_id, None);
    assert_eq!(entry.scraped_at, 0);

    let client = server.client("v3-test-key");
    let outcome = scrape_entry(&client, &entry, &ScrapeOptions::default()).expect("scrape succeeds");
    apply_scraped(&mut entry, &outcome.movie);
    let scraped_at = entry.scraped_at;
    lib.upsert(&mut entry).expect("store scraped entry");

    let stored = lib
        .find_by_path(&entry.path)
        .expect("lookup works")
        .expect("entry exists");
    assert_eq!(stored.tmdb_id, Some(438631));
    assert_eq!(stored.scraped_at, scraped_at);
    assert_eq!(stored.title, "Dune");
    assert_eq!(stored.rating, Some(7.79));

    // A rescan rebuilds the entry from the file (no tmdb_id/scraped_at); the
    // stored scrape markers must survive, and the returned entry reflects it.
    let mut rescanned = MediaEntry {
        path: entry.path.clone(),
        kind: MediaKind::Movie,
        title: "Dune (2021) 1080p BluRay x264".to_string(),
        ..MediaEntry::default()
    };
    lib.upsert(&mut rescanned).expect("rescan upsert works");
    assert_eq!(rescanned.tmdb_id, Some(438631), "sticky tmdb id returned");
    assert_eq!(rescanned.scraped_at, scraped_at, "sticky scraped_at returned");
    let stored = lib
        .find_by_path(&entry.path)
        .expect("lookup works")
        .expect("entry exists");
    assert_eq!(stored.tmdb_id, Some(438631));
    assert_eq!(stored.scraped_at, scraped_at);
}

#[test]
fn rescrape_never_overwrites_existing_sidecars_and_makes_no_image_requests() {
    let server = MockServer::start(dune_handler);
    let dir = tempfile::tempdir().expect("tempdir");
    let entry = dune_entry(dir.path());
    fs::write(&entry.path, b"x").expect("touch media file");
    let client = server.client("v3-test-key");

    // First pass creates all three sidecars.
    let first = scrape_entry(&client, &entry, &ScrapeOptions::default()).expect("first scrape");
    assert!(first.nfo_saved.is_some() && first.poster_saved.is_some() && first.fanart_saved.is_some());

    // Pretend the user edited the NFO and replaced the poster by hand.
    let nfo_path = entry.path.with_extension("nfo");
    fs::write(&nfo_path, "<movie><title>Hand Curated</title></movie>").expect("rewrite nfo");
    let poster_path = dir.path().join("Dune (2021) 1080p BluRay x264-poster.jpg");
    fs::write(&poster_path, b"HAND-PICKED-POSTER").expect("rewrite poster");

    let before = server.requests().len();
    let second = scrape_entry(&client, &entry, &ScrapeOptions::default()).expect("second scrape");
    assert_eq!(second.nfo_saved, None, "existing NFO kept");
    assert_eq!(second.poster_saved, None, "existing poster kept");
    assert_eq!(second.fanart_saved, None, "existing fanart kept");
    assert!(second.warnings.is_empty(), "warnings: {:?}", second.warnings);
    assert_eq!(
        fs::read_to_string(&nfo_path).expect("nfo readable"),
        "<movie><title>Hand Curated</title></movie>"
    );
    assert_eq!(
        fs::read(&poster_path).expect("poster readable"),
        b"HAND-PICKED-POSTER"
    );
    // Only API calls happened: no poster/fanart downloads this time.
    let new_requests = &server.requests()[before..];
    assert!(!new_requests.iter().any(|r| r.starts_with("GET /t/p/")), "no image requests: {new_requests:?}");

    // Options can disable sidecars entirely while still returning metadata.
    let dir2 = tempfile::tempdir().expect("tempdir2");
    let entry2 = dune_entry(dir2.path());
    fs::write(&entry2.path, b"x").expect("touch media file");
    let opts = ScrapeOptions {
        write_nfo: false,
        download_poster: false,
        download_fanart: false,
    };
    let third = scrape_entry(&client, &entry2, &opts).expect("metadata-only scrape");
    assert!(third.nfo_saved.is_none() && third.poster_saved.is_none() && third.fanart_saved.is_none());
    assert_eq!(third.movie.tmdb_id, 438631);
    assert!(!entry2.path.with_extension("nfo").exists());
}

#[test]
fn nfo_imdb_id_is_used_for_an_exact_lookup_and_custom_nfo_is_kept() {
    let server = MockServer::start(dune_handler);
    let dir = tempfile::tempdir().expect("tempdir");
    let media = dir.path().join("old_name.avi");
    fs::write(&media, b"x").expect("touch media file");
    let custom = "<?xml version=\"1.0\"?>\n<movie>\n  <title>My Hand-Written Title</title>\n  <year>2021</year>\n  <imdbid>tt1160419</imdbid>\n</movie>\n";
    fs::write(dir.path().join("old_name.nfo"), custom).expect("write custom nfo");

    let mut entry = MediaEntry {
        path: media.clone(),
        kind: MediaKind::Movie,
        title: "My Hand-Written Title".to_string(),
        year: Some(2021),
        ..MediaEntry::default()
    };
    let query = query_for_entry(&entry);
    assert_eq!(query.imdb_id.as_deref(), Some("tt1160419"));
    assert_eq!(query.title, "My Hand-Written Title");

    let client = server.client("v3-test-key");
    let outcome = scrape_entry(&client, &entry, &ScrapeOptions::default()).expect("scrape succeeds");
    assert_eq!(outcome.movie.tmdb_id, 438631);
    assert_eq!(outcome.nfo_saved, None, "hand-written NFO must not be overwritten");
    assert_eq!(
        fs::read_to_string(dir.path().join("old_name.nfo")).expect("nfo readable"),
        custom
    );
    // Poster was still missing, so it was downloaded next to the media.
    assert!(dir.path().join("old_name-poster.jpg").is_file());

    // The /find endpoint was used; no fuzzy search was needed.
    let reqs = server.requests();
    assert!(
        reqs.iter().any(|r| r.starts_with("GET /3/find/tt1160419?api_key=v3-test-key&external_source=imdb_id")),
        "requests: {reqs:?}"
    );
    assert!(!reqs.iter().any(|r| r.starts_with("GET /3/search/movie")), "no search expected: {reqs:?}");

    // Applying the scrape updates the entry's metadata to the canonical TMDB values.
    apply_scraped(&mut entry, &outcome.movie);
    assert_eq!(entry.title, "Dune");
    assert_eq!(entry.tmdb_id, Some(438631));
}

#[test]
fn v4_read_access_token_is_sent_as_bearer_header() {
    let server = MockServer::start(dune_handler);
    let dir = tempfile::tempdir().expect("tempdir");
    let entry = dune_entry(dir.path());
    fs::write(&entry.path, b"x").expect("touch media file");
    let token = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ0ZXN0In0.c2lnbmF0dXJl";
    let client = server.client(token);
    let outcome = scrape_entry(&client, &entry, &ScrapeOptions::default()).expect("scrape succeeds");
    assert_eq!(outcome.movie.tmdb_id, 438631);

    let reqs = server.requests();
    let first = reqs.first().expect("at least one request");
    let has_bearer = first.lines().any(|line| {
        line.split_once(':').map(|(name, value)| {
            name.eq_ignore_ascii_case("authorization") && value.trim() == format!("Bearer {token}")
        }) == Some(true)
    });
    assert!(has_bearer, "auth header missing: {first}");
    assert!(
        !first.lines().next().unwrap_or("").contains("api_key="),
        "v4 token must not go in the query string: {first}"
    );
}

#[test]
fn api_errors_and_missing_matches_are_reported_cleanly() {
    // 401 from TMDB (bad key) is surfaced with TMDB's own message.
    let unauthorized = MockServer::start(|_path| {
        json(
            401,
            r#"{"success":false,"status_code":7,"status_message":"Invalid API key: You must be granted a valid key."}"#,
        )
    });
    let dir = tempfile::tempdir().expect("tempdir");
    let entry = dune_entry(dir.path());
    fs::write(&entry.path, b"x").expect("touch media file");
    let err = scrape_entry(&unauthorized.client("bad-key"), &entry, &ScrapeOptions::default())
        .expect_err("401 must fail");
    match err {
        ScrapeError::Api { status, message } => {
            assert_eq!(status, 401);
            assert!(message.contains("Invalid API key"), "message: {message}");
        }
        other => panic!("expected Api error, got {other:?}"),
    }

    // No results at all: search is retried without the year, then NoMatch.
    let empty = MockServer::start(|path| {
        if path.starts_with("/3/search/movie") {
            json(200, r#"{"results":[]}"#)
        } else {
            json(404, r#"{"status_message":"not found"}"#)
        }
    });
    let err = scrape_entry(&empty.client("key"), &entry, &ScrapeOptions::default())
        .expect_err("no results must fail");
    assert!(matches!(err, ScrapeError::NoMatch { .. }), "got {err:?}");
    let search_requests: Vec<String> = empty
        .requests()
        .into_iter()
        .filter(|r| r.starts_with("GET /3/search/movie"))
        .collect();
    assert_eq!(search_requests.len(), 2, "year-bound search, then unbound retry");
    assert!(search_requests[0].contains("year=2021"));
    assert!(!search_requests[1].contains("year="));

    // Empty key is rejected before any request is made.
    let client = empty.client("   ");
    let err = scrape_entry(&client, &entry, &ScrapeOptions::default()).expect_err("empty key fails");
    assert!(matches!(err, ScrapeError::MissingKey), "got {err:?}");

    // Only movies are scraped (audio/episode entries are rejected locally).
    let mut audio = entry.clone();
    audio.kind = MediaKind::Audio;
    let err = scrape_entry(&empty.client("key"), &audio, &ScrapeOptions::default())
        .expect_err("audio entry rejected");
    assert!(matches!(err, ScrapeError::UnsupportedKind(_)), "got {err:?}");
}

#[test]
fn scrape_options_and_entry_queries_cover_edge_cases() {
    // Defaults: create every kind of missing sidecar.
    let opts = ScrapeOptions::default();
    assert!(opts.write_nfo && opts.download_poster && opts.download_fanart);

    // Filename-derived title/year when the entry title is just the stem.
    let root = std::path::Path::new("C:/Media/Movies");
    let entry = MediaEntry {
        path: root.join("Blade Runner 2049 (2017) 2160p HDR.mkv"),
        kind: MediaKind::Movie,
        title: "Blade Runner 2049 (2017) 2160p HDR".to_string(),
        ..MediaEntry::default()
    };
    let query = query_for_entry(&entry);
    assert_eq!(query.title, "Blade Runner 2049");
    assert_eq!(query.year, Some(2017));

    // A clean NFO title/year stays untouched, and a stored tmdb_id is reused.
    let entry = MediaEntry {
        path: root.join("Some File.mkv"),
        kind: MediaKind::Movie,
        title: "The Grand Budapest Hotel".to_string(),
        year: Some(2014),
        tmdb_id: Some(120467),
        ..MediaEntry::default()
    };
    let query = query_for_entry(&entry);
    assert_eq!(query.title, "The Grand Budapest Hotel");
    assert_eq!(query.year, Some(2014));
    assert_eq!(query.tmdb_id, Some(120467));

    // A known TMDB id goes straight to /movie/{id} (no search, no find).
    let server = MockServer::start(dune_handler);
    let dir = tempfile::tempdir().expect("tempdir");
    let mut e = dune_entry(dir.path());
    e.tmdb_id = Some(438631);
    fs::write(&e.path, b"x").expect("touch media file");
    let mut opts = ScrapeOptions::default();
    opts.write_nfo = false;
    opts.download_poster = false;
    opts.download_fanart = false;
    let outcome = scrape_entry(&server.client("k"), &e, &opts).expect("scrape by id");
    assert_eq!(outcome.movie.tmdb_id, 438631);
    let reqs = server.requests();
    assert!(
        reqs[0].starts_with("GET /3/movie/438631?"),
        "known tmdb id should go straight to details: {}",
        reqs[0].lines().next().unwrap_or("")
    );
    assert!(!reqs.iter().any(|r| r.contains("search/movie")));
}

#[test]
fn legacy_library_database_is_migrated_and_settings_persist() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("old_library.db");

    // Old schema (before the scraper): no tmdb_id / scraped_at columns and no
    // settings table.
    {
        let conn = rusqlite::Connection::open(&db_path).expect("create legacy db");
        conn.execute_batch(
            "CREATE TABLE media (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                path TEXT NOT NULL UNIQUE,
                kind TEXT NOT NULL DEFAULT 'movie',
                title TEXT NOT NULL DEFAULT '',
                year INTEGER,
                plot TEXT,
                genres TEXT NOT NULL DEFAULT '',
                rating REAL,
                runtime_secs INTEGER,
                duration_secs REAL,
                width INTEGER NOT NULL DEFAULT 0,
                height INTEGER NOT NULL DEFAULT 0,
                has_video INTEGER NOT NULL DEFAULT 0,
                has_audio INTEGER NOT NULL DEFAULT 0,
                size_bytes INTEGER NOT NULL DEFAULT 0,
                mtime INTEGER NOT NULL DEFAULT 0,
                added_at INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE folders (path TEXT PRIMARY KEY, added_at INTEGER NOT NULL DEFAULT 0);
            INSERT INTO media (path, kind, title, year, added_at)
            VALUES ('C:/Movies/Old Film (1999).mp4', 'movie', 'Old Film', 1999, 1700000000);",
        )
        .expect("legacy schema");
    }

    // Opening with the new Library adds the missing columns, keeps the row.
    let mut lib = Library::open(&db_path).expect("legacy db opens + migrates");
    let entries = lib.all().expect("all works");
    assert_eq!(entries.len(), 1);
    let old = &entries[0];
    assert_eq!(old.title, "Old Film");
    assert_eq!(old.year, Some(1999));
    assert_eq!(old.tmdb_id, None);
    assert_eq!(old.scraped_at, 0);

    // Scraped data can be stored in the migrated database.
    let mut scraped = old.clone();
    scraped.tmdb_id = Some(603);
    scraped.scraped_at = 1_800_000_000;
    scraped.title = "The Matrix".to_string();
    lib.upsert(&mut scraped).expect("upsert into migrated db");
    let back = lib
        .find_by_path(&old.path)
        .expect("lookup works")
        .expect("entry exists");
    assert_eq!(back.tmdb_id, Some(603));
    assert_eq!(back.scraped_at, 1_800_000_000);
    assert_eq!(back.title, "The Matrix");

    // Settings: set, overwrite, clear; persisted across reopen.
    assert_eq!(lib.setting("tmdb_api_key").expect("setting works"), None);
    lib.set_setting("tmdb_api_key", "first-key").expect("set key");
    assert_eq!(
        lib.setting("tmdb_api_key").expect("setting works").as_deref(),
        Some("first-key")
    );
    lib.set_setting("tmdb_api_key", "second-key").expect("overwrite key");
    drop(lib);
    let mut lib = Library::open(&db_path).expect("reopen works");
    assert_eq!(
        lib.setting("tmdb_api_key").expect("setting works").as_deref(),
        Some("second-key")
    );
    lib.set_setting("tmdb_api_key", "").expect("clear key");
    assert_eq!(lib.setting("tmdb_api_key").expect("setting works"), None);
    // Reopening a migrated database again is a no-op.
    drop(lib);
    let lib = Library::open(&db_path).expect("second reopen works");
    assert_eq!(lib.count().expect("count"), 1);
}

/// Live smoke test against the real TMDB service. Ignored by default because
/// it uses the network. Run with:
/// `cargo test -p oxide-core --test scraper live_tmdb -- --ignored --nocapture`
///
/// With `TMDB_API_KEY` set it resolves Dune (2021) for real and downloads its
/// poster. Without a key it verifies that TMDB is reachable through rustls and
/// that an invalid key is reported as a 401 `Api` error.
#[test]
#[ignore = "hits the real TMDB API (network)"]
fn live_tmdb_smoke() {
    let key = std::env::var("TMDB_API_KEY").unwrap_or_default();
    let query = ScrapeQuery {
        title: "Dune".to_string(),
        year: Some(2021),
        ..ScrapeQuery::default()
    };
    if key.trim().is_empty() {
        let client = TmdbClient::new("00000000000000000000000000000000");
        match client.resolve(&query) {
            Err(ScrapeError::Api { status, message }) => {
                assert_eq!(status, 401, "unexpected TMDB status {status}: {message}");
                assert!(message.to_ascii_lowercase().contains("invalid api key"), "message: {message}");
                eprintln!("live TMDB reachable; invalid key rejected: {message}");
            }
            other => panic!("expected a 401 Api error from TMDB, got {other:?}"),
        }
        return;
    }

    let client = TmdbClient::new(key);
    let movie = client.resolve(&query).expect("live lookup succeeds");
    eprintln!(
        "live TMDB matched: id={} title={:?} year={:?} runtime={:?} rating={:?}",
        movie.tmdb_id, movie.title, movie.year, movie.runtime_secs, movie.rating
    );
    assert_eq!(movie.tmdb_id, 438631, "Dune (2021)");
    assert_eq!(movie.year, Some(2021));
    assert_eq!(movie.title, "Dune");
    let poster = movie.poster_path.clone().expect("poster path");
    let bytes = client
        .download_image("w780", &poster)
        .expect("poster downloads from the image CDN");
    assert!(bytes.len() > 10_000, "poster size {}", bytes.len());
    eprintln!("poster {poster} downloaded: {} bytes", bytes.len());
}

#[test]
fn nfo_parser_reads_provider_ids_variants() {
    let xml = r#"<movie>
        <title>X</title>
        <uniqueid type="imdb">tt1234567</uniqueid>
        <uniqueid type="tmdb" default="true">555</uniqueid>
    </movie>"#;
    let nfo = oxide_core::library::parse_nfo(xml).expect("nfo parses");
    assert_eq!(nfo.imdb_id.as_deref(), Some("tt1234567"));
    assert_eq!(nfo.tmdb_id, Some(555));

    let xml = r#"<movie><title>Y</title><id>tt7654321</id><tmdbid>42</tmdbid></movie>"#;
    let nfo = oxide_core::library::parse_nfo(xml).expect("nfo parses");
    assert_eq!(nfo.imdb_id.as_deref(), Some("tt7654321"));
    assert_eq!(nfo.tmdb_id, Some(42));

    // Non-id values are ignored rather than stored as ids.
    let xml = r#"<movie><title>Z</title><id>999</id><imdbid>not-an-id</imdbid></movie>"#;
    let nfo = oxide_core::library::parse_nfo(xml).expect("nfo parses");
    assert_eq!(nfo.imdb_id, None);
    assert_eq!(nfo.tmdb_id, None);

    // `parse_title_year` is re-exported for callers that only need the name.
    assert_eq!(parse_title_year("Arrival (2016)"), ("Arrival".to_string(), Some(2016)));
}
