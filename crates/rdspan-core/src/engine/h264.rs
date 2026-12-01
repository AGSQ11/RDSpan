//! H.264 decoder acquisition for the EGFX graphics pipeline (AVC420/AVC444).
//!
//! [`load_decoder`] returns the decoder handed to
//! `ironrdp_egfx::client::GraphicsPipelineClient::new`. The EGFX client advertises the
//! AVC capability sets (V8.1 AVC420, V10.x AVC420 and AVC444/AVC444v2) only when a decoder
//! is present and, for AVC444, only when it returns YUV planes (the OpenH264 decoder does).
//! Without a decoder the session still works through ClearCodec, Planar, RemoteFX and
//! RemoteFX Progressive.
//!
//! # Sources, in order
//!
//! 1. `RDSPAN_H264=0` (or `false`/`off`) in the environment: no decoder at all.
//! 2. Feature `h264-bundled`: OpenH264 compiled from source into the binary.
//! 3. Feature `h264`: Cisco's prebuilt OpenH264 loaded at runtime from the first path of
//!    [`candidate_paths`] that loads (see below).
//!
//! # Accepted libraries (feature `h264`)
//!
//! The `openh264` crate refuses any file whose SHA-256 is not in its list of official
//! Cisco release binaries: OpenH264 2.6.0 (soname `libopenh264.so.7`) and 2.7.0 (soname
//! `libopenh264.so.8`). A distribution build with a different version or patched code is
//! rejected. Download the official file from <https://github.com/cisco/openh264/releases>
//! (for example `libopenh264-2.7.0-linux64.8.so.bz2`), decompress it and place it at
//! `$XDG_DATA_HOME/rdspan/libopenh264.so` (default `~/.local/share/rdspan/`) or point
//! `RDSPAN_OPENH264_PATH` at it. RDSpan never downloads it by itself.

use ironrdp_egfx::decode::H264Decoder;
use std::path::PathBuf;
use tracing::info;
#[cfg(all(feature = "h264", not(feature = "h264-bundled")))]
use tracing::warn;

/// Environment variable pointing at a `libopenh264` shared object.
pub const ENV_LIBRARY_PATH: &str = "RDSPAN_OPENH264_PATH";
/// Environment variable; `0`, `false` or `off` disables H.264 decoding entirely.
pub const ENV_DISABLE: &str = "RDSPAN_H264";

/// Whether `RDSPAN_H264=0` asks for no decoder.
pub fn disabled_by_env() -> bool {
    std::env::var(ENV_DISABLE)
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "off"
            )
        })
        .unwrap_or(false)
}

/// Library file names tried in each directory, newest first.
#[cfg(not(windows))]
const LIB_NAMES: [&str; 3] = ["libopenh264.so.8", "libopenh264.so.7", "libopenh264.so"];
/// Cisco's Windows release names (`openh264-2.7.0-win64.dll`), then a plain name.
#[cfg(windows)]
const LIB_NAMES: [&str; 3] = [
    "openh264-2.7.0-win64.dll",
    "openh264-2.6.0-win64.dll",
    "openh264.dll",
];

/// System directories searched for `libopenh264` (distro packages, the Fedora/Cisco
/// repository and the Flatpak `org.freedesktop.Platform.openh264` extension).
#[cfg(windows)]
const SYSTEM_DIRS: [&str; 0] = [];
#[cfg(not(windows))]
const SYSTEM_DIRS: [&str; 7] = [
    "/usr/lib64",
    "/usr/lib/x86_64-linux-gnu",
    "/usr/lib/aarch64-linux-gnu",
    "/usr/lib",
    "/usr/lib/x86_64-linux-gnu/GL/openh264/extra",
    "/usr/lib/aarch64-linux-gnu/GL/openh264/extra",
    "/usr/lib/extensions/openh264/extra",
];

/// Library search order: `RDSPAN_OPENH264_PATH` (only when it names an existing file; a
/// bad value is logged and skipped), the per-user data dir, then system dirs. The other
/// entries are not checked and may not exist; see [`existing_unique_candidates`].
pub fn candidate_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(p) = std::env::var_os(ENV_LIBRARY_PATH).filter(|p| !p.is_empty()) {
        let p = PathBuf::from(p);
        if p.is_file() {
            out.push(p);
        } else {
            tracing::warn!(
                "{ENV_LIBRARY_PATH}={} is not a file; ignoring it",
                p.display()
            );
        }
    }
    out.extend(candidate_paths_from(dirs::data_dir()));
    out
}

/// Existing files of [`candidate_paths`], in order, each real file once (symlinks to the
/// same library are collapsed by canonical path).
pub fn existing_unique_candidates() -> Vec<PathBuf> {
    let mut seen = Vec::new();
    let mut out = Vec::new();
    for p in candidate_paths() {
        if !p.is_file() {
            continue;
        }
        let canon = p.canonicalize().unwrap_or_else(|_| p.clone());
        if !seen.contains(&canon) {
            seen.push(canon);
            out.push(p);
        }
    }
    out
}

fn candidate_paths_from(data_dir: Option<PathBuf>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(d) = data_dir {
        out.push(d.join("rdspan").join(if cfg!(windows) {
            "openh264.dll"
        } else {
            "libopenh264.so"
        }));
    }
    for dir in SYSTEM_DIRS {
        for name in LIB_NAMES {
            out.push(PathBuf::from(dir).join(name));
        }
    }
    out
}

/// Return the H.264 decoder for the EGFX pipeline, or `None` (logged at info) when
/// H.264 is disabled or no usable OpenH264 is available.
pub fn load_decoder() -> Option<Box<dyn H264Decoder>> {
    if disabled_by_env() {
        info!("H.264 disabled by {ENV_DISABLE}=0; EGFX will use RemoteFX/ClearCodec/Planar only");
        return None;
    }
    load_decoder_impl()
}

#[cfg(feature = "h264-bundled")]
fn load_decoder_impl() -> Option<Box<dyn H264Decoder>> {
    match ironrdp_egfx::decode::OpenH264Decoder::new() {
        Ok(d) => {
            info!("H.264 decoder active: bundled OpenH264 (AVC420/AVC444)");
            Some(Box::new(d))
        }
        Err(e) => {
            info!("H.264 unavailable: bundled OpenH264 failed to initialise: {e}");
            None
        }
    }
}

/// Identity of a library file: canonical path, modification time and length. A replaced
/// file has another identity and is tried again.
#[cfg(all(feature = "h264", not(feature = "h264-bundled")))]
type FileKey = (PathBuf, Option<std::time::SystemTime>, u64);

#[cfg(all(feature = "h264", not(feature = "h264-bundled")))]
fn file_key(path: &std::path::Path) -> FileKey {
    let canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let md = std::fs::metadata(&canon).ok();
    (
        canon,
        md.as_ref().and_then(|m| m.modified().ok()),
        md.map_or(0, |m| m.len()),
    )
}

/// Files rejected so far, kept for the process: a file rejected once (bad hash, not
/// loadable) is not re-read and re-hashed on later connections unless it changed.
#[cfg(all(feature = "h264", not(feature = "h264-bundled")))]
static REJECTED: std::sync::OnceLock<std::sync::Mutex<Vec<FileKey>>> = std::sync::OnceLock::new();

#[cfg(all(feature = "h264", not(feature = "h264-bundled")))]
fn load_decoder_impl() -> Option<Box<dyn H264Decoder>> {
    let rejected = REJECTED.get_or_init(Default::default);
    for path in existing_unique_candidates() {
        let key = file_key(&path);
        if rejected.lock().is_ok_and(|r| r.contains(&key)) {
            continue;
        }
        match ironrdp_egfx::decode::OpenH264Decoder::from_library_path(&path) {
            Ok(d) => {
                info!("H.264 decoder active: OpenH264 from {}", path.display());
                return Some(Box::new(d));
            }
            Err(e) => {
                warn!(
                    "Ignoring {}: not an official Cisco OpenH264 2.6.0/2.7.0 build or not loadable ({e})",
                    path.display()
                );
                if let Ok(mut r) = rejected.lock() {
                    r.push(key);
                }
            }
        }
    }
    info!(
        "H.264 unavailable: no usable libopenh264 found. To enable it, download Cisco's \
         official build from https://github.com/cisco/openh264/releases (2.6.0 or 2.7.0, \
         linux64) and put it at ~/.local/share/rdspan/libopenh264.so or set {ENV_LIBRARY_PATH}"
    );
    None
}

#[cfg(not(any(feature = "h264", feature = "h264-bundled")))]
fn load_decoder_impl() -> Option<Box<dyn H264Decoder>> {
    info!(
        "H.264 unavailable: built without the `h264`/`h264-bundled` feature; EGFX will use \
         RemoteFX/ClearCodec/Planar only"
    );
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_order_user_dir_before_system() {
        let v = candidate_paths_from(Some(PathBuf::from("/home/u/.local/share")));
        assert_eq!(
            v[0],
            PathBuf::from("/home/u/.local/share/rdspan/libopenh264.so")
        );
        assert_eq!(v[1], PathBuf::from("/usr/lib64/libopenh264.so.8"));
        assert!(v.contains(&PathBuf::from("/usr/lib64/libopenh264.so.7")));
        assert!(v.contains(&PathBuf::from("/usr/lib/x86_64-linux-gnu/libopenh264.so.7")));
        assert!(v.contains(&PathBuf::from("/usr/lib/libopenh264.so")));
        assert!(
            v.iter()
                .any(|p| p.to_string_lossy().contains("GL/openh264/extra"))
        );
    }

    #[test]
    fn env_path_that_is_not_a_file_is_not_a_candidate() {
        // Serialised by being the only test touching this variable.
        // SAFETY: no other test in this crate reads or writes RDSPAN_OPENH264_PATH.
        unsafe { std::env::set_var(ENV_LIBRARY_PATH, "/nonexistent/libopenh264.so") };
        let v = candidate_paths();
        unsafe { std::env::remove_var(ENV_LIBRARY_PATH) };
        assert!(!v.contains(&PathBuf::from("/nonexistent/libopenh264.so")));
    }

    #[test]
    fn candidates_without_data_dir() {
        let v = candidate_paths_from(None);
        assert_eq!(v[0], PathBuf::from("/usr/lib64/libopenh264.so.8"));
    }
}
