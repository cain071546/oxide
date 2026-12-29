//! External subtitle discovery + cue parsing (SRT / WebVTT).
//!
//! Subtitles live next to the media as sidecar files. Discovery looks in the
//! media file's own folder and ranks candidates:
//! 1. exact stem match — `<stem>.srt` for `<stem>.mp4`;
//! 2. stem + language suffix — `<stem>.eng.srt`, `<stem>.eng.HI.srt`, …
//!    (English variants first);
//! 3. any other `.srt`/`.vtt` in the folder (e.g. a release-name subtitle
//!    sitting beside a differently-named video).
//!
//! Users can also pick any subtitle file manually; [`load_cues`] parses SRT or
//! WebVTT text into timed cues the UI overlays on the picture.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::DecodeError;

/// One timed subtitle cue.
#[derive(Debug, Clone, PartialEq)]
pub struct Cue {
    /// When the cue appears.
    pub start: Duration,
    /// When the cue disappears.
    pub end: Duration,
    /// Stripped cue text (may contain newlines).
    pub text: String,
}

/// A discovered (or user-picked) subtitle file.
#[derive(Debug, Clone)]
pub struct SubtitleTrack {
    /// Path to the subtitle file.
    pub path: PathBuf,
    /// Display label (the file name).
    pub label: String,
}

/// Subtitle sidecar extensions recognised during discovery (lowercase).
const SUBTITLE_EXTS: [&str; 2] = ["srt", "vtt"];

/// Discover subtitle sidecars for `media` in its folder, best match first.
pub fn find_subtitles(media: &Path) -> Vec<SubtitleTrack> {
    let Some(dir) = media.parent() else {
        return Vec::new();
    };
    let stem = media
        .file_stem()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();

    let mut tracks: Vec<(u8, SubtitleTrack)> = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if !SUBTITLE_EXTS.contains(&ext.as_str()) {
            continue;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let file_stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().to_lowercase())
            .unwrap_or_default();

        // Rank: 0 exact stem, 1 stem+language (English first via sort key
        // below), 2 anything else in the folder.
        let rank = if file_stem == stem {
            0
        } else if file_stem.starts_with(&format!("{stem}.")) {
            1
        } else {
            2
        };
        tracks.push((
            rank,
            SubtitleTrack {
                path,
                label: name,
            },
        ));
    }

    tracks.sort_by(|a, b| {
        a.0.cmp(&b.0).then_with(|| {
            if a.0 == 1 {
                // Prefer English-ish language suffixes among stem variants.
                english_rank(&a.1.label).cmp(&english_rank(&b.1.label))
            } else {
                std::cmp::Ordering::Equal
            }
            .then_with(|| a.1.label.to_lowercase().cmp(&b.1.label.to_lowercase()))
        })
    });
    tracks.into_iter().map(|(_, t)| t).collect()
}

/// Sort key preferring English subtitle variants (`eng`, `english`, `en`).
fn english_rank(label: &str) -> u8 {
    let lower = label.to_lowercase();
    if lower.contains(".eng")
        || lower.contains(".english")
        || lower.contains(".en.")
        || lower.ends_with(".en.srt")
        || lower.ends_with(".en.vtt")
    {
        0
    } else {
        1
    }
}

/// Read and parse a subtitle file (SRT or WebVTT).
///
/// Encoding: UTF-8 by default, but a UTF-16LE/BE byte-order mark is honoured —
/// subtitle files saved on Windows are very commonly UTF-16, which lossy
/// UTF-8 decoding would turn into NUL-interleaved garbage with no parseable
/// timestamps.
pub fn load_cues(path: &Path) -> Result<Vec<Cue>, DecodeError> {
    let bytes = std::fs::read(path)?;
    Ok(parse_subtitles(&decode_text(&bytes)))
}

/// Decode subtitle bytes as UTF-8, or as UTF-16 when a BOM says so.
fn decode_text(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let units: Vec<u16> = rest
            .chunks_exact(2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let units: Vec<u16> = rest
            .chunks_exact(2)
            .map(|b| u16::from_be_bytes([b[0], b[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

/// Parse SRT or WebVTT text into timed cues (auto-detected by the header).
pub fn parse_subtitles(text: &str) -> Vec<Cue> {
    parse_cues(text)
}

/// Shared cue scanner for SRT and WebVTT: finds `start --> end` timing lines
/// anywhere in the text and takes the following lines (until a blank line or
/// the next timing line) as the cue text. Markup tags are stripped.
fn parse_cues(text: &str) -> Vec<Cue> {
    let text = text.trim_start_matches('\u{feff}');
    let lines: Vec<&str> = text.lines().collect();
    let mut cues = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i].trim();
        if let Some((start_s, end_s)) = line.split_once("-->") {
            let start = parse_timestamp(start_s.trim().split_whitespace().next().unwrap_or(""));
            let end = parse_timestamp(end_s.trim().split_whitespace().next().unwrap_or(""));
            let mut body: Vec<&str> = Vec::new();
            i += 1;
            while i < lines.len() {
                let next = lines[i];
                if next.trim().is_empty() || next.contains("-->") {
                    break;
                }
                body.push(next.trim_end());
                i += 1;
            }
            if let (Some(start), Some(end)) = (start, end) {
                let joined = strip_tags(&body.join("\n"));
                let joined = joined.trim().to_string();
                if !joined.is_empty() {
                    cues.push(Cue {
                        start,
                        end,
                        text: joined,
                    });
                }
            }
            continue;
        }
        i += 1;
    }
    cues.sort_by_key(|c| c.start);
    cues
}

/// Parse `hh:mm:ss,mmm` (SRT), `hh:mm:ss.mmm` or `mm:ss.mmm` (WebVTT) into a
/// [`Duration`].
fn parse_timestamp(s: &str) -> Option<Duration> {
    let s = s.replace(',', ".");
    let parts: Vec<&str> = s.split(':').collect();
    let (hours, minutes, sec_str) = match parts.as_slice() {
        [h, m, sec] => (h.parse::<u64>().ok()?, m.parse::<u64>().ok()?, *sec),
        [m, sec] => (0, m.parse::<u64>().ok()?, *sec),
        _ => return None,
    };
    let (secs, millis) = match sec_str.split_once('.') {
        Some((sec, frac)) => {
            // Normalise the fractional part to milliseconds.
            let mut digits = frac.to_string();
            while digits.len() < 3 {
                digits.push('0');
            }
            digits.truncate(3);
            (sec.parse::<u64>().ok()?, digits.parse::<u64>().ok()?)
        }
        None => (sec_str.parse().ok()?, 0),
    };
    Some(Duration::from_millis(
        ((hours * 60 + minutes) * 60 + secs) * 1000 + millis,
    ))
}

/// Remove `<...>` markup tags (SRT/HTML styling, WebVTT timestamp tags) from
/// cue text. A `<` that does not start a tag — as in `<3` or `a < b` — is kept
/// as literal text instead of swallowing everything up to the next `>`.
fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '<' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            // `<i>`, `</i>`, `<font …>`: a tag. Skip to the closing `>`.
            Some(&n) if n.is_alphabetic() || n == '/' => {
                for t in chars.by_ref() {
                    if t == '>' {
                        break;
                    }
                }
            }
            // `<00:01.500>`: a WebVTT timestamp tag. Only a tag when the
            // token up to `>` looks like a timestamp (contains `:`).
            Some(&n) if n.is_ascii_digit() => {
                let mut token = String::new();
                let mut scan = chars.clone();
                let mut is_tag = false;
                for t in scan.by_ref() {
                    if t == '>' {
                        is_tag = token.contains(':');
                        break;
                    }
                    if !(t.is_ascii_digit() || t == ':' || t == '.') {
                        break;
                    }
                    token.push(t);
                }
                if is_tag {
                    chars = scan; // commit the skip, `>` included
                } else {
                    out.push('<');
                }
            }
            _ => out.push('<'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{
        Cue, find_subtitles, load_cues, parse_subtitles,
    };
    use std::time::Duration;

    #[test]
    fn parses_srt_cues() {
        let text = "\
1
00:00:01,000 --> 00:00:02,500
Hello <i>world</i>.

2
00:00:03,000 --> 00:00:04,000
Second line
wraps here.
";
        let cues = parse_subtitles(text);
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].start, Duration::from_millis(1000));
        assert_eq!(cues[0].end, Duration::from_millis(2500));
        assert_eq!(cues[0].text, "Hello world.");
        assert_eq!(cues[1].text, "Second line\nwraps here.");
    }

    #[test]
    fn parses_vtt_cues() {
        // WebVTT with mm:ss.mmm timestamps and a settings suffix.
        let text = "\
WEBVTT

00:01.000 --> 00:02.000 align:center
VTT cue<00:01.500> text
";
        let cues = parse_subtitles(text);
        assert_eq!(cues.len(), 1);
        assert_eq!(
            cues[0],
            Cue {
                start: Duration::from_millis(1000),
                end: Duration::from_millis(2000),
                text: "VTT cue text".to_string(),
            }
        );
    }

    #[test]
    fn loads_utf16_bom_subtitles() {
        // Windows editors commonly save .srt as UTF-16LE with a BOM.
        let text = "1\r\n00:00:01,000 --> 00:00:02,000\r\nCafé <3\r\n";
        let dir = tempfile::tempdir().expect("tempdir");

        let le_path = dir.path().join("le.srt");
        let mut le: Vec<u8> = vec![0xFF, 0xFE];
        for u in text.encode_utf16() {
            le.extend_from_slice(&u.to_le_bytes());
        }
        std::fs::write(&le_path, le).expect("write utf16le");
        let cues = load_cues(&le_path).expect("load utf16le");
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text, "Café <3");

        let be_path = dir.path().join("be.srt");
        let mut be: Vec<u8> = vec![0xFE, 0xFF];
        for u in text.encode_utf16() {
            be.extend_from_slice(&u.to_be_bytes());
        }
        std::fs::write(&be_path, be).expect("write utf16be");
        let cues = load_cues(&be_path).expect("load utf16be");
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text, "Café <3");
    }

    #[test]
    fn strip_tags_keeps_literal_angle_brackets() {
        let cues = parse_subtitles("00:00:01,000 --> 00:00:02,000\na < b and c <3 d\n");
        assert_eq!(cues[0].text, "a < b and c <3 d");
    }

    #[test]
    fn discovery_ranks_exact_then_language_then_folder() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let media = root.join("Film (2024) 1080p.mp4");
        std::fs::write(&media, b"x").expect("write media");
        for name in [
            "random-release.srt",
            "Film (2024) 1080p.spa.srt",
            "Film (2024) 1080p.eng.HI.srt",
            "Film (2024) 1080p.srt",
            "notes.txt",
        ] {
            std::fs::write(root.join(name), b"x").expect("write file");
        }

        let found = find_subtitles(&media);
        let labels: Vec<&str> = found.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "Film (2024) 1080p.srt",
                "Film (2024) 1080p.eng.HI.srt",
                "Film (2024) 1080p.spa.srt",
                "random-release.srt",
            ]
        );
    }
}
