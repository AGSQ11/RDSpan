//! Server certificate trust, modelled on ssh `known_hosts`.
//!
//! File format (`$XDG_DATA_HOME/rdspan/known_hosts`): one entry per line,
//! `host[:port] sha256:<hex>`. The port is omitted for 3389, IPv6 hosts are
//! bracketed (`[2001:db8::1]:3390`), host names are lower-cased, the
//! fingerprint is the lower-case hex SHA-256 of the server certificate (DER).
//! Blank lines and lines starting with `#` are ignored. The file is created
//! with mode `0600` in a `0700` directory.
//!
//! The store reads the file on every call, so several RDSpan windows see each
//! other's changes.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::settings::{AuthenticationLevel, DEFAULT_PORT, split_host_port};

/// Errors from the trust store.
#[derive(Debug, thiserror::Error)]
pub enum TrustError {
    /// File system error.
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    /// No data directory is available, so nothing can be saved.
    #[error("no trust store location available")]
    Unavailable,
    /// The fingerprint is not a SHA-256 hex string.
    #[error("invalid fingerprint: {0}")]
    InvalidFingerprint(String),
}

/// Result of looking a server up in the trust store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trust {
    /// No entry for this host and port.
    Unknown,
    /// The stored fingerprint equals the presented one.
    Matches,
    /// An entry exists with a different fingerprint (possible attack or a
    /// renewed certificate).
    Mismatch {
        /// The fingerprint on file (`sha256:<hex>`).
        stored: String,
    },
}

/// What the connection logic should do after consulting [`decide`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustDecisionKind {
    /// Connect.
    Accept,
    /// Refuse the connection.
    Reject,
    /// Ask the user; `warn_mismatch` is true when a different fingerprint is
    /// on file (show the stronger "identity changed" warning).
    AskUser {
        /// A stored fingerprint exists and differs.
        warn_mismatch: bool,
    },
}

/// mstsc server authentication policy (`authentication level:i`).
///
/// - 0 (connect without warning) and 3 (no requirement): accept always.
/// - 1 (do not connect): reject unless the fingerprint matches.
/// - 2 (warn): accept when it matches, otherwise ask the user.
///
/// `trust` is the lookup of the certificate the server presented. (Whether the
/// certificate also chains to a trusted CA is handled by the engine; a
/// certificate that validates normally should be passed as `Trust::Matches`.)
pub fn decide(level: AuthenticationLevel, trust: &Trust) -> TrustDecisionKind {
    use AuthenticationLevel::{ConnectWithoutWarning, DoNotConnect, NoRequirement, Warn};
    match (level, trust) {
        (ConnectWithoutWarning | NoRequirement, _) => TrustDecisionKind::Accept,
        (_, Trust::Matches) => TrustDecisionKind::Accept,
        (DoNotConnect, _) => TrustDecisionKind::Reject,
        (Warn, Trust::Unknown) => TrustDecisionKind::AskUser {
            warn_mismatch: false,
        },
        (Warn, Trust::Mismatch { .. }) => TrustDecisionKind::AskUser {
            warn_mismatch: true,
        },
    }
}

/// Persistent set of trusted server certificate fingerprints.
#[derive(Debug, Clone)]
pub struct TrustStore {
    path: Option<PathBuf>,
}

/// Normalises `host[:port]` to the key stored in the file.
fn normalize_key(host_port: &str) -> String {
    let (host, port) = split_host_port(host_port);
    let port = port.unwrap_or(DEFAULT_PORT);
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
        .to_ascii_lowercase();
    let h = if bare.contains(':') {
        format!("[{bare}]")
    } else {
        bare
    };
    if port == DEFAULT_PORT {
        h
    } else {
        format!("{h}:{port}")
    }
}

/// Normalises a fingerprint to `sha256:<lowercase hex>`; accepts an optional
/// `sha256:` prefix and `:` separators.
fn normalize_fp(fp: &str) -> Result<String, TrustError> {
    let t = fp.trim();
    let t = t
        .strip_prefix("sha256:")
        .or_else(|| t.strip_prefix("SHA256:"))
        .unwrap_or(t);
    let hex: String = t
        .chars()
        .filter(|c| *c != ':')
        .collect::<String>()
        .to_ascii_lowercase();
    if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(format!("sha256:{hex}"))
    } else {
        Err(TrustError::InvalidFingerprint(fp.to_owned()))
    }
}

impl TrustStore {
    /// Opens `$XDG_DATA_HOME/rdspan/known_hosts`. When no data directory
    /// exists the store is read-only empty and `remember` fails.
    pub fn open_default() -> Self {
        Self {
            path: dirs::data_dir().map(|d| d.join("rdspan").join("known_hosts")),
        }
    }

    /// Opens a store at an explicit path (created on first `remember`).
    pub fn open(path: impl Into<PathBuf>) -> Self {
        Self {
            path: Some(path.into()),
        }
    }

    /// Path of the backing file, if any.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    fn read_entries(&self) -> Vec<(String, String)> {
        let Some(path) = &self.path else {
            return Vec::new();
        };
        let text = match fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!("cannot read {}: {e}", path.display());
                }
                return Vec::new();
            }
        };
        text.lines()
            .filter_map(|l| {
                let l = l.trim();
                if l.is_empty() || l.starts_with('#') {
                    return None;
                }
                let mut it = l.split_whitespace();
                let host = it.next()?;
                let fp = it.next()?;
                Some((normalize_key(host), fp.to_ascii_lowercase()))
            })
            .collect()
    }

    fn write_entries(&self, entries: &[(String, String)]) -> Result<(), TrustError> {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        let path = self.path.as_ref().ok_or(TrustError::Unavailable)?;
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        let mut text = String::new();
        for (h, fp) in entries {
            text.push_str(h);
            text.push(' ');
            text.push_str(fp);
            text.push('\n');
        }
        let tmp = path.with_extension("tmp");
        {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
        }
        fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Compares `fingerprint_sha256_hex` with the entry for `host_port`.
    /// A fingerprint that is not valid SHA-256 hex never matches.
    pub fn lookup(&self, host_port: &str, fingerprint_sha256_hex: &str) -> Trust {
        let key = normalize_key(host_port);
        match self
            .read_entries()
            .into_iter()
            .rev()
            .find(|(h, _)| *h == key)
        {
            None => Trust::Unknown,
            Some((_, stored)) => match normalize_fp(fingerprint_sha256_hex) {
                Ok(fp) if fp == stored => Trust::Matches,
                _ => Trust::Mismatch { stored },
            },
        }
    }

    /// Returns the stored fingerprint for `host_port`, if any.
    pub fn stored(&self, host_port: &str) -> Option<String> {
        let key = normalize_key(host_port);
        self.read_entries()
            .into_iter()
            .rev()
            .find(|(h, _)| *h == key)
            .map(|(_, fp)| fp)
    }

    /// Saves (replacing any previous entry) the fingerprint for `host_port`.
    pub fn remember(
        &self,
        host_port: &str,
        fingerprint_sha256_hex: &str,
    ) -> Result<(), TrustError> {
        let fp = normalize_fp(fingerprint_sha256_hex)?;
        let key = normalize_key(host_port);
        let mut entries = self.read_entries();
        entries.retain(|(h, _)| *h != key);
        entries.push((key, fp));
        self.write_entries(&entries)
    }

    /// Removes the entry for `host_port`; succeeds when there is none.
    pub fn forget(&self, host_port: &str) -> Result<(), TrustError> {
        let key = normalize_key(host_port);
        let mut entries = self.read_entries();
        let before = entries.len();
        entries.retain(|(h, _)| *h != key);
        if entries.len() != before {
            self.write_entries(&entries)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const FP1: &str = "aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11";
    const FP2: &str = "bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22";

    fn store(tag: &str) -> (TrustStore, PathBuf) {
        let root = std::env::temp_dir().join(format!("rdspan-trust-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        (
            TrustStore::open(root.join("data").join("known_hosts")),
            root,
        )
    }

    #[test]
    fn remember_lookup_forget() {
        let (st, root) = store("rlf");
        assert_eq!(st.lookup("srv", FP1), Trust::Unknown);
        st.remember("srv", FP1).unwrap();
        assert_eq!(st.lookup("srv", FP1), Trust::Matches);
        assert_eq!(st.lookup("SRV:3389", &FP1.to_uppercase()), Trust::Matches);
        assert_eq!(
            st.lookup("srv", FP2),
            Trust::Mismatch {
                stored: format!("sha256:{FP1}")
            }
        );
        assert_eq!(st.lookup("srv:3390", FP1), Trust::Unknown);
        st.remember("srv", FP2).unwrap();
        assert_eq!(st.lookup("srv", FP2), Trust::Matches);
        st.forget("srv").unwrap();
        assert_eq!(st.lookup("srv", FP2), Trust::Unknown);
        st.forget("srv").unwrap();
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn ports_ipv6_and_file_format() {
        let (st, root) = store("fmt");
        st.remember("[2001:DB8::1]:3390", FP1).unwrap();
        st.remember("host:3389", FP2).unwrap();
        assert_eq!(st.lookup("2001:db8::1:3390", FP1), Trust::Unknown);
        assert_eq!(st.lookup("[2001:db8::1]:3390", FP1), Trust::Matches);
        let text = fs::read_to_string(st.path().unwrap()).unwrap();
        assert_eq!(
            text,
            format!("[2001:db8::1]:3390 sha256:{FP1}\nhost sha256:{FP2}\n")
        );
        let mode = fs::metadata(st.path().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn tolerates_comments_and_colon_fingerprints() {
        let (st, root) = store("cmt");
        fs::create_dir_all(st.path().unwrap().parent().unwrap()).unwrap();
        fs::write(
            st.path().unwrap(),
            format!("# hi\n\nsrv sha256:{FP1}\ngarbage\n"),
        )
        .unwrap();
        let colon: Vec<String> = FP1
            .as_bytes()
            .chunks(2)
            .map(|c| String::from_utf8_lossy(c).into_owned())
            .collect();
        assert_eq!(st.lookup("srv", &colon.join(":")), Trust::Matches);
        assert!(matches!(
            st.remember("srv", "xyz"),
            Err(TrustError::InvalidFingerprint(_))
        ));
        assert_eq!(
            st.lookup("srv", "xyz"),
            Trust::Mismatch {
                stored: format!("sha256:{FP1}")
            }
        );
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn decide_policy() {
        use AuthenticationLevel::*;
        use TrustDecisionKind::*;
        let mm = Trust::Mismatch {
            stored: "sha256:x".into(),
        };
        for t in [Trust::Unknown, Trust::Matches, mm.clone()] {
            assert_eq!(decide(ConnectWithoutWarning, &t), Accept);
            assert_eq!(decide(NoRequirement, &t), Accept);
        }
        assert_eq!(decide(DoNotConnect, &Trust::Matches), Accept);
        assert_eq!(decide(DoNotConnect, &Trust::Unknown), Reject);
        assert_eq!(decide(DoNotConnect, &mm), Reject);
        assert_eq!(decide(Warn, &Trust::Matches), Accept);
        assert_eq!(
            decide(Warn, &Trust::Unknown),
            AskUser {
                warn_mismatch: false
            }
        );
        assert_eq!(
            decide(Warn, &mm),
            AskUser {
                warn_mismatch: true
            }
        );
    }
}
