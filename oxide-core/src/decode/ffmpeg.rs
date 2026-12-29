//! Locating the `ffmpeg` / `ffprobe` executables.
//!
//! Oxide drives FFmpeg as an external process (the "sidecar" strategy): we spawn
//! `ffmpeg`/`ffprobe`, feed a media file, and read raw frames / PCM from their
//! stdout. This keeps the Rust core free of any FFmpeg C linkage, bindgen or
//! libclang requirements — the decode pipeline is just "spawn, pipe, read".
//!
//! Resolution order (first hit wins):
//! 1. `OXIDE_FFMPEG_DIR` — a directory holding `ffmpeg` / `ffprobe`.
//! 2. `OXIDE_FFMPEG` / `OXIDE_FFPROBE` — exact paths to the binaries.
//! 3. The system `PATH`.
//! 4. Well-known Windows locations (WinGet's Gyan build, the repo's `tools/`).

use std::path::{Path, PathBuf};

/// A resolved pair of FFmpeg binaries.
#[derive(Debug, Clone)]
pub struct FFmpegBin {
    /// Path to `ffmpeg` (used for decoding / probing fallbacks).
    pub ffmpeg: PathBuf,
    /// Path to `ffprobe` (used for rich metadata queries).
    pub ffprobe: Option<PathBuf>,
}

/// Resolve the FFmpeg binaries using the strategy documented above.
///
/// Returns `None` only when no usable `ffmpeg` could be found anywhere.
pub fn resolve() -> Option<FFmpegBin> {
    // 1. Explicit directory override.
    if let Ok(dir) = std::env::var("OXIDE_FFMPEG_DIR") {
        let dir = PathBuf::from(dir);
        if let Some(exe) = first_existing(&dir.join("ffmpeg")) {
            let probe = optional_bin(&dir.join("ffprobe"));
            return Some(FFmpegBin {
                ffmpeg: exe,
                ffprobe: probe,
            });
        }
    }

    // 2. Exact-path overrides.
    if let Ok(p) = std::env::var("OXIDE_FFMPEG") {
        let p = PathBuf::from(p);
        if p.is_file() {
            let probe = std::env::var("OXIDE_FFPROBE")
                .ok()
                .map(PathBuf::from)
                .filter(|p| p.is_file());
            return Some(FFmpegBin {
                ffmpeg: p,
                ffprobe: probe,
            });
        }
    }

    // 3. System PATH.
    if let Some(exe) = which_on_path("ffmpeg") {
        return Some(FFmpegBin {
            ffmpeg: exe,
            ffprobe: which_on_path("ffprobe"),
        });
    }

    // 4. Well-known locations.
    for candidate in known_locations() {
        if let Some(exe) = first_existing(&candidate.join("ffmpeg")) {
            let probe = optional_bin(&candidate.join("ffprobe"));
            return Some(FFmpegBin {
                ffmpeg: exe,
                ffprobe: probe,
            });
        }
    }

    None
}

/// Return `Some(path)` if `p` (or `p.exe`) exists as a file.
fn optional_bin(p: &Path) -> Option<PathBuf> {
    first_existing(p)
}

/// Look for an executable on the system `PATH`.
fn which_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var("PATH").ok()?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(format!("{name}.exe"));
        if candidate.is_file() {
            return Some(candidate);
        }
        // Also handle the bare name (no extension) for non-Windows.
        let bare = dir.join(name);
        if bare.is_file() {
            return Some(bare);
        }
    }
    None
}

/// Well-known on-disk locations for FFmpeg on Windows.
fn known_locations() -> Vec<PathBuf> {
    let mut out = Vec::new();

    // WinGet's Gyan.FFmpeg package: %LOCALAPPDATA%\Microsoft\WinGet\Packages\Gyan.FFmpeg*
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let packages = Path::new(&local).join("Microsoft").join("WinGet").join("Packages");
        if let Ok(entries) = std::fs::read_dir(&packages) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy().into_owned();
                if name.starts_with("Gyan.FFmpeg") {
                    // Package dir contains a versioned sub-folder with bin\.
                    if let Ok(subs) = std::fs::read_dir(entry.path()) {
                        for sub in subs.flatten() {
                            let bin = sub.path().join("bin");
                            if bin.is_dir() {
                                out.push(bin);
                            }
                        }
                    }
                }
            }
        }
    }

    // The repo's bundled BtbN shared build (dev convenience):
    // <repo>/tools/ffmpeg/ffmpeg-*/bin — located by walking up from the exe.
    if let Ok(exe) = std::env::current_exe() {
        if let Some(start) = exe.parent() {
            let mut dir = Some(start.to_path_buf());
            while let Some(d) = dir {
                let tools = d.join("tools").join("ffmpeg");
                if tools.is_dir() {
                    if let Ok(subs) = std::fs::read_dir(&tools) {
                        for sub in subs.flatten() {
                            let bin = sub.path().join("bin");
                            if bin.is_dir() {
                                out.push(bin);
                            }
                        }
                    }
                    break;
                }
                dir = match d.parent() {
                    Some(p) => Some(p.to_path_buf()),
                    None => break,
                };
            }
        }
    }

    out
}

/// Return the first existing executable among `name`, `name.exe`.
fn first_existing(p: &Path) -> Option<PathBuf> {
    let with_ext = p.with_extension("exe");
    if p.is_file() {
        Some(p.to_path_buf())
    } else if with_ext.is_file() {
        Some(with_ext)
    } else {
        None
    }
}