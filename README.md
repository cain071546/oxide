# Oxide

[![License: MIT](https://img.shields.io/badge/license-MIT-green.svg)](https://opensource.org/license/mit)
[![Release](https://img.shields.io/badge/release-v0.1.0-blue.svg)](https://github.com/cain071546/oxide/releases)
[![Last commit](https://img.shields.io/github/last-commit/cain071546/oxide.svg)](https://github.com/cain071546/oxide/commits/main)
[![Platform](https://img.shields.io/badge/platform-Windows%20x64-blue.svg)](#build)
[![Language](https://img.shields.io/badge/language-Rust-orange.svg)](https://www.rust-lang.org/)
[![Tests](https://img.shields.io/badge/tests-passing-brightgreen.svg)](#tests)

![Oxide library view with poster art loaded](assets/screenshot.webp)

A local-first, Kodi-flavored media player in Rust. FFmpeg for decode, egui for the UI, rodio for audio, SQLite for the library. The only network feature is the opt-in TMDB scraper.

- `oxide-core` — decode pipeline, metadata/NFO, library store, optional TMDB scraper (no UI deps)
- `oxide-ui` — egui/eframe shell, player overlay, library browser

## What works

- **Playback** — open any local video/audio file from the address bar, the file picker, the
  library, or by dropping it onto the window. An `ffmpeg` sidecar decodes video to RGB24 frames
  (uploaded to an egui texture and paced at the native fps) and audio to 48 kHz stereo `f32` PCM
  (rodio sink). Play/pause, stop, seek, volume and mute are available from the transport bar and
  keyboard. Video uses D3D11VA hardware decoding when available and falls back to software
  automatically. Opening a file, seeking and Next/Previous are transactional: the replacement
  sidecars are created before the old session is torn down, so a failed seek or unplayable queue
  item leaves the current playback untouched.
- **Playback queue & resume** — clicking a library card queues every currently visible card in
  the current sorted/filtered order; dropping several files queues them in drop order; opening
  from the address bar or file picker plays that single file. Previous/Next buttons and `P` / `N`
  walk the queue, and playback auto-advances when a file ends, skipping missing/unplayable
  entries. Audio-only tracks hand over **gaplessly**: the next track's audio is queued into the
  same output sink before the current one ends, so album playback has no gap (repeat-one loops
  seamlessly too). Dropping a `.m3u`/`.m3u8` playlist (or picking one in the file dialog, or
  typing its path) queues its local entries in file order. The transport bar's **speed button**
  cycles playback rate (0.5×–2×, pitch-preserved via `atempo`), **shuffle** plays the queue in a
  random order (turning it off restores the original order, keeping the current item), and
  **repeat** cycles off → all → one. Seeking and speed changes keep the paused state when paused.
  Explicit **Stop** ends the playback session
  and clears the queue. Viewed progress is
  saved in `library.db` every 5 seconds and on pause, stop, seek and natural end; reopening a
  long film resumes where you left off (after the first 5 s and outside the last 15 s), and
  finishing clears the resume point.
- **Video display** — the picture fits the window at its native aspect ratio and rescales as the
  window is resized. **Fullscreen** (button, double-click on the picture, or `F11`; `F` also
  toggles it while playing) fills the screen; `Esc` returns to the window. A single click on the
  picture toggles pause. In fullscreen only the transport bar remains, and it fades away after
  2.5 s of pointer inactivity (the hidden bar's space is reserved so the picture does not jump).
- **Subtitles** — each folder is searched for `.srt` / `.vtt` / `.ass` / `.ssa` sidecars when a
  file opens, ranked exact stem (`<stem>.srt`) → `<stem>.<language>.srt` (English variants first)
  → other subtitles in the folder. An exact-stem or same-stem language match is auto-selected;
  unrelated subtitles that merely share the folder stay available in the picker but are never
  picked for you. SRT, WebVTT and ASS/SSA are parsed (UTF-8, or UTF-16 with a byte-order mark;
  ASS override tags are stripped and `\N` becomes a line break). **Embedded** subtitle streams
  (MKV/MP4) also appear in the picker, extracted via ffmpeg; a stream flagged default/forced
  auto-selects when no external match exists, and image-based tracks (PGS/VobSub) report that
  they can't be overlaid as text. The **Subs** picker switches
  tracks or turns them off; **Load subtitle file…** lets you pick any subtitle file yourself, as
  does dropping one onto the playing video. While a track is active, the `−` / `+` buttons (or
  `[` / `]`) shift subtitle timing in 0.1 s steps (±60 s) to fix out-of-sync subtitles. Cues are
  overlaid over the picture, scaled to the picture height.
- **Audio tracks** — for files with more than one audio stream, an **Audio** picker lists every
  track (title/language, codec, channels, sample rate). Switching tracks restarts the audio
  sidecar on the chosen stream at the current position, keeping the play/pause state.
- **Now Playing (audio)** — audio-only playback shows a centred Now Playing card with the cover
  art from the same local poster lookup (fetched on the background worker), title, format/audio
  details, duration, state pill and the full transport/seek bar.
- **Library** — "Scan folder…" walks a folder, probes files with `ffprobe`, merges metadata from
  Kodi-style `.nfo` sidecars and embedded container tags, and stores entries in SQLite
  (`%APPDATA%\Oxide\library.db`). **Rescan** refreshes changed files (including edits to `.nfo`
  sidecars alone) and drops missing ones; symlinked files and folders inside a scanned tree are
  followed.
  Scans and rescans run on a background thread with progress and a Cancel button (the window
  stays responsive), and dropping a folder scans it. The header has search (`/` focuses it), kind
  filter chips (**All**, **Movies**, **Episodes**, **Audio**, **Continue**) and sorting by
  **Title**, **Year (newest)**, **Rating**, **Runtime (longest)** or **Date Added (newest)**.
  Click a card to play; **Stop** returns to the library. Finishing a film marks it **watched** (green check badge;
  in-progress cards show a progress bar instead), and the unfiltered library shows a
  **Continue Watching** shelf — half-watched items, most recently played first, with time
  remaining. Right-clicking a card opens a menu: **Play**, **Play Next** (insert after the
  current queue item), **Add to Queue** (append to the end), **Mark as (not) watched**,
  **Scrape from TMDB…** (movies only),
  **Show in Explorer** (Windows; opens the containing folder elsewhere), **Copy path** and
  **Remove from library…**. Removals ask for confirmation and never delete files on disk.
  **TV episodes** are detected automatically from filename patterns (`S01E02`, `1x02`,
  `Season 1 Episode 2`, …) or from `<episodedetails>` NFO sidecars, and appear under the
  **Episodes** filter with season/episode shown on the card.
- **Cover art** — each card shows the folder's poster art when present, in this lookup order:
  `<stem>-poster.<ext>`, any `*-poster.<ext>`, generic `poster` / `folder` / `cover`, then
  `<stem>.<ext>` as a last resort (`jpg`, `jpeg`, `png`, `webp`, `bmp`). Cards without art get a
  title-derived placeholder with initials (or a music note for audio).
- **Smooth library scrolling** — the grid is virtualized: only visible rows plus one overscan row
  allocate widgets, interact or request art. Card and Now Playing cover art is resolved, decoded,
  downscaled to at most 288×432 thumbnails (small art stays at native size) and JPEG-cached on a
  single background worker thread; image files are never decoded on the UI thread. Thumbnails
  persist in `%LOCALAPPDATA%\Oxide\poster-cache`, keyed by source path, file size, mtime and cache
  version, and written atomically (temp file + rename); corrupt entries are ignored and rebuilt.
  The in-memory texture cache is a bounded LRU (192 textures). Requests for cards that scrolled
  away or belong to an older library generation are skipped without touching the disk, and while
  a video plays library poster work is paused.
- **Multiple folders** — scan as many folders/drives as you like; they are all kept. The
  **Folders** panel lists them and lets you remove one (with confirmation; its entries leave the
  library, the files are untouched).
- **Metadata is local by default** — scanning never touches the network; metadata comes from NFO
  sidecars and embedded tags. The TMDB scraper below only runs when you start it.

## Keyboard shortcuts

While something is loaded (ignored while typing in a text field):

- `K` play/pause
- `J` / `L` or `←` / `→` seek backward/forward 10 s
- `↑` / `↓` volume up/down in 5% steps
- `M` mute / unmute
- `N` / `P` next/previous queue item (`P` restarts the current item after 3 s into it)
- `Home` / `End` seek to the start / end of the current item
- `F` / `F11` fullscreen, `Esc` leaves fullscreen
- `[` / `]` subtitle delay −/+ 0.1 s while a subtitle track is selected
- `{` / `}` (Shift + `[` / `]`) audio delay −/+ 0.1 s (audio/video sync)
- `Ctrl+O` open a media file… (anywhere)
- Single click on the picture: play/pause; double-click: fullscreen

In the library: `/` or `Ctrl+F` focuses the search box.

## TMDB scraper (opt-in)

Open **Scrape…** in the library header and paste a free TMDB API key (v3 API key or v4 Read Access
Token from themoviedb.org → Settings → API); **Save** stores it in `library.db`. With an empty
field the `TMDB_API_KEY` environment variable is used instead. Tick which missing sidecars to
create (**NFO metadata**, **Poster**, **Fanart**).

- Scraping is explicit: choose **All movies** or **Only missing poster/NFO**, then press
  **Scrape N movies**. A run happens on a background thread with progress, **Stop scrape**, and a
  summary (ok / failed plus per-entry notes). The UI stays responsive.
- Right-click a movie card → **Scrape from TMDB…** to scrape just that film.
- Lookup order: TMDB id (from the NFO or an earlier scrape) → IMDb id from the NFO (`<imdbid>`,
  `<uniqueid type="imdb">`, `<id>`) → title/year search. Titles are cleaned from release names
  (`A Bug's Life (1998)` → title `A Bug's Life`, year 1998), and candidates are ranked by title
  similarity and year, so remakes pick the right film and unrelated results are rejected rather
  than forced. When TMDB's strict year filter finds nothing, the search is retried without it.
- Updates the library entry's title, year, plot, genres, rating, runtime and `tmdb_id`, and — when
  enabled and missing — writes a Kodi-style `<stem>.nfo` (including tagline, directors and cast)
  and downloads `<stem>-poster.jpg` and `<stem>-fanart.jpg`. Existing artwork and NFO files are
  never overwritten. The new poster shows up as soon as the run finishes.
- Scraped entries store their `tmdb_id` and `scraped_at`; later rescans keep those markers.
- Only movie entries are scraped (audio tracks and episodes are skipped).
- Images are downloaded at `w780` (poster) and `w1280` (fanart); metadata requests use `en-US`.
  HTTP 429 rate-limit responses are retried once after the server's `Retry-After` delay (clamped
  to 1–10 s; 2 s when the header is absent).
- `OXIDE_TMDB_API_BASE` / `OXIDE_TMDB_IMAGE_BASE` override the API and image roots (used by the
  offline tests, which run the full HTTP flow against a loopback mock server).

## FFmpeg

FFmpeg is an external sidecar, not linked into the Rust binaries. Resolution order (first hit
wins): `OXIDE_FFMPEG_DIR`, then `OXIDE_FFMPEG` (with optional `OXIDE_FFPROBE`), then `PATH`, then
well-known Windows locations — WinGet's Gyan build and a local `tools/ffmpeg` folder.

## Build

Requires a current stable Rust toolchain (2021 edition). FFmpeg is only needed at runtime/tests,
not to compile. Windows is the primary target: hardware decode uses D3D11VA, **Show in Explorer**
uses the Windows shell, and FFmpeg auto-discovery checks WinGet's Gyan build plus the repo's
`tools/ffmpeg` folder.

```
cargo build --release
```

Release builds use `opt-level = 3`, thin LTO, one codegen unit, `panic = "abort"` and stripped
symbols (`[profile.release]` in the workspace `Cargo.toml`) for smaller binaries and tighter
decode/render hot paths.

## Tests

`cargo test --workspace` — sidecar video + audio decode (including transactional seek,
playback-speed and gapless transitions), subtitle parsing/discovery (SRT/WebVTT/ASS) and
embedded-track extraction, playlist parsing, NFO parsing, embedded-tag probing, SQLite store
(watched/progress/last-played state) and scanner tests (including NFO-only edits, symlinks and
cancellation) against fixtures in `tools/testMedia/`, scraper tests (matching, NFO round-trip,
DB migration, atomic sidecar writes, and a full HTTP scrape against a loopback TMDB mock), and
UI-side tests (poster cache/worker, virtualized library rendering, Continue Watching shelf,
Now Playing cover loading, playback queue, shuffle/repeat, transactional Next/auto-advance
failure handling, paused seek/speed changes, dropped subtitles/playlists, gapless queue
handover, resume thresholds and subtitle delay). The optional live smoke
test hits the real TMDB API and is ignored by default:

```
cargo test -p oxide-core --test scraper live_tmdb -- --ignored --nocapture
```

Without `TMDB_API_KEY` it verifies TMDB is reachable and an invalid key is rejected with 401; with
the variable set it resolves Dune (2021) and downloads its poster.
