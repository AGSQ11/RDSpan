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
    /// The host is empty.
    #[error("invalid host: {0:?}")]
    InvalidHost(String),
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
    /// Authentication level 1 and the host was never pinned: ask the user to
    /// pin the certificate. Accepting **without** remembering is refused; the
    /// only way to proceed is accept plus remember.
    PinRequired,
    /// Ask the user; `warn_mismatch` is true when a different fingerprint is
    /// on file (show the stronger "identity changed" warning).
    AskUser {
        /// A stored fingerprint exists and differs.
        warn_mismatch: bool,
    },
}

/// Start of the trust-request `reason` for the level 1 pin prompt; the UI
/// recognises it to show a mandatory "remember" choice.
pub const PIN_REASON_PREFIX: &str =
    "Authentication level 1: the certificate is not pinned. Pin it now?";

/// mstsc server authentication policy (`authentication level:i`).
///
/// - 0 (connect without warning): accept always.
/// - 1 (do not connect): accept only when the fingerprint matches. A changed
///   certificate (`Trust::Mismatch`) is [`Reject`](TrustDecisionKind::Reject).
///   A host that was never seen (`Trust::Unknown`) gives
///   [`PinRequired`](TrustDecisionKind::PinRequired): the engine asks "Pin it
///   now?" with [`PIN_REASON_PREFIX`] and treats accept **plus** remember as
///   the only way to proceed (accept without remember is refused, as is a
///   failed save). So level 1 never connects to a certificate that is not
///   stored in `known_hosts` afterwards.
/// - 2 (warn) and 3 (no requirement specified): accept when it matches,
///   otherwise ask the user.
///
/// `trust` is the lookup of the certificate the server presented. (Whether the
/// certificate also chains to a trusted CA is handled by the engine; a
/// certificate that validates normally should be passed as `Trust::Matches`.)
pub fn decide(level: AuthenticationLevel, trust: &Trust) -> TrustDecisionKind {
    use AuthenticationLevel::{ConnectWithoutWarning, DoNotConnect, NoRequirement, Warn};
    match (level, trust) {
        (ConnectWithoutWarning, _) => TrustDecisionKind::Accept,
        (_, Trust::Matches) => TrustDecisionKind::Accept,
        (DoNotConnect, Trust::Unknown) => TrustDecisionKind::PinRequired,
        (DoNotConnect, Trust::Mismatch { .. }) => TrustDecisionKind::Reject,
        (Warn | NoRequirement, Trust::Unknown) => TrustDecisionKind::AskUser {
            warn_mismatch: false,
        },
        (Warn | NoRequirement, Trust::Mismatch { .. }) => TrustDecisionKind::AskUser {
            warn_mismatch: true,
        },
    }
}

/// Persistent set of trusted server certificate fingerprints.
#[derive(Debug, Clone)]
pub struct TrustStore {
    path: Option<PathBuf>,
}

/// Normalises `host[:port]` to the key stored in the file: lower-case host
/// without a trailing dot, IPv6 bracketed, port omitted when 3389.
fn normalize_key(host_port: &str) -> Result<String, TrustError> {
    let (host, port) = split_host_port(host_port);
    let port = port.unwrap_or(DEFAULT_PORT);
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if bare.is_empty() {
        return Err(TrustError::InvalidHost(host_port.to_owned()));
    }
    let h = if bare.contains(':') {
        format!("[{bare}]")
    } else {
        bare
    };
    Ok(if port == DEFAULT_PORT {
        h
    } else {
        format!("{h}:{port}")
    })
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

/// Parses one file line into `(key, fingerprint)`; comments, blanks and
/// invalid lines give `None` (invalid ones are logged).
fn parse_line(line: &str) -> Option<(String, String)> {
    let l = line.trim();
    if l.is_empty() || l.starts_with('#') {
        return None;
    }
    let mut it = l.split_whitespace();
    let (host, fp) = (it.next()?, it.next()?);
    match (normalize_key(host), normalize_fp(fp)) {
        (Ok(k), Ok(f)) => Some((k, f)),
        _ => {
            tracing::warn!("skipping invalid known_hosts line: {l}");
            None
        }
    }
}

impl TrustStore {
    /// Opens `$XDG_DATA_HOME/rdspan/known_hosts`. When no data directory
    /// exists the store is empty and `remember` fails with `Unavailable`.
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

    /// Reads the raw lines. A missing file is empty; other I/O errors are
    /// returned so a rewrite never starts from a wrongly empty list. Invalid
    /// UTF-8 bytes are replaced rather than failing.
    fn read_lines(&self) -> Result<Vec<String>, TrustError> {
        let Some(path) = &self.path else {
            return Ok(Vec::new());
        };
        match fs::read(path) {
            Ok(bytes) => Ok(String::from_utf8_lossy(&bytes)
                .lines()
                .map(str::to_owned)
                .collect()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e.into()),
        }
    }

    fn write_lines(&self, lines: &[String]) -> Result<(), TrustError> {
        use std::os::unix::fs::OpenOptionsExt;
        let path = self.path.as_ref().ok_or(TrustError::Unavailable)?;
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            crate::app_state::ensure_private_dir(dir)?;
        }
        let mut text = lines.join("\n");
        text.push('\n');
        let mut name = path
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_default();
        name.push(format!(".tmp.{}", std::process::id()));
        let tmp = path.with_file_name(name);
        let _ = fs::remove_file(&tmp);
        let result = (|| -> std::io::Result<()> {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
            fs::rename(&tmp, path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        Ok(result?)
    }

    /// Returns the stored fingerprint (`sha256:<hex>`) for `host_port`; the
    /// last matching line wins.
    pub fn stored(&self, host_port: &str) -> Result<Option<String>, TrustError> {
        let key = normalize_key(host_port)?;
        Ok(self
            .read_lines()?
            .iter()
            .filter_map(|l| parse_line(l))
            .rev()
            .find(|(h, _)| *h == key)
            .map(|(_, fp)| fp))
    }

    /// Like [`lookup`](Self::lookup) but reports I/O errors and invalid hosts.
    pub fn try_lookup(
        &self,
        host_port: &str,
        fingerprint_sha256_hex: &str,
    ) -> Result<Trust, TrustError> {
        Ok(match self.stored(host_port)? {
            None => Trust::Unknown,
            Some(stored) => match normalize_fp(fingerprint_sha256_hex) {
                Ok(fp) if fp == stored => Trust::Matches,
                _ => Trust::Mismatch { stored },
            },
        })
    }

    /// Compares `fingerprint_sha256_hex` with the entry for `host_port`.
    /// A fingerprint that is not valid SHA-256 hex never matches. If the file
    /// cannot be read or the host is empty the result is `Unknown` (the user
    /// is asked or the connection refused, never silently accepted).
    pub fn lookup(&self, host_port: &str, fingerprint_sha256_hex: &str) -> Trust {
        self.try_lookup(host_port, fingerprint_sha256_hex)
            .unwrap_or_else(|e| {
                tracing::warn!("trust lookup failed: {e}");
                Trust::Unknown
            })
    }

    /// Saves the fingerprint for `host_port`: the matching line is replaced in
    /// place (duplicates removed) or a new line appended; every other line,
    /// including comments, is kept as is.
    pub fn remember(
        &self,
        host_port: &str,
        fingerprint_sha256_hex: &str,
    ) -> Result<(), TrustError> {
        let fp = normalize_fp(fingerprint_sha256_hex)?;
        let key = normalize_key(host_port)?;
        let mut out = Vec::new();
        let mut done = false;
        for line in self.read_lines()? {
            if parse_line(&line).is_some_and(|(h, _)| h == key) {
                if !done {
                    out.push(format!("{key} {fp}"));
                    done = true;
                }
            } else {
                out.push(line);
            }
        }
        if !done {
            out.push(format!("{key} {fp}"));
        }
        self.write_lines(&out)
    }

    /// Removes the entry for `host_port`; succeeds when there is none. Other
    /// lines are kept as is.
    pub fn forget(&self, host_port: &str) -> Result<(), TrustError> {
        let key = normalize_key(host_port)?;
        let lines = self.read_lines()?;
        let kept: Vec<String> = lines
            .iter()
            .filter(|l| !parse_line(l).is_some_and(|(h, _)| h == key))
            .cloned()
            .collect();
        if kept.len() != lines.len() {
            self.write_lines(&kept)?;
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
        }
        assert_eq!(decide(NoRequirement, &Trust::Matches), Accept);
        assert_eq!(
            decide(NoRequirement, &Trust::Unknown),
            AskUser {
                warn_mismatch: false
            }
        );
        assert_eq!(
            decide(NoRequirement, &mm),
            AskUser {
                warn_mismatch: true
            }
        );
        assert_eq!(decide(DoNotConnect, &Trust::Matches), Accept);
        assert_eq!(decide(DoNotConnect, &Trust::Unknown), PinRequired);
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

    #[test]
    fn non_utf8_byte_keeps_pins_and_comments_survive() {
        let (st, root) = store("raw");
        fs::create_dir_all(st.path().unwrap().parent().unwrap()).unwrap();
        let mut raw = format!("# my comment\nkeep sha256:{FP1}\nweird line\n").into_bytes();
        raw.extend_from_slice(&[0xFF, b'\n']);
        fs::write(st.path().unwrap(), raw).unwrap();
        assert_eq!(st.lookup("keep", FP1), Trust::Matches);
        st.remember("new.example.com.", FP2).unwrap();
        assert_eq!(st.lookup("NEW.example.com", FP2), Trust::Matches);
        st.remember("keep", FP2).unwrap();
        let text = fs::read_to_string(st.path().unwrap()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "# my comment");
        assert_eq!(lines[1], format!("keep sha256:{FP2}"));
        assert_eq!(lines[2], "weird line");
        assert!(lines.contains(&format!("new.example.com sha256:{FP2}").as_str()));
        st.forget("keep").unwrap();
        assert!(
            fs::read_to_string(st.path().unwrap())
                .unwrap()
                .contains("# my comment")
        );
        assert!(matches!(
            st.remember("  ", FP1),
            Err(TrustError::InvalidHost(_))
        ));
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn io_error_is_not_treated_as_empty() {
        let (st, root) = store("ioerr");
        // A directory where the file should be: read fails with a non-NotFound error.
        fs::create_dir_all(st.path().unwrap()).unwrap();
        assert!(matches!(st.remember("srv", FP1), Err(TrustError::Io(_))));
        assert!(matches!(st.forget("srv"), Err(TrustError::Io(_))));
        fs::remove_dir_all(root).ok();
    }
}
