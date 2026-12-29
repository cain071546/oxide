//! Rich metadata probing via `ffprobe`.
//!
//! `ffprobe -of json` gives us a stable, structured description of a media
//! file: container duration, per-stream codec details, resolution, frame rate
//! and audio layout. We lean on that instead of hand-rolling a demuxer.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::ffmpeg::FFmpegBin;

/// How long a single `ffprobe` run may take before it is killed. Probing a
/// local file is normally milliseconds; without a bound, one corrupt file,
/// a hung network share or a wedged sidecar would stall a whole library
/// scan forever on that file.
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// Common embedded tags read from the container's format metadata
/// (`ffprobe … -show_entries format_tags`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaTags {
    /// Track / movie title.
    pub title: Option<String>,
    /// Artist (audio) or main performer.
    pub artist: Option<String>,
    /// Album the track belongs to.
    pub album: Option<String>,
    /// Album artist (may differ from `artist` on compilations).
    pub album_artist: Option<String>,
    /// Genre string as stored in the file (may list several).
    pub genre: Option<String>,
    /// Release / recording date string as stored in the file.
    pub date: Option<String>,
    /// Track number string as stored in the file.
    pub track: Option<String>,
    /// Free-form comment.
    pub comment: Option<String>,
}

/// One audio stream in a media file (for track selection).
#[derive(Debug, Clone, PartialEq)]
pub struct AudioTrackInfo {
    /// Absolute stream index in the container (for `ffmpeg -map 0:<index>`).
    pub index: usize,
    /// Codec name, e.g. `aac`, `ac3`, `eac3`, `truehd`, `flac`.
    pub codec: String,
    /// Stream title tag, if the file carries one.
    pub title: Option<String>,
    /// Stream language tag (ISO 639), if present.
    pub language: Option<String>,
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Channel count.
    pub channels: u16,
}

impl AudioTrackInfo {
    /// Display name of the track: its title tag, else language, else ordinal.
    /// `und` ("undefined") language tags count as unnamed.
    fn name(&self, ordinal: usize) -> String {
        let usable = |s: &String| !s.trim().is_empty() && !s.eq_ignore_ascii_case("und");
        self.title
            .as_ref()
            .filter(|s| usable(s))
            .cloned()
            .or_else(|| self.language.as_ref().filter(|s| usable(s)).cloned())
            .unwrap_or_else(|| format!("Track {}", ordinal + 1))
    }

    /// Compact label for the closed track picker, e.g. `English 5.1 · ac3`.
    pub fn short_label(&self, ordinal: usize) -> String {
        format!("{} · {}", self.name(ordinal), self.codec)
    }

    /// Human label for track pickers, e.g. `English 5.1 (ac3 · 6 ch · 48 kHz)`.
    pub fn label(&self, ordinal: usize) -> String {
        let name = self.name(ordinal);
        let mut parts = vec![format!("{name} ({})", self.codec)];
        if self.channels > 0 {
            parts.push(format!("{} ch", self.channels));
        }
        if self.sample_rate > 0 {
            parts.push(format!("{} kHz", self.sample_rate / 1000));
        }
        parts.join(" · ")
    }
}

/// One subtitle stream in a media file (for the embedded-track picker).
#[derive(Debug, Clone, PartialEq)]
pub struct SubtitleTrackInfo {
    /// Absolute stream index in the container (for `ffmpeg -map 0:<index>`).
    pub index: usize,
    /// Codec name, e.g. `subrip`, `ass`, `mov_text`, `hdmv_pgs_subtitle`.
    pub codec: String,
    /// Stream title tag, if the file carries one.
    pub title: Option<String>,
    /// Stream language tag (ISO 639), if present.
    pub language: Option<String>,
    /// `disposition.default` — the muxer's preferred subtitle track.
    pub is_default: bool,
    /// `disposition.forced` — shown only for foreign-language dialogue.
    pub is_forced: bool,
}

impl SubtitleTrackInfo {
    fn name(&self, ordinal: usize) -> String {
        let usable = |s: &String| !s.trim().is_empty() && !s.eq_ignore_ascii_case("und");
        self.title
            .as_ref()
            .filter(|s| usable(s))
            .cloned()
            .or_else(|| self.language.as_ref().filter(|s| usable(s)).cloned())
            .unwrap_or_else(|| format!("Track {}", ordinal + 1))
    }

    /// Human label for track pickers, e.g. `English · subrip` or
    /// `Commentary (forced) · ass`. Forced tracks get an explicit marker
    /// because they behave differently (sparse, dialogue-only cues).
    pub fn label(&self, ordinal: usize) -> String {
        let name = self.name(ordinal);
        let name = if self.is_forced {
            format!("{name} (forced)")
        } else {
            name
        };
        if self.codec.is_empty() {
            name
        } else {
            format!("{name} · {}", self.codec)
        }
    }
}

/// Everything Oxide wants to know about a media file before playing it.
#[derive(Debug, Clone)]
pub struct MediaInfo {
    /// Absolute path to the file.
    pub path: std::path::PathBuf,
    /// File size in bytes.
    pub size_bytes: u64,
    /// Extension (lowercase, no dot), e.g. `mp4`.
    pub ext: String,
    /// Total duration of the file (best effort).
    pub duration: Option<Duration>,
    /// Video resolution width in pixels (0 if no video stream).
    pub width: u32,
    /// Video resolution height in pixels (0 if no video stream).
    pub height: u32,
    /// Nominal frame rate (e.g. 30.0 or 29.97).
    pub fps: f64,
    /// Whether a video stream is present.
    pub has_video: bool,
    /// Whether an audio stream is present.
    pub has_audio: bool,
    /// Audio sample rate in Hz (0 if no audio).
    pub audio_sample_rate: u32,
    /// Audio channel count (0 if no audio).
    pub audio_channels: u16,
    /// All audio streams in the file (empty if none), in container order.
    pub audio_tracks: Vec<AudioTrackInfo>,
    /// All embedded subtitle streams (empty if none), in container order.
    /// Attached-pic video streams are not subtitles and never appear here.
    pub subtitle_tracks: Vec<SubtitleTrackInfo>,
    /// Embedded container tags (title / artist / album / genre / date / …).
    pub tags: MediaTags,
}

impl MediaInfo {
    /// A zero-value info for a path that could not be probed.
    pub fn empty(path: impl Into<std::path::PathBuf>) -> Self {
        Self {
            path: path.into(),
            size_bytes: 0,
            ext: String::new(),
            duration: None,
            width: 0,
            height: 0,
            fps: 0.0,
            has_video: false,
            has_audio: false,
            audio_sample_rate: 0,
            audio_channels: 0,
            audio_tracks: Vec::new(),
            subtitle_tracks: Vec::new(),
            tags: MediaTags::default(),
        }
    }

    /// Duration of a single video frame at this info's frame rate.
    pub fn frame_duration(&self) -> Duration {
        if self.fps > 0.0 {
            Duration::from_secs_f64(1.0 / self.fps)
        } else {
            Duration::from_secs_f64(1.0 / 30.0)
        }
    }
}

/// Probe `path` using the given FFmpeg binaries.
///
/// Falls back to a lightweight [`MediaInfo::empty`] if `ffprobe` is missing or
/// fails, so callers always get *something* usable.
pub fn probe(path: &Path, bin: &FFmpegBin) -> MediaInfo {
    let size_bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
 .unwrap_or_default();

    let Some(probe_path) = &bin.ffprobe else {
        // No ffprobe: best-effort via ffmpeg stderr is overkill for now.
        return MediaInfo {
            path: path.to_path_buf(),
            size_bytes,
            ext,
            ..MediaInfo::empty(path)
        };
    };

    let mut cmd = super::sidecar_command(probe_path);
    cmd.arg("-v").arg("error")
        .arg("-show_entries").arg("stream=index,codec_type,codec_name,width,height,avg_frame_rate,r_frame_rate,sample_rate,channels,duration")
        .arg("-show_entries").arg("stream_tags=title,language")
        .arg("-show_entries").arg("stream_disposition")
        .arg("-show_entries").arg("format=duration")
        .arg("-show_entries").arg("format_tags")
        .arg("-of").arg("json")
        .arg(path)
        .stdout(Stdio::piped())
        // ffprobe's diagnostics are not used (a failed probe already reads
        // as "no streams" from the empty JSON); null keeps the child from
        // ever blocking on a full stderr pipe while we poll try_wait.
        .stderr(Stdio::null())
        .stdin(Stdio::null());
    // Probe JSON is small; cap it so a file with megabytes of bogus tag
    // metadata cannot exhaust memory while being drained.
    let output = run_with_timeout(&mut cmd, PROBE_TIMEOUT, 16 * 1024 * 1024);

    let Some(stdout) = output else {
        return MediaInfo {
            path: path.to_path_buf(),
            size_bytes,
            ext,
            ..MediaInfo::empty(path)
        };
    };

    let text = String::from_utf8_lossy(&stdout);
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return MediaInfo {
            path: path.to_path_buf(),
            size_bytes,
            ext,
            ..MediaInfo::empty(path)
        };
    };

    let mut info = MediaInfo {
        path: path.to_path_buf(),
        size_bytes,
        ext,
        ..MediaInfo::empty(path)
    };

    // Container duration (authoritative for total length).
    if let Some(dur) = value
        .pointer("/format/duration")
        .and_then(|v| v.as_str())
        .and_then(parse_seconds)
    {
        info.duration = Some(dur);
    }

    // Walk streams. Headline video facts come from the first *real* video
    // stream: attached-pic cover art (and any later video streams) must not
    // overwrite them — a FLAC/MP3 with embedded art is an audio file, not a
    // 1-frame "video".
    let mut have_video = false;
    if let Some(streams) = value.pointer("/streams").and_then(|v| v.as_array()) {
        for (position, stream) in streams.iter().enumerate() {
            let codec = stream.pointer("/codec_type").and_then(|v| v.as_str());
            match codec {
                Some("video") => {
                    if have_video || is_attached_pic(stream) {
                        continue;
                    }
                    have_video = true;
                    info.has_video = true;
                    info.width = stream
                        .pointer("/width")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u32;
                    info.height = stream
                        .pointer("/height")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u32;
                    // Prefer the average rate: `r_frame_rate` is the peak rate
                    // (e.g. 120 for a 24 fps VFR encode), which would wreck
                    // frame pacing. Fall back to it only when avg is unusable.
                    let avg = stream
                        .pointer("/avg_frame_rate")
                        .and_then(|v| v.as_str())
                        .map(parse_rational)
                        .filter(|fps| *fps > 0.0);
                    info.fps = avg
                        .or_else(|| {
                            stream
                                .pointer("/r_frame_rate")
                                .and_then(|v| v.as_str())
                                .map(parse_rational)
                                .filter(|fps| *fps > 0.0)
                        })
                        .unwrap_or(30.0);
                    if info.duration.is_none() {
                        if let Some(d) = stream
                            .pointer("/duration")
                            .and_then(|v| v.as_str())
                            .and_then(parse_seconds)
                        {
                            info.duration = Some(d);
                        }
                    }
                }
                Some("audio") => {
                    let sample_rate = stream
                        .pointer("/sample_rate")
                        .and_then(|v| v.as_str())
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    let channels = stream
                        .pointer("/channels")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u16;
                    if !info.has_audio {
                        // Headline facts describe the default (first) track.
                        info.audio_sample_rate = sample_rate;
                        info.audio_channels = channels;
                    }
                    info.has_audio = true;
                    let tag = |key: &str| {
                        stream
                            .pointer(&format!("/tags/{key}"))
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    };
                    info.audio_tracks.push(AudioTrackInfo {
                        index: stream
                            .pointer("/index")
                            .and_then(|v| v.as_u64())
                            .map(|i| i as usize)
                            .unwrap_or(position),
                        codec: stream
                            .pointer("/codec_name")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        title: tag("title"),
                        language: tag("language"),
                        sample_rate,
                        channels,
                    });
                }
                Some("subtitle") => {
                    let tag = |key: &str| {
                        stream
                            .pointer(&format!("/tags/{key}"))
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    };
                    info.subtitle_tracks.push(SubtitleTrackInfo {
                        index: stream
                            .pointer("/index")
                            .and_then(|v| v.as_u64())
                            .map(|i| i as usize)
                            .unwrap_or(position),
                        codec: stream
                            .pointer("/codec_name")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        title: tag("title"),
                        language: tag("language"),
                        is_default: disposition_flag(stream, "default"),
                        is_forced: disposition_flag(stream, "forced"),
                    });
                }
                _ => {}
            }
        }
    }

    // Embedded format tags (title / artist / album / genre / …). Keys vary in
    // case between muxers, so match them case-insensitively.
    if let Some(tags) = value.pointer("/format/tags").and_then(|v| v.as_object()) {
        let find = |key: &str| -> Option<String> {
            tags.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(key))
                .and_then(|(_, v)| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        info.tags = MediaTags {
            title: find("title"),
            artist: find("artist"),
            album: find("album"),
            album_artist: find("album_artist"),
            genre: find("genre"),
            date: find("date"),
            track: find("track"),
            comment: find("comment"),
        };
    }

    info
}

/// Run `cmd` (already configured with piped stdout) and return its stdout,
/// killing it if it does not finish within `timeout`. Stdout is drained on
/// a helper thread (capped at `max_bytes`) so a chatty child cannot
/// deadlock on a full pipe while we poll `try_wait`, and cannot exhaust
/// memory with an unbounded body. `None` on spawn failure, timeout,
/// oversized output or read error.
pub(crate) fn run_with_timeout(
    cmd: &mut Command,
    timeout: Duration,
    max_bytes: u64,
) -> Option<Vec<u8>> {
    let mut child = cmd.spawn().ok()?;
    let stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.take(max_bytes + 1).read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + timeout;
    let exited = loop {
        match child.try_wait() {
            Ok(Some(_)) => break true,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => break false,
        }
    };
    if !exited {
        let _ = child.kill();
        let _ = child.wait();
        // Closing/killing the child ends its stdout, so the reader finishes.
        let _ = reader.join();
        return None;
    }
    match reader.join() {
        Ok(buf) if (buf.len() as u64) <= max_bytes => Some(buf),
        _ => None,
    }
}

/// Parse a decimal seconds string (`"5.000000"`) into a [`Duration`].
fn parse_seconds(s: &str) -> Option<Duration> {
    let secs: f64 = s.parse().ok()?;
    if secs.is_finite() && secs >= 0.0 {
        Some(Duration::from_secs_f64(secs))
    } else {
        None
    }
}

/// Whether an ffprobe stream object's `disposition.<key>` flag is set
/// (ffprobe reports 0/1 integers; tolerate booleans too).
fn disposition_flag(stream: &serde_json::Value, key: &str) -> bool {
    match stream.pointer(&format!("/disposition/{key}")) {
        Some(v) => v.as_i64().map(|n| n != 0).unwrap_or(false) || v.as_bool() == Some(true),
        None => false,
    }
}

/// Whether an ffprobe stream object is attached-pic cover art
/// (`disposition.attached_pic`), which is a still image, not video.
fn is_attached_pic(stream: &serde_json::Value) -> bool {
    disposition_flag(stream, "attached_pic")
}

/// Parse an FFmpeg rational frame rate (`"30/1"`, `"30000/1001"`).
///
/// Unusable values (`"0/0"`, garbage) yield `0.0` so callers can fall back to
/// the next rate source instead of mistaking them for a real 30 fps stream.
fn parse_rational(s: &str) -> f64 {
    let mut parts = s.split('/');
    match (parts.next(), parts.next()) {
        (Some(num), Some(den)) => {
            let num: f64 = num.parse().unwrap_or(0.0);
            let den: f64 = den.parse().unwrap_or(1.0);
            if den != 0.0 {
                num / den
            } else {
                0.0
            }
        }
        _ => s.parse().unwrap_or(0.0),
    }
}

#[cfg(test)]
mod tests {
    use super::{is_attached_pic, parse_rational};

    #[test]
    fn attached_pic_disposition_is_detected() {
        let pic = serde_json::json!({
            "codec_type": "video",
            "disposition": {"attached_pic": 1}
        });
        assert!(is_attached_pic(&pic));
        let real = serde_json::json!({
            "codec_type": "video",
            "disposition": {"attached_pic": 0, "default": 1}
        });
        assert!(!is_attached_pic(&real));
        let no_disposition = serde_json::json!({"codec_type": "video"});
        assert!(!is_attached_pic(&no_disposition), "older ffprobe without the field");
    }

    #[test]
    fn rational_rates_parse_and_zero_means_unusable() {
        assert!((parse_rational("30000/1001") - 29.97).abs() < 0.01);
        assert_eq!(parse_rational("30/1"), 30.0);
        assert_eq!(parse_rational("0/0"), 0.0);
        assert_eq!(parse_rational("garbage"), 0.0);
    }
}