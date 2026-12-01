//! Persisted application state (`$XDG_CONFIG_HOME/rdspan/state.json`): the
//! recent-computers list (like mstsc's Computer combo box), the last window
//! geometry and the last used `.rdp` path.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Maximum number of computers kept in the MRU list (mstsc keeps 10).
pub const MAX_MRU: usize = 10;

/// Errors from saving state.
#[derive(Debug, thiserror::Error)]
pub enum StateError {
    /// File system error.
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    /// Serialisation error.
    #[error("state format error: {0}")]
    Format(#[from] serde_json::Error),
    /// No config directory is available.
    #[error("no state location available")]
    Unavailable,
}

/// Window position and size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowGeometry {
    /// Left edge in pixels (may be negative on multi-monitor setups).
    pub x: i32,
    /// Top edge in pixels.
    pub y: i32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Whether the window was maximized.
    pub maximized: bool,
}

fn lenient_window<'de, D>(d: D) -> Result<Option<WindowGeometry>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = serde_json::Value::deserialize(d)?;
    Ok(serde_json::from_value(v).unwrap_or(None))
}

/// Persisted state. Unknown JSON fields are ignored and missing ones default,
/// so older and newer versions can share the file.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AppState {
    /// Recently used computers, most recent first (at most [`MAX_MRU`]).
    pub mru: Vec<String>,
    /// Geometry of the main window when last closed. A malformed value is dropped
    /// instead of discarding the rest of the state.
    #[serde(deserialize_with = "lenient_window")]
    pub window: Option<WindowGeometry>,
    /// Last `.rdp` file opened or saved.
    pub last_settings_path: Option<PathBuf>,
    /// Hosts for which the "unknown publisher" consent dialog is skipped
    /// ("Don't ask me again for connections to this computer").
    pub trusted_rdp_hosts: Vec<String>,
    /// Where this state is stored; not serialised. `None` means the default path.
    #[serde(skip)]
    path: Option<PathBuf>,
}

/// Creates `dir` (and parents) with mode 0700 and enforces 0700 only on a
/// directory this call created or whose final component is `rdspan`; an
/// arbitrary pre-existing directory (for example `/tmp`) is never chmod-ed.
pub(crate) fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    let existed = dir.exists();
    if !existed || dir.file_name().is_some_and(|n| n == "rdspan") {
        return crate::fsutil::mkdir_private(dir);
    }
    fs::create_dir_all(dir)
}

/// `$XDG_CONFIG_HOME/rdspan/state.json`, if a config directory exists.
pub fn state_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("rdspan").join("state.json"))
}

/// `$XDG_CONFIG_HOME/rdspan/Default.rdp` (mstsc keeps `Default.rdp` in
/// Documents; RDSpan keeps it under the config directory). Falls back to a
/// relative `Default.rdp` when no config directory exists.
pub fn default_rdp_path() -> PathBuf {
    dirs::config_dir()
        .map(|d| d.join("rdspan").join("Default.rdp"))
        .unwrap_or_else(|| PathBuf::from("Default.rdp"))
}

/// The user's Documents directory (default location of saved `.rdp` files),
/// falling back to the home directory.
pub fn documents_dir() -> Option<PathBuf> {
    dirs::document_dir().or_else(dirs::home_dir)
}

/// The user's Pictures directory (screenshots go to `<Pictures>/RDSpan`).
pub fn pictures_dir() -> Option<PathBuf> {
    dirs::picture_dir().or_else(|| dirs::home_dir().map(|h| h.join("Pictures")))
}

/// What may be written to disk or the keyring. mstsc `/public` (public mode, `public
/// mode:i:1`) keeps no credentials, no recent-computers list, no trusted-host
/// "don't ask again" entries and does not update `Default.rdp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PersistencePolicy {
    public: bool,
}

impl PersistencePolicy {
    /// Policy for a connection; `public` is `ConnectionSettings::public_mode`.
    pub fn new(public: bool) -> Self {
        Self { public }
    }

    /// Whether the connection is in public mode.
    pub fn is_public(&self) -> bool {
        self.public
    }

    /// Push the computer to the MRU list (and save the state file).
    pub fn save_mru(&self) -> bool {
        !self.public
    }

    /// Use a password saved by an earlier connection (public mode: never).
    pub fn use_saved_credentials(&self) -> bool {
        !self.public
    }

    /// Remember the `.rdp` path as the last used file (`last_settings_path`).
    pub fn save_last_path(&self) -> bool {
        !self.public
    }

    /// Keep a PNG copy of a screenshot under Pictures (the clipboard copy is always made).
    pub fn save_screenshot_copy(&self) -> bool {
        !self.public
    }

    /// Store a typed password in the credential store ("Remember me").
    pub fn store_credentials(&self, requested: bool) -> bool {
        requested && !self.public
    }

    /// Remember a certificate decision. `required` is a pin the connection cannot
    /// proceed without (authentication level 1), which stays on in public mode.
    pub fn remember_trust(&self, requested: bool, required: bool) -> bool {
        required || (requested && !self.public)
    }

    /// Offer the "Don't ask me again" check boxes (consent and certificate dialogs).
    pub fn allow_dont_ask_again(&self) -> bool {
        !self.public
    }

    /// Write the window placement (`winposstr`) into `Default.rdp`. mstsc does that
    /// only for connections started from its dialog.
    pub fn persist_winposstr(&self, started_from_dialog: bool) -> bool {
        started_from_dialog && !self.public
    }
}

impl AppState {
    /// Loads the state from the default path; never fails (defaults on any error).
    pub fn load() -> Self {
        match state_path() {
            Some(p) => Self::load_from(&p),
            None => Self::default(),
        }
    }

    /// Loads from an explicit path; never fails. The path is remembered for [`save`](Self::save).
    pub fn load_from(path: &Path) -> Self {
        let mut s = match fs::read(path) {
            Ok(bytes) => serde_json::from_slice::<AppState>(&bytes).unwrap_or_else(|e| {
                tracing::warn!("ignoring unreadable state file {}: {e}", path.display());
                AppState::default()
            }),
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!("cannot read state file {}: {e}", path.display());
                }
                AppState::default()
            }
        };
        // Re-run entries through push_mru (oldest first) to dedupe and drop blanks.
        let entries = std::mem::take(&mut s.mru);
        for e in entries.iter().rev() {
            s.push_mru(e);
        }
        s.path = Some(path.to_owned());
        s
    }

    /// Saves to the path it was loaded from (or the default path).
    pub fn save(&self) -> Result<(), StateError> {
        let path = match &self.path {
            Some(p) => p.clone(),
            None => state_path().ok_or(StateError::Unavailable)?,
        };
        self.save_to(&path)
    }

    /// Saves to an explicit path (atomic replace; directory created).
    pub fn save_to(&self, path: &Path) -> Result<(), StateError> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            crate::app_state::ensure_private_dir(dir)?;
        }
        let json = serde_json::to_vec_pretty(self)?;
        Ok(crate::fsutil::write_atomic(path, &json, true)?)
    }

    /// Moves `computer` to the front of the MRU list (case-insensitive
    /// de-duplication, empty strings ignored) and trims to [`MAX_MRU`].
    pub fn push_mru(&mut self, computer: &str) {
        let c = computer.trim();
        if c.is_empty() {
            return;
        }
        self.mru.retain(|m| !m.eq_ignore_ascii_case(c));
        self.mru.insert(0, c.to_owned());
        self.mru.truncate(MAX_MRU);
    }

    /// Whether the consent dialog is skipped for `host` (case-insensitive).
    pub fn is_trusted_rdp_host(&self, host: &str) -> bool {
        let h = host.trim();
        self.trusted_rdp_hosts
            .iter()
            .any(|t| t.eq_ignore_ascii_case(h))
    }

    /// Remembers `host` as trusted (no duplicates, empty ignored).
    pub fn trust_rdp_host(&mut self, host: &str) {
        let h = host.trim();
        if !h.is_empty() && !self.is_trusted_rdp_host(h) {
            self.trusted_rdp_hosts.push(h.to_owned());
        }
    }

    /// Removes `computer` from the MRU list (case-insensitive).
    pub fn remove_mru(&mut self, computer: &str) {
        self.mru
            .retain(|m| !m.eq_ignore_ascii_case(computer.trim()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("rdspan-state-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        root.join("cfg").join("state.json")
    }

    #[test]
    fn bad_or_partial_window_keeps_other_fields() {
        let json = r#"{"mru":["a.example.com"],"trusted_rdp_hosts":["a.example.com"],"window":{"x":1,"y":2}}"#;
        let p = tmp("partialwin");
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, json).unwrap();
        let s = AppState::load_from(&p);
        assert_eq!(s.mru, vec!["a.example.com"]);
        assert_eq!(s.trusted_rdp_hosts, vec!["a.example.com"]);
        let w = s.window.unwrap();
        assert_eq!((w.x, w.y, w.width, w.height), (1, 2, 0, 0));
        let json = r#"{"mru":["b.example.com"],"window":"junk"}"#;
        fs::write(&p, json).unwrap();
        let s = AppState::load_from(&p);
        assert_eq!(s.mru, vec!["b.example.com"]);
        assert!(s.window.is_none());
        fs::remove_dir_all(p.parent().unwrap().parent().unwrap()).ok();
    }

    #[test]
    fn trusted_hosts() {
        let mut s = AppState::default();
        s.trust_rdp_host(" Srv.Example ");
        s.trust_rdp_host("srv.example");
        s.trust_rdp_host("");
        assert_eq!(s.trusted_rdp_hosts.len(), 1);
        assert!(s.is_trusted_rdp_host("SRV.example"));
        assert!(!s.is_trusted_rdp_host("other"));
    }

    #[test]
    fn persistence_policy() {
        let normal = PersistencePolicy::new(false);
        assert!(normal.save_mru() && normal.allow_dont_ask_again());
        assert!(normal.store_credentials(true) && !normal.store_credentials(false));
        assert!(normal.remember_trust(true, false) && !normal.remember_trust(false, false));
        assert!(normal.persist_winposstr(true) && !normal.persist_winposstr(false));
        let public = PersistencePolicy::new(true);
        assert!(public.is_public());
        assert!(!public.save_mru() && !public.allow_dont_ask_again());
        assert!(!public.store_credentials(true));
        assert!(!public.remember_trust(true, false));
        assert!(
            public.remember_trust(false, true),
            "a required pin still applies"
        );
        assert!(!public.persist_winposstr(true));
        assert!(!public.use_saved_credentials() && !public.save_last_path());
        assert!(!public.save_screenshot_copy());
        assert!(normal.use_saved_credentials() && normal.save_last_path());
        assert!(normal.save_screenshot_copy());
    }

    #[test]
    fn mru_behaviour() {
        let mut s = AppState::default();
        for i in 0..15 {
            s.push_mru(&format!("host{i}"));
        }
        assert_eq!(s.mru.len(), MAX_MRU);
        assert_eq!(s.mru[0], "host14");
        s.push_mru("HOST10");
        s.push_mru("host12");
        assert_eq!(s.mru[0], "host12");
        assert_eq!(s.mru[1], "HOST10");
        assert_eq!(
            s.mru
                .iter()
                .filter(|m| m.eq_ignore_ascii_case("host10"))
                .count(),
            1
        );
        s.push_mru("  ");
        assert_eq!(s.mru.len(), MAX_MRU);
        s.remove_mru("host12");
        assert_eq!(s.mru[0], "HOST10");
    }

    #[test]
    fn save_and_load_round_trip() {
        let p = tmp("rt");
        let mut s = AppState::load_from(&p);
        assert!(s.mru.is_empty() && s.window.is_none() && s.last_settings_path.is_none());
        s.push_mru("a.example.com");
        s.window = Some(WindowGeometry {
            x: -10,
            y: 20,
            width: 800,
            height: 600,
            maximized: true,
        });
        s.last_settings_path = Some(PathBuf::from("/tmp/x.rdp"));
        s.save().unwrap();
        let back = AppState::load_from(&p);
        assert_eq!(back.mru, vec!["a.example.com"]);
        assert_eq!(back.window, s.window);
        assert_eq!(back.last_settings_path, s.last_settings_path);
        fs::remove_dir_all(p.parent().unwrap().parent().unwrap()).ok();
    }

    #[test]
    fn corrupt_and_partial_files_do_not_fail() {
        let p = tmp("bad");
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, "{ nope").unwrap();
        assert!(AppState::load_from(&p).mru.is_empty());
        fs::write(&p, r#"{"mru":["a","b"],"future_field":1}"#).unwrap();
        assert_eq!(AppState::load_from(&p).mru, vec!["a", "b"]);
        fs::write(&p, r#"{"mru":["a"," ","A","b",""]}"#).unwrap();
        assert_eq!(AppState::load_from(&p).mru, vec!["a", "b"]);
        let many: Vec<String> = (0..30).map(|i| format!("h{i}")).collect();
        fs::write(
            &p,
            serde_json::to_vec(&serde_json::json!({ "mru": many })).unwrap(),
        )
        .unwrap();
        assert_eq!(AppState::load_from(&p).mru.len(), MAX_MRU);
        fs::remove_dir_all(p.parent().unwrap().parent().unwrap()).ok();
    }

    #[test]
    fn default_paths_are_under_rdspan() {
        let p = default_rdp_path();
        assert!(p.ends_with("Default.rdp"));
    }

    #[cfg(unix)]
    #[test]
    fn preexisting_directory_mode_is_untouched() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("rdspan-keepmode-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        AppState::default()
            .save_to(&root.join("state.json"))
            .unwrap();
        crate::credentials::CredentialStore::set(
            &crate::credentials::FileCredentialStore::new(root.join("c.json")),
            "h",
            "u",
            "p",
        )
        .unwrap();
        crate::trust::TrustStore::open(root.join("kh"))
            .remember("h", &"a".repeat(64))
            .unwrap();
        assert_eq!(
            fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o755
        );
        // A directory the store creates itself is private.
        let sub = root.join("new");
        AppState::default()
            .save_to(&sub.join("state.json"))
            .unwrap();
        assert_eq!(
            fs::metadata(&sub).unwrap().permissions().mode() & 0o777,
            0o700
        );
        fs::remove_dir_all(root).ok();
    }
}
