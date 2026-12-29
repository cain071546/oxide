//! `.m3u` / `.m3u8` playlist parsing.
//!
//! A playlist is a text list of entry paths (comments and metadata lines
//! start with `#`, notably `#EXTINF` display durations/titles, which we
//! ignore — probe data wins over playlist metadata). Entries may be
//! absolute or relative to the playlist's folder, plain paths, or
//! `file://` URLs. Remote `http(s)://` entries are skipped: Oxide is a
//! local-file player, and a skipped stream is better than a queue entry
//! that can only fail with "not a file".

use std::path::{Path, PathBuf};

use super::DecodeError;

/// Largest playlist file accepted (10 MB is tens of thousands of entries).
const MAX_PLAYLIST_BYTES: u64 = 10 * 1024 * 1024;

/// Read and parse the playlist at `path`, returning its local entries in
/// file order with relative entries resolved against the playlist folder.
pub fn load_playlist(path: &Path) -> Result<Vec<PathBuf>, DecodeError> {
    let len = std::fs::metadata(path)?.len();
    if len > MAX_PLAYLIST_BYTES {
        return Err(DecodeError::Unsupported(format!(
            "playlist too large ({len} bytes)"
        )));
    }
    let bytes = std::fs::read(path)?;
    // BOM-tolerant UTF-8 (m3u8 files from Windows tools often carry one).
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim_start_matches('\u{feff}');
    let base = path.parent().unwrap_or_else(|| Path::new(""));
    Ok(parse_playlist(text, base))
}

/// Parse playlist text: one entry per non-comment, non-blank line.
pub fn parse_playlist(text: &str, base: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for line in text.lines() {
        if let Some(entry) = parse_playlist_entry(line, base) {
            out.push(entry);
        }
    }
    out
}

/// Parse one playlist line into a local path, if it is an entry at all.
fn parse_playlist_entry(line: &str, base: &Path) -> Option<PathBuf> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    // Tolerate one pair of wrapping double quotes (some generators quote).
    let line = if line.len() >= 2 && line.starts_with('"') && line.ends_with('"') {
        &line[1..line.len() - 1]
    } else {
        line
    };
    let lower = line.to_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return None; // remote streams are out of scope for the local player
    }
    if lower.starts_with("file://") {
        return file_url_to_path(line);
    }
    let path = PathBuf::from(line);
    if path.is_absolute() {
        Some(path)
    } else {
        Some(base.join(path))
    }
}

/// Convert a `file://` URL to a local path (`file:///C:/a%20b.mkv` →
/// `C:\a b.mkv` on Windows; `file://host/share` keeps the host prefix).
fn file_url_to_path(url: &str) -> Option<PathBuf> {
    let rest = &url[url.find("://").map(|i| i + 3).unwrap_or(0)..];
    // Strip an authority component: empty or "localhost" mean local.
    let path_part = if let Some(stripped) = rest.strip_prefix("localhost/") {
        format!("/{stripped}")
    } else if let Some(slash) = rest.find('/') {
        if slash == 0 {
            rest.to_string()
        } else {
            // file://server/share — keep it as a UNC-ish path.
            rest.to_string()
        }
    } else {
        rest.to_string()
    };
    let decoded = percent_decode(&path_part);
    // Windows drive form "/C:/…" loses its leading slash.
    let bytes: &[u8] = &decoded;
    let path_bytes: &[u8] = if cfg!(windows)
        && bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
    {
        &bytes[1..]
    } else {
        bytes
    };
    Some(PathBuf::from(String::from_utf8_lossy(path_bytes).into_owned()))
}

/// Decode `%XX` percent escapes (invalid escapes pass through literally).
fn percent_decode(s: &str) -> Vec<u8> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| -> Option<u8> {
                match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                }
            };
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{parse_playlist, percent_decode};
    use std::path::{Path, PathBuf};

    #[test]
    fn parses_entries_relative_absolute_and_comments() {
        let text = "\
#EXTM3U
#EXTINF:123,Some Movie
relative/movie one.mkv

C:\\Films\\Other.mp4
# a comment
subfolder/track.flac
";
        let base = Path::new("C:/lists");
        let got = parse_playlist(text, base);
        assert_eq!(
            got,
            vec![
                PathBuf::from("C:/lists/relative/movie one.mkv"),
                PathBuf::from("C:\\Films\\Other.mp4"),
                PathBuf::from("C:/lists/subfolder/track.flac"),
            ]
        );
    }

    #[test]
    fn handles_crlf_quotes_and_skips_remote_streams() {
        let text = "#EXTM3U\r\nhttps://example.com/live.m3u8\r\n\"C:\\My Films\\a.mkv\"\r\nhttp://x/y.mp4\r\nb.mkv\r\n";
        let got = parse_playlist(text, Path::new("D:/pl"));
        assert_eq!(
            got,
            vec![
                PathBuf::from("C:\\My Films\\a.mkv"),
                PathBuf::from("D:/pl/b.mkv"),
            ],
            "remote entries skipped, quoting stripped"
        );
    }

    #[test]
    fn file_urls_decode_to_local_paths() {
        let got = parse_playlist(
            "file:///C:/My%20Films/a%20b.mkv\nfile://localhost/D:/x/y.flac\n",
            Path::new("D:/pl"),
        );
        if cfg!(windows) {
            assert_eq!(
                got,
                vec![
                    PathBuf::from("C:/My Films/a b.mkv"),
                    PathBuf::from("D:/x/y.flac"),
                ]
            );
        } else {
            // POSIX keeps the leading slash.
            assert_eq!(got[0], PathBuf::from("/C:/My Films/a b.mkv"));
        }
    }

    #[test]
    fn percent_decode_passes_invalid_escapes_through() {
        assert_eq!(percent_decode("a%20b%zz%2"), b"a b%zz%2".to_vec());
        assert_eq!(percent_decode("%C3%A9"), "é".as_bytes().to_vec());
    }
}
