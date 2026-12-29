//! Library verification: NFO parsing, embedded tags, SQLite store, scanning.
//!
//! All tests are local-only and use real files in temp folders: the generated
//! video clip (`sample.mp4`), the tagged audio fixture (`tune.flac`) and NFO
//! sidecars written by the tests.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use oxide_core::decode::ffmpeg::resolve;
use oxide_core::decode::probe::probe;
use oxide_core::library::db::Library;
use oxide_core::library::meta::{MediaEntry, MediaKind};
use oxide_core::library::art::find_poster;
use oxide_core::library::nfo::parse_nfo;
use oxide_core::library::scan::{
    rescan_all, rescan_all_with_progress, scan_into, scan_into_with_progress,
};

/// Path to a file under `tools/testMedia/`.
fn fixture(name: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("..");
    p.push("tools");
    p.push("testMedia");
    p.push(name);
    p
}

const MOVIE_NFO: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<movie>
  <title>Sample Film (Oxide Test)</title>
  <originaltitle>Original Sample</originaltitle>
  <year>2024</year>
  <plot>A test pattern that dreams of being a film.</plot>
  <genre>Animation / Short</genre>
  <genre>Demo</genre>
  <genre>animation</genre>
  <rating>7.5/10</rating>
  <runtime>5</runtime>
  <director>Test Pattern</director>
  <director>Color Bars</director>
  <actor><name>Color Bars</name><role>Lead</role></actor>
  <actor><name>Timecode</name><role>Support</role></actor>
</movie>
"#;

const EPISODE_NFO: &str = r#"<episodedetails>
  <title>The Pilot</title>
  <season>1</season>
  <episode>2</episode>
  <plot>It begins.</plot>
  <year>2023-09-01</year>
</episodedetails>"#;

#[test]
fn nfo_parses_movie_sidecar() {
    let nfo = parse_nfo(MOVIE_NFO).expect("valid movie nfo parses");
    assert_eq!(nfo.kind, Some(MediaKind::Movie));
    assert_eq!(nfo.title.as_deref(), Some("Sample Film (Oxide Test)"));
    assert_eq!(nfo.original_title.as_deref(), Some("Original Sample"));
    assert_eq!(nfo.year, Some(2024));
    assert_eq!(nfo.plot.as_deref(), Some("A test pattern that dreams of being a film."));
    assert_eq!(nfo.genres, vec!["Animation", "Short", "Demo"]);
    assert_eq!(nfo.rating, Some(7.5));
    assert_eq!(nfo.runtime_secs, Some(300));
    assert_eq!(nfo.directors, vec!["Test Pattern", "Color Bars"]);
    assert_eq!(nfo.actors, vec!["Color Bars", "Timecode"]);
}

#[test]
fn nfo_parses_episode_sidecar() {
    let nfo = parse_nfo(EPISODE_NFO).expect("valid episode nfo parses");
    assert_eq!(nfo.kind, Some(MediaKind::Episode));
    assert_eq!(nfo.title.as_deref(), Some("The Pilot"));
    assert_eq!(nfo.season, Some(1));
    assert_eq!(nfo.episode, Some(2));
    assert_eq!(nfo.year, Some(2023));
    assert!(nfo.rating.is_none());
}

#[test]
fn nfo_rejects_broken_xml() {
    assert!(parse_nfo("<movie><title>Unclosed").is_err());
}

#[test]
fn probe_reads_embedded_tags_from_audio() {
    let tune = fixture("tune.flac");
    assert!(tune.exists(), "tune.flac fixture present at {}", tune.display());
    let bin = resolve().expect("ffmpeg resolves");
    let info = probe(&tune, &bin);
    assert!(info.has_audio && !info.has_video, "audio-only file");
    assert_eq!(info.tags.title.as_deref(), Some("Oxide Test Tone"));
    assert_eq!(info.tags.artist.as_deref(), Some("The Decoders"));
    assert_eq!(info.tags.album.as_deref(), Some("Sidecar Sessions"));
    assert_eq!(info.tags.genre.as_deref(), Some("Electronic; Test"));
    assert_eq!(info.tags.date.as_deref(), Some("2024"));
}

/// Minimal valid entry for DB round-trip tests.
fn sample_entry(path: &Path, title: &str) -> MediaEntry {
    MediaEntry {
        path: path.to_path_buf(),
        kind: MediaKind::Movie,
        title: title.to_string(),
        year: Some(2024),
        plot: Some("A plot.".to_string()),
        genres: vec!["Action".into(), "Sci-Fi".into()],
        rating: Some(8.25),
        runtime_secs: Some(5400),
        duration_secs: Some(5400.5),
        width: 1920,
        height: 1080,
        has_video: true,
        has_audio: true,
        size_bytes: 123_456,
        mtime: 1_700_000_000,
        ..MediaEntry::default()
    }
}

#[test]
fn library_db_roundtrip_preserves_fields() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut lib = Library::open_in_memory().expect("in-memory library opens");

    let mut entry = sample_entry(&dir.path().join("film.mp4"), "Film");
    lib.upsert(&mut entry).expect("insert works");
    assert!(entry.id > 0, "id assigned on insert");
    assert!(entry.added_at > 0, "added_at assigned on insert");
    let first_added = entry.added_at;

    // Round-trip every field.
    let back = lib
        .find_by_path(&dir.path().join("film.mp4"))
        .expect("lookup works")
        .expect("entry exists");
    assert_eq!(back.id, entry.id);
    assert_eq!(back.kind, MediaKind::Movie);
    assert_eq!(back.title, "Film");
    assert_eq!(back.year, Some(2024));
    assert_eq!(back.plot.as_deref(), Some("A plot."));
    assert_eq!(back.genres, vec!["Action", "Sci-Fi"]);
    assert_eq!(back.rating, Some(8.25));
    assert_eq!(back.runtime_secs, Some(5400));
    assert_eq!(back.duration_secs, Some(5400.5));
    assert_eq!((back.width, back.height), (1920, 1080));
    assert!(back.has_video && back.has_audio);
    assert_eq!(back.size_bytes, 123_456);
    assert_eq!(back.mtime, 1_700_000_000);
    assert_eq!(back.added_at, first_added);

    // Updating the same path keeps the id and added_at, changes the metadata.
    let mut updated = sample_entry(&dir.path().join("film.mp4"), "Film Renamed");
    updated.kind = MediaKind::Audio;
    updated.genres = vec![];
    updated.year = None;
    lib.upsert(&mut updated).expect("update works");
    assert_eq!(updated.id, entry.id, "id preserved on update");
    assert_eq!(updated.added_at, first_added, "added_at preserved on update");
    assert_eq!(lib.count().expect("count works"), 1);
    let back = lib.all().expect("all works");
    assert_eq!(back.len(), 1);
    assert_eq!(back[0].title, "Film Renamed");
    assert_eq!(back[0].kind, MediaKind::Audio);
    assert!(back[0].genres.is_empty());
    assert_eq!(back[0].year, None);

    // Removal.
    assert!(lib.remove(&dir.path().join("film.mp4")).expect("remove works"));
    assert_eq!(lib.count().expect("count works"), 0);
    assert!(lib
        .find_by_path(&dir.path().join("film.mp4"))
        .expect("lookup works")
        .is_none());
}

#[test]
fn library_removes_missing_and_tracks_folders() {
    let dir = tempfile::tempdir().expect("tempdir");
    let present = dir.path().join("present.mp4");
    fs::write(&present, b"x").expect("write file");
    let mut lib = Library::open_in_memory().expect("library opens");

    for (path, title) in [
        (present.clone(), "Present"),
        (dir.path().join("gone.mp4"), "Gone"),
    ] {
        let mut e = sample_entry(&path, title);
        lib.upsert(&mut e).expect("insert works");
    }
    assert_eq!(lib.remove_missing().expect("remove_missing works"), 1);
    let left = lib.all().expect("all works");
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].title, "Present");

    // Folders are idempotent and returned in registration order.
    lib.add_folder(Path::new("C:/Media/Films")).expect("add folder");
    lib.add_folder(Path::new("C:/Media/Films")).expect("add again");
    lib.add_folder(Path::new("C:/Media/Music")).expect("add folder");
    let folders = lib.folders().expect("folders works");
    assert_eq!(
        folders,
        vec![PathBuf::from("C:/Media/Films"), PathBuf::from("C:/Media/Music")]
    );
}

#[test]
fn scan_merges_nfo_and_tags_and_is_incremental() {
    let bin = resolve().expect("ffmpeg resolves");
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();

    // Kodi-style layout: one film in its own folder with an NFO sidecar.
    let film_dir = root.join("Sample Film (2024)");
    fs::create_dir_all(&film_dir).expect("mkdir film");
    let film = film_dir.join("sample.mp4");
    fs::copy(fixture("sample.mp4"), &film).expect("copy sample clip");
    fs::write(film_dir.join("sample.nfo"), MOVIE_NFO).expect("write nfo");

    // A tagged audio file with no NFO (metadata from embedded tags).
    let music_dir = root.join("Music");
    fs::create_dir_all(&music_dir).expect("mkdir music");
    let tune = music_dir.join("tune.flac");
    fs::copy(fixture("tune.flac"), &tune).expect("copy tune");

    // Unrelated file must be ignored.
    fs::write(root.join("notes.txt"), b"not media").expect("write notes");

    let mut lib = Library::open_in_memory().expect("library opens");
    let report = scan_into(&mut lib, root, &bin);
    assert!(report.errors.is_empty(), "scan errors: {:?}", report.errors);
    assert_eq!(report.found, 2);
    assert_eq!(report.added, 2);
    assert_eq!(report.updated, 0);
    assert_eq!(report.skipped, 0);

    let entries = lib.all().expect("all works");
    assert_eq!(entries.len(), 2);

    // Film: NFO metadata merged with probed file facts.
    let film_entry = entries
        .iter()
        .find(|e| e.path == film)
        .expect("film entry present");
    assert_eq!(film_entry.kind, MediaKind::Movie);
    assert_eq!(film_entry.title, "Sample Film (Oxide Test)");
    assert_eq!(film_entry.year, Some(2024));
    assert_eq!(film_entry.genres, vec!["Animation", "Short", "Demo"]);
    assert_eq!(film_entry.rating, Some(7.5));
    assert_eq!(film_entry.runtime_secs, Some(300));
    assert!(film_entry.plot.is_some());
    assert!(film_entry.has_video && film_entry.has_audio);
    assert_eq!((film_entry.width, film_entry.height), (640, 360));
    let dur = film_entry.duration_secs.expect("duration probed");
    assert!(dur > 4.5 && dur < 5.5, "film duration ~5s, got {dur}");
    assert_eq!(film_entry.size_bytes, fs::metadata(&film).expect("meta").len());

    // Audio: embedded tags, audio-only facts.
    let tune_entry = entries
        .iter()
        .find(|e| e.path == tune)
        .expect("tune entry present");
    assert_eq!(tune_entry.kind, MediaKind::Audio);
    assert_eq!(tune_entry.title, "Oxide Test Tone");
    assert_eq!(tune_entry.year, Some(2024));
    assert_eq!(tune_entry.genres, vec!["Electronic", "Test"]);
    assert!(!tune_entry.has_video && tune_entry.has_audio);
    assert_eq!((tune_entry.width, tune_entry.height), (0, 0));
    let dur = tune_entry.duration_secs.expect("duration probed");
    assert!(dur > 4.5 && dur < 5.5, "tune duration ~5s, got {dur}");

    // Unchanged rescan skips everything without re-probing.
    let report = scan_into(&mut lib, root, &bin);
    assert!(report.errors.is_empty(), "rescan errors: {:?}", report.errors);
    assert_eq!(report.found, 2);
    assert_eq!(report.skipped, 2);
    assert_eq!((report.added, report.updated), (0, 0));

    // Change the film (bump mtime + edit its NFO): only that file is re-probed.
    let nfo_path = film_dir.join("sample.nfo");
    fs::write(
        &nfo_path,
        MOVIE_NFO.replace("Sample Film (Oxide Test)", "Sample Film Renamed"),
    )
    .expect("rewrite nfo");
    let handle = fs::OpenOptions::new()
        .write(true)
        .open(&film)
        .expect("open film for timestamp bump");
    handle
        .set_modified(SystemTime::now() + Duration::from_secs(10))
        .expect("bump mtime");
    drop(handle);

    let report = scan_into(&mut lib, root, &bin);
    assert!(report.errors.is_empty(), "changed rescan errors: {:?}", report.errors);
    assert_eq!(report.updated, 1);
    assert_eq!(report.skipped, 1);
    let film_entry = lib
        .find_by_path(&film)
        .expect("lookup works")
        .expect("film entry present");
    assert_eq!(film_entry.title, "Sample Film Renamed");

    // Deleting the audio file: a full rescan removes its entry.
    fs::remove_file(&tune).expect("remove tune");
    let report = rescan_all(&mut lib, &[root.to_path_buf()], &bin);
    assert!(report.errors.is_empty(), "full rescan errors: {:?}", report.errors);
    assert_eq!(report.removed, 1);
    let entries = lib.all().expect("all works");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].path, film);
}

#[test]
fn scan_uses_folder_level_movie_nfo_for_episodes() {
    let bin = resolve().expect("ffmpeg resolves");
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();

    // One episode per folder, with a folder-level `movie.nfo`.
    let show_dir = root.join("Show").join("S01E02");
    fs::create_dir_all(&show_dir).expect("mkdir show");
    let episode = show_dir.join("video.mp4");
    fs::copy(fixture("sample.mp4"), &episode).expect("copy episode");
    fs::write(show_dir.join("movie.nfo"), EPISODE_NFO).expect("write movie.nfo");

    let mut lib = Library::open_in_memory().expect("library opens");
    let report = scan_into(&mut lib, root, &bin);
    assert!(report.errors.is_empty(), "scan errors: {:?}", report.errors);
    let entries = lib.all().expect("all works");
    assert_eq!(entries.len(), 1);
    let e = &entries[0];
    assert_eq!(e.kind, MediaKind::Episode);
    assert_eq!(e.title, "The Pilot");
    assert_eq!(e.year, Some(2023));
    assert_eq!(e.genres, Vec::<String>::new());
}

#[test]
fn poster_lookup_prefers_exact_stem_then_folder_then_generic() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let touch = |rel: &str| {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        fs::write(&p, b"x").expect("write");
        p
    };

    // Exact `<stem>-poster.jpg` (the user's Kodi/TMM layout) wins — even over a
    // generic `poster.jpg` in the same folder.
    let film = root.join("Action").join("Aliens (1986)").join("Aliens.mp4");
    touch("Action/Aliens (1986)/Aliens.mp4");
    let exact = touch("Action/Aliens (1986)/Aliens-poster.jpg");
    touch("Action/Aliens (1986)/poster.jpg");
    touch("Action/Aliens (1986)/Aliens-fanart.jpg");
    assert_eq!(find_poster(&film), Some(exact));

    // Stem mismatch (quality suffix only in the video name): any `*-poster`
    // in the folder is used.
    let film2 = root
        .join("Action")
        .join("300 (2007)")
        .join("300 (2007) 1080p AAC.mp4");
    touch("Action/300 (2007)/300 (2007) 1080p AAC.mp4");
    let folder_poster = touch("Action/300 (2007)/300 (2007)-poster.jpg");
    assert_eq!(find_poster(&film2), Some(folder_poster));

    // Generic `poster.jpg` when there is no `*-poster` file.
    let film3 = root.join("Comedy").join("Some Film").join("Some Film.mkv");
    touch("Comedy/Some Film/Some Film.mkv");
    let generic = touch("Comedy/Some Film/poster.png");
    assert_eq!(find_poster(&film3), Some(generic));

    // Same-stem image as last resort.
    let film4 = root.join("Drama").join("Quiet").join("Quiet.mp4");
    touch("Drama/Quiet/Quiet.mp4");
    let same_stem = touch("Drama/Quiet/Quiet.jpg");
    assert_eq!(find_poster(&film4), Some(same_stem));

    // No artwork at all → None (UI keeps the initials placeholder).
    let film5 = root.join("Horror").join("Bare").join("Bare.mp4");
    touch("Horror/Bare/Bare.mp4");
    touch("Horror/Bare/Bare-fanart.jpg"); // fanart does not count as poster
    assert_eq!(find_poster(&film5), None);
}

#[test]
fn library_supports_multiple_folders_and_removal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root_a = dir.path().join("drive1");
    let root_b = dir.path().join("drive2");
    fs::create_dir_all(&root_a).expect("mkdir a");
    fs::create_dir_all(&root_b).expect("mkdir b");

    let mut lib = Library::open_in_memory().expect("library opens");
    // Two locations registered (e.g. G:\movies and E:\movies 2).
    lib.add_folder(&root_a).expect("add folder a");
    lib.add_folder(&root_b).expect("add folder b");
    assert_eq!(lib.folders().expect("folders"), vec![root_a.clone(), root_b.clone()]);

    for (path, title) in [
        (root_a.join("film-a.mp4"), "Film A"),
        (root_b.join("film-b.mp4"), "Film B"),
        (root_b.join("sub").join("film-c.mp4"), "Film C"),
    ] {
        let mut e = sample_entry(&path, title);
        lib.upsert(&mut e).expect("insert works");
    }
    assert_eq!(lib.count().expect("count"), 3);

    // Removing one folder drops only its entries (including nested ones).
    let removed = lib.remove_folder(&root_b).expect("remove folder b");
    assert_eq!(removed, 2);
    assert_eq!(lib.folders().expect("folders"), vec![root_a.clone()]);
    let left = lib.all().expect("all");
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].title, "Film A");

    // Removing an unregistered folder is a no-op.
    assert_eq!(lib.remove_folder(&root_b).expect("remove again"), 0);
}

#[test]
fn cancelled_scan_reports_cancelled_and_cancelled_rescan_never_prunes() {
    use std::sync::atomic::AtomicBool;

    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    fs::copy(fixture("sample.mp4"), root.join("sample.mp4")).expect("copy clip fixture");
    let bin = resolve().expect("ffmpeg resolves");
    let mut lib = Library::open_in_memory().expect("library opens");

    // Cancellation already requested: nothing is probed or stored.
    let cancel = AtomicBool::new(true);
    let report = scan_into_with_progress(&mut lib, root, &bin, &mut |_| {}, &cancel);
    assert!(report.cancelled);
    assert_eq!(report.found, 0);
    assert_eq!(lib.count().expect("count"), 0);

    // A real scan adds the entry, and a cancelled rescan must not prune it
    // (pruning unvisited-but-present files is how a Stop button would
    // otherwise empty a library).
    let report = scan_into(&mut lib, root, &bin);
    assert!(!report.cancelled);
    assert_eq!(lib.count().expect("count"), 1);
    let folders = vec![root.to_path_buf()];
    let report = rescan_all_with_progress(&mut lib, &folders, &bin, &mut |_| {}, &cancel);
    assert!(report.cancelled);
    assert_eq!(report.removed, 0);
    assert_eq!(lib.count().expect("count"), 1);

    // An uncancelled rescan still prunes genuinely missing files.
    fs::remove_file(root.join("sample.mp4")).expect("delete clip");
    let report = rescan_all(&mut lib, &folders, &bin);
    assert_eq!(report.removed, 1);
    assert_eq!(lib.count().expect("count"), 0);
}

#[test]
fn watched_and_last_played_roundtrip_through_entries() {
    let mut lib = Library::open_in_memory().expect("library opens");
    let film = Path::new("C:/Films/Watched Film.mkv");
    let mut entry = sample_entry(film, "Watched Film");
    lib.upsert(&mut entry).expect("seed entry");
    assert!(!entry.watched && entry.progress_secs.is_none() && entry.last_played_at == 0);

    lib.set_watched(film, true).expect("mark watched");
    lib.set_last_played(film, 1_700_000_000).expect("stamp last played");
    lib.set_progress(film, 321.0).expect("save progress");

    let loaded = lib.find_by_path(film).expect("lookup").expect("present");
    assert!(loaded.watched, "watched survives a reload");
    assert_eq!(loaded.progress_secs, Some(321.0));
    assert_eq!(loaded.last_played_at, 1_700_000_000);
    assert!(lib.is_watched(film).expect("is_watched"));

    // all() bulk-loads the same state.
    let all = lib.all().expect("all");
    assert_eq!(all.len(), 1);
    assert!(all[0].watched);
    assert_eq!(all[0].progress_secs, Some(321.0));
    assert_eq!(all[0].last_played_at, 1_700_000_000);

    // A rescan-style upsert (fresh entry, no playback fields) preserves
    // the stored watched/progress markers on read-back.
    let mut rescanned = sample_entry(film, "Watched Film");
    lib.upsert(&mut rescanned).expect("rescan upsert");
    assert!(rescanned.watched, "rescan keeps watched");
    assert_eq!(rescanned.progress_secs, Some(321.0));

    // Clearing works, and removal clears everything.
    lib.set_watched(film, false).expect("unwatch");
    assert!(!lib.is_watched(film).expect("is_watched"));
    lib.set_watched(film, true).expect("rewatch");
    assert!(lib.remove(film).expect("remove"));
    assert!(!lib.is_watched(film).expect("watched cleared"));
    assert_eq!(lib.progress(film).expect("progress cleared"), None);
}

#[test]
fn two_connections_to_one_library_file_see_each_other() {
    // Background scans open a second connection to the same file: writes
    // through one handle must become visible (and not lock-error) on the other.
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("library.db");
    let mut a = Library::open(&db_path).expect("first connection");
    let b = Library::open(&db_path).expect("second connection");
    let mut e = sample_entry(&dir.path().join("x.mp4"), "Cross Connection");
    a.upsert(&mut e).expect("upsert via a");
    let seen = b
        .find_by_path(&dir.path().join("x.mp4"))
        .expect("lookup via b")
        .expect("row visible via b");
    assert_eq!(seen.title, "Cross Connection");
}

#[test]
fn rescan_picks_up_nfo_only_edits_and_new_extensions_are_recognised() {
    use oxide_core::library::scan::{AUDIO_EXTS, VIDEO_EXTS, is_audio_ext, is_video_ext};
    assert!(VIDEO_EXTS.contains(&"m2ts") && VIDEO_EXTS.contains(&"mts"));
    assert!(AUDIO_EXTS.contains(&"aif") && AUDIO_EXTS.contains(&"ape"));
    assert!(is_video_ext("f4v") && is_audio_ext("wv"));
    assert!(!is_video_ext("mp4 ") && !is_audio_ext("txt"));

    let bin = resolve().expect("ffmpeg resolves");
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let film_dir = root.join("Film (2024)");
    fs::create_dir_all(&film_dir).expect("mkdir film");
    let film = film_dir.join("sample.mp4");
    fs::copy(fixture("sample.mp4"), &film).expect("copy sample clip");
    let nfo_path = film_dir.join("sample.nfo");
    fs::write(&nfo_path, MOVIE_NFO).expect("write nfo");

    let mut lib = Library::open_in_memory().expect("library opens");
    let report = scan_into(&mut lib, root, &bin);
    assert_eq!(report.added, 1, "errors: {:?}", report.errors);

    // Edit ONLY the NFO (same length, no media touch): the incremental
    // skip must still notice via the sidecar fingerprint and re-probe.
    let edited = MOVIE_NFO.replace("Sample Film (Oxide Test)", "Sample Film (Oxide Tesu)");
    assert_eq!(edited.len(), MOVIE_NFO.len(), "same-length edit on purpose");
    fs::write(&nfo_path, edited).expect("rewrite nfo");

    let report = scan_into(&mut lib, root, &bin);
    assert_eq!(report.updated, 1, "nfo-only edit not rescanned: {report:?}");
    assert_eq!(report.skipped, 0);
    let entry = lib.find_by_path(&film).expect("lookup").expect("present");
    assert_eq!(entry.title, "Sample Film (Oxide Tesu)");

    // Deleting the NFO likewise refreshes the entry (title falls back to
    // the filename stem now that no sidecar/tags provide one).
    fs::remove_file(&nfo_path).expect("remove nfo");
    let report = scan_into(&mut lib, root, &bin);
    assert_eq!(report.updated, 1, "nfo deletion not rescanned: {report:?}");
    let entry = lib.find_by_path(&film).expect("lookup").expect("present");
    assert_eq!(entry.title, "sample");
}

#[test]
fn scan_follows_symlinked_media() {
    let bin = resolve().expect("ffmpeg resolves");
    let dir = tempfile::tempdir().expect("tempdir");
    let elsewhere = dir.path().join("elsewhere");
    let library_root = dir.path().join("library");
    fs::create_dir_all(&elsewhere).expect("mkdir elsewhere");
    fs::create_dir_all(&library_root).expect("mkdir library root");
    let real = elsewhere.join("real.mp4");
    fs::copy(fixture("sample.mp4"), &real).expect("copy clip");
    let link = library_root.join("linked.mp4");
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_file(&real, &link);
    #[cfg(not(windows))]
    let linked = std::os::unix::fs::symlink(&real, &link);
    if linked.is_err() {
        // Symlink creation can require privileges on Windows; nothing to
        // assert about scanning in that environment.
        return;
    }

    let mut lib = Library::open_in_memory().expect("library opens");
    let report = scan_into(&mut lib, &library_root, &bin);
    assert_eq!(report.added, 1, "symlinked file scanned: {report:?}");
    assert!(lib.find_by_path(&link).expect("lookup").is_some());
}

#[test]
fn library_remembers_and_clears_playback_progress() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut lib = Library::open(&dir.path().join("library.db")).expect("library opens");
    let film = dir.path().join("Film.mkv");
    let other = dir.path().join("Other.mkv");
    assert_eq!(lib.progress(&film).expect("progress"), None);
    lib.set_progress(&film, 123.456).expect("save progress");
    let saved = lib.progress(&film).expect("progress").expect("saved");
    assert!((saved - 123.456).abs() < 0.01, "saved position: {saved}");
    assert_eq!(
        lib.progress(&other).expect("progress"),
        None,
        "positions are per file"
    );

    // Reopening the database keeps the saved position.
    drop(lib);
    let mut lib = Library::open(&dir.path().join("library.db")).expect("reopen");
    assert!(lib.progress(&film).expect("progress").is_some());

    // Zero / invalid values clear it.
    lib.set_progress(&film, 0.0).expect("clear progress");
    assert_eq!(lib.progress(&film).expect("progress"), None);
    lib.set_progress(&film, f64::NAN).expect("ignore NaN");
    assert_eq!(lib.progress(&film).expect("progress"), None);
    lib.set_progress(&film, -3.0).expect("ignore negative");
    assert_eq!(lib.progress(&film).expect("progress"), None);

    // Removing an entry also drops its resume position.
    lib.set_progress(&film, 42.0).expect("save progress");
    // No media row exists in this test (progress only): removal reports
    // `false` for the row but must still clear the resume position.
    assert!(!lib.remove(&film).expect("remove"));
    assert_eq!(
        lib.progress(&film).expect("progress"),
        None,
        "resume point cleared on removal"
    );
}
