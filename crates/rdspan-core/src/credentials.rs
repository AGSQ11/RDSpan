//! Saved credentials: the Secret Service through libsecret when the `keyring`
//! feature is on and the service answers, otherwise a JSON file (mode `0600` on Unix).
//!
//! # Threading
//!
//! The libsecret calls are the synchronous API and **block** (they talk D-Bus
//! and may wait for an unlock prompt). Call [`CredentialStore`] methods from a
//! worker thread (`gio::spawn_blocking` or `std::thread`), never from the GTK
//! main thread.
//!
//! # Security warning
//!
//! [`FileCredentialStore`] only **base64-encodes** passwords. That is
//! obfuscation, not encryption: anyone who can read the file can recover the
//! password. It exists so the app still works on systems without a Secret
//! Service (minimal desktops, containers). On Unix the file is created with
//! mode `0600` in a `0700` directory. That applies to Unix only: on Windows
//! (`%APPDATA%\rdspan\credentials.json`) the passwords are base64 and RDSpan
//! sets no ACL, so the file has whatever access the profile directory gives.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Once;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use serde::{Deserialize, Serialize};

use crate::settings::ConnectionSettings;

/// Secret Service schema name.
pub const SCHEMA_NAME: &str = "io.github.agsq11.rdspan";

/// Errors from credential storage.
#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    /// File system error.
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    /// The credentials file could not be written.
    #[error("credential file format error: {0}")]
    Format(#[from] serde_json::Error),
    /// The stored value is not valid base64 / UTF-8.
    #[error("corrupt stored credential")]
    Corrupt,
    /// The Secret Service reported an error (message from libsecret).
    #[error("secret service error: {0}")]
    Backend(String),
    /// No storage location is available (no config directory).
    #[error("no credential storage location available")]
    Unavailable,
}

/// Which backend a store uses, so the UI can tell the user how safe saved
/// passwords are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreKind {
    /// The desktop Secret Service (gnome-keyring, KWallet) through libsecret.
    SecretService,
    /// A file (mode `0600` on Unix) with base64-obfuscated passwords (not encrypted).
    File,
    /// No backend at all: nothing can be saved on this system.
    Unavailable,
}

/// Storage for saved passwords keyed by host and user. Methods block; see the
/// module docs.
pub trait CredentialStore: Send + Sync {
    /// Returns the saved password for `host`/`user`, if any.
    fn get(&self, host: &str, user: &str) -> Result<Option<String>, CredentialError>;
    /// Saves (or replaces) the password for `host`/`user`.
    fn set(&self, host: &str, user: &str, password: &str) -> Result<(), CredentialError>;
    /// Removes the saved password for `host`/`user`; succeeds when none exists.
    fn delete(&self, host: &str, user: &str) -> Result<(), CredentialError>;
    /// The backend in use.
    fn kind(&self) -> StoreKind;
}

/// The single normalisation of the store key for a connection: lower-cased
/// `host:port` (IPv6 bracketed) and the user name. UI and engine must both use
/// this so a password saved by one is found by the other.
pub fn credential_key(settings: &ConnectionSettings) -> (String, String) {
    (
        settings.host_port().to_lowercase(),
        settings.username.clone(),
    )
}

// ---------------------------------------------------------------------------
// File store
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Serialize, Deserialize)]
struct FileData {
    #[serde(default)]
    entries: Vec<FileEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
struct FileEntry {
    host: String,
    user: String,
    /// Base64 of the UTF-8 password. Obfuscation only.
    password_b64: String,
}

static OBFUSCATION_NOTICE: Once = Once::new();

/// Credential store in a JSON file (mode `0600`, directory `0700`).
///
/// **Passwords are only base64-encoded, not encrypted.** See the module docs.
#[derive(Debug, Clone)]
pub struct FileCredentialStore {
    path: PathBuf,
}

impl FileCredentialStore {
    /// Store at an explicit path (used by tests; the parent directory is created on save).
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Store at `$XDG_CONFIG_HOME/rdspan/credentials.json`; `None` when there
    /// is no config directory.
    pub fn at_default_path() -> Option<Self> {
        dirs::config_dir().map(|d| Self::new(d.join("rdspan").join("credentials.json")))
    }

    /// Path of the backing file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Reads the file. An unparseable file is moved to `<path>.corrupt.<unix time>` (never overwriting an earlier backup) and
    /// treated as empty so saving still works.
    fn read(&self) -> Result<FileData, CredentialError> {
        let bytes = match fs::read(&self.path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(FileData::default()),
            Err(e) => return Err(e.into()),
        };
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(FileData::default());
        }
        match serde_json::from_slice(&bytes) {
            Ok(d) => Ok(d),
            Err(e) => {
                let stamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                let mut name = self.path.as_os_str().to_os_string();
                name.push(format!(".corrupt.{stamp}"));
                // Never overwrite an earlier backup.
                let mut n = 0u32;
                while Path::new(&name).exists() {
                    n += 1;
                    name = self.path.as_os_str().to_os_string();
                    name.push(format!(".corrupt.{stamp}.{n}"));
                }
                tracing::warn!(
                    "credentials file {} is unreadable ({e}); moving it to {}",
                    self.path.display(),
                    Path::new(&name).display()
                );
                fs::rename(&self.path, &name)?;
                Ok(FileData::default())
            }
        }
    }

    fn write(&self, data: &FileData) -> Result<(), CredentialError> {
        if let Some(dir) = self.path.parent().filter(|d| !d.as_os_str().is_empty()) {
            crate::app_state::ensure_private_dir(dir)?;
        }
        let json = serde_json::to_vec_pretty(data)?;
        Ok(crate::fsutil::write_atomic(&self.path, &json, true)?)
    }
}

impl CredentialStore for FileCredentialStore {
    fn get(&self, host: &str, user: &str) -> Result<Option<String>, CredentialError> {
        let _guard = crate::fsutil::lock_stores();
        let data = self.read()?;
        match data
            .entries
            .iter()
            .find(|e| e.host == host && e.user == user)
        {
            None => Ok(None),
            Some(e) => {
                let raw = B64
                    .decode(e.password_b64.trim())
                    .map_err(|_| CredentialError::Corrupt)?;
                String::from_utf8(raw)
                    .map(Some)
                    .map_err(|_| CredentialError::Corrupt)
            }
        }
    }

    fn set(&self, host: &str, user: &str, password: &str) -> Result<(), CredentialError> {
        OBFUSCATION_NOTICE.call_once(|| {
            tracing::debug!(
                "saving passwords to {} (base64 obfuscation only, NOT encrypted); \
                 install a Secret Service (gnome-keyring, KWallet) for real protection",
                self.path.display()
            );
        });
        let _guard = crate::fsutil::lock_stores();
        let mut data = self.read()?;
        data.entries.retain(|e| !(e.host == host && e.user == user));
        data.entries.push(FileEntry {
            host: host.to_owned(),
            user: user.to_owned(),
            password_b64: B64.encode(password.as_bytes()),
        });
        self.write(&data)
    }

    fn delete(&self, host: &str, user: &str) -> Result<(), CredentialError> {
        let _guard = crate::fsutil::lock_stores();
        let mut data = self.read()?;
        let before = data.entries.len();
        data.entries.retain(|e| !(e.host == host && e.user == user));
        if data.entries.len() != before {
            self.write(&data)?;
        }
        Ok(())
    }

    fn kind(&self) -> StoreKind {
        StoreKind::File
    }
}

// ---------------------------------------------------------------------------
// Secret Service (libsecret)
// ---------------------------------------------------------------------------

#[cfg(all(feature = "keyring", target_os = "linux"))]
mod secret_service {
    use std::collections::HashMap;

    use libsecret::{Schema, SchemaAttributeType, SchemaFlags};

    use super::{CredentialError, CredentialStore, SCHEMA_NAME, StoreKind};

    /// Credential store backed by libsecret (Secret Service, e.g. gnome-keyring).
    ///
    /// Items use schema `io.github.agsq11.rdspan` with attributes `host` and
    /// `user` and the label `RDSpan: user@host`. Calls block.
    #[derive(Debug, Default, Clone, Copy)]
    pub struct SecretServiceStore;

    fn schema() -> Schema {
        Schema::new(
            SCHEMA_NAME,
            SchemaFlags::NONE,
            HashMap::from([
                ("host", SchemaAttributeType::String),
                ("user", SchemaAttributeType::String),
            ]),
        )
    }

    fn backend(e: gio::glib::Error) -> CredentialError {
        CredentialError::Backend(e.message().to_owned())
    }

    impl SecretServiceStore {
        /// True when a lookup with a dummy attribute set succeeds, meaning the
        /// Secret Service is reachable. Blocks.
        pub fn probe() -> bool {
            let attrs = HashMap::from([("host", "rdspan-probe"), ("user", "rdspan-probe")]);
            match libsecret::password_lookup_sync(Some(&schema()), attrs, gio::Cancellable::NONE) {
                Ok(_) => true,
                Err(e) => {
                    tracing::debug!("Secret Service not reachable: {}", e.message());
                    false
                }
            }
        }
    }

    impl CredentialStore for SecretServiceStore {
        fn get(&self, host: &str, user: &str) -> Result<Option<String>, CredentialError> {
            let attrs = HashMap::from([("host", host), ("user", user)]);
            libsecret::password_lookup_sync(Some(&schema()), attrs, gio::Cancellable::NONE)
                .map(|o| o.map(|s| s.to_string()))
                .map_err(backend)
        }

        fn set(&self, host: &str, user: &str, password: &str) -> Result<(), CredentialError> {
            let attrs = HashMap::from([("host", host), ("user", user)]);
            let label = format!("RDSpan: {user}@{host}");
            libsecret::password_store_sync(
                Some(&schema()),
                attrs,
                Some(libsecret::COLLECTION_DEFAULT),
                &label,
                password,
                gio::Cancellable::NONE,
            )
            .map_err(backend)
        }

        fn delete(&self, host: &str, user: &str) -> Result<(), CredentialError> {
            let attrs = HashMap::from([("host", host), ("user", user)]);
            libsecret::password_clear_sync(Some(&schema()), attrs, gio::Cancellable::NONE)
                .map_err(backend)
        }

        fn kind(&self) -> StoreKind {
            StoreKind::SecretService
        }
    }
}

#[cfg(all(feature = "keyring", target_os = "linux"))]
pub use secret_service::SecretServiceStore;

/// Store used when there is no Secret Service and no config directory.
struct UnavailableStore;

impl CredentialStore for UnavailableStore {
    fn get(&self, _: &str, _: &str) -> Result<Option<String>, CredentialError> {
        Ok(None)
    }
    fn set(&self, _: &str, _: &str, _: &str) -> Result<(), CredentialError> {
        Err(CredentialError::Unavailable)
    }
    fn delete(&self, _: &str, _: &str) -> Result<(), CredentialError> {
        Ok(())
    }
    fn kind(&self) -> StoreKind {
        StoreKind::Unavailable
    }
}

/// Chooses the backend once per process: with feature `keyring` the Secret Service if a
/// probe lookup succeeds (the first call blocks briefly), otherwise the `0600` file
/// store. The probe result is cached in a `OnceLock`, so later calls neither block nor
/// change their mind; there is no per-call silent downgrade. Check
/// [`CredentialStore::kind`] to tell the user.
pub fn default_store() -> Box<dyn CredentialStore> {
    static USE_SECRET_SERVICE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    #[cfg(all(feature = "keyring", target_os = "linux"))]
    if *USE_SECRET_SERVICE.get_or_init(SecretServiceStore::probe) {
        return Box::new(SecretServiceStore);
    }
    #[cfg(not(all(feature = "keyring", target_os = "linux")))]
    let _ = &USE_SECRET_SERVICE;
    match FileCredentialStore::at_default_path() {
        Some(f) => Box::new(f),
        None => Box::new(UnavailableStore),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn temp_path(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rdspan-cred-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir.join("cfg").join("credentials.json")
    }

    fn cleanup(p: &Path) {
        fs::remove_dir_all(p.parent().unwrap().parent().unwrap()).ok();
    }

    #[test]
    fn file_store_set_get_delete() {
        let path = temp_path("crud");
        let st = FileCredentialStore::new(&path);
        assert_eq!(st.kind(), StoreKind::File);
        assert_eq!(st.get("h", "u").unwrap(), None);
        st.set("h", "u", "secret").unwrap();
        st.set("h", "other", "x").unwrap();
        st.set("h2", "u", "y").unwrap();
        assert_eq!(st.get("h", "u").unwrap().as_deref(), Some("secret"));
        st.set("h", "u", "new").unwrap();
        assert_eq!(st.get("h", "u").unwrap().as_deref(), Some("new"));
        assert_eq!(st.get("h2", "u").unwrap().as_deref(), Some("y"));
        st.delete("h", "u").unwrap();
        assert_eq!(st.get("h", "u").unwrap(), None);
        assert_eq!(st.get("h", "other").unwrap().as_deref(), Some("x"));
        st.delete("h", "u").unwrap();
        cleanup(&path);
    }

    #[test]
    fn file_store_get_quarantines_corrupt_file_under_lock() {
        let path = temp_path("corruptget");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "not json").unwrap();
        let st = FileCredentialStore::new(&path);
        let _ = st.get("h", "u");
        st.set("h", "u", "p").unwrap();
        assert_eq!(st.get("h", "u").unwrap().as_deref(), Some("p"));
        cleanup(&path);
    }

    #[cfg(unix)]
    #[test]
    fn file_store_permissions_and_obfuscation() {
        let path = temp_path("perm");
        let path = path
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("rdspan")
            .join("credentials.json");
        // Pre-existing `rdspan` directory with loose permissions must be tightened.
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::set_permissions(path.parent().unwrap(), fs::Permissions::from_mode(0o755)).unwrap();
        // A stale tmp file must not break saving.
        let stale = path.with_file_name(format!("credentials.json.tmp.{}.0", std::process::id()));
        fs::write(&stale, "stale").unwrap();
        let st = FileCredentialStore::new(&path);
        st.set("host", "user", "hunter2").unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("hunter2"));
        assert!(text.contains(&B64.encode("hunter2")));
        // Unique temp names never collide with (or follow) a leftover.
        assert_eq!(fs::read_to_string(&stale).unwrap(), "stale");
        cleanup(&path);
    }

    #[test]
    fn corrupt_file_is_backed_up() {
        let path = temp_path("corrupt");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "not json").unwrap();
        let st = FileCredentialStore::new(&path);
        assert_eq!(st.get("h", "u").unwrap(), None);
        let backups = |dir: &Path| -> Vec<PathBuf> {
            fs::read_dir(dir)
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.to_string_lossy().contains(".corrupt."))
                .collect()
        };
        let found = backups(path.parent().unwrap());
        assert_eq!(found.len(), 1);
        assert_eq!(fs::read_to_string(&found[0]).unwrap(), "not json");
        // A second corrupt file in the same second keeps the first backup.
        fs::write(&path, "still bad").unwrap();
        assert_eq!(st.get("h", "u").unwrap(), None);
        let found = backups(path.parent().unwrap());
        assert_eq!(found.len(), 2);
        assert!(
            found
                .iter()
                .any(|p| fs::read_to_string(p).unwrap() == "not json")
        );
        st.set("h", "u", "p").unwrap();
        assert_eq!(st.get("h", "u").unwrap().as_deref(), Some("p"));
        fs::write(
            &path,
            r#"{"entries":[{"host":"h","user":"u","password_b64":"@@@"}]}"#,
        )
        .unwrap();
        assert!(matches!(st.get("h", "u"), Err(CredentialError::Corrupt)));
        cleanup(&path);
    }

    #[test]
    fn concurrent_saves_both_persist() {
        let path = temp_path("conc");
        for round in 0..20 {
            let st = FileCredentialStore::new(&path);
            let handles: Vec<_> = (0..2)
                .map(|i| {
                    let st = st.clone();
                    std::thread::spawn(move || {
                        st.set(&format!("h{round}"), &format!("u{i}"), "p").unwrap();
                    })
                })
                .collect();
            for h in handles {
                h.join().unwrap();
            }
            for i in 0..2 {
                assert!(
                    st.get(&format!("h{round}"), &format!("u{i}"))
                        .unwrap()
                        .is_some()
                );
            }
        }
        cleanup(&path);
    }

    #[test]
    fn unavailable_store_reports_its_kind() {
        assert_eq!(UnavailableStore.kind(), StoreKind::Unavailable);
    }

    #[test]
    fn credential_key_normalisation() {
        let mut s = ConnectionSettings::default();
        s.set_full_address("SRV.Example.COM", 3390);
        s.username = "Bob".into();
        assert_eq!(
            credential_key(&s),
            ("srv.example.com:3390".to_owned(), "Bob".to_owned())
        );
        s.set_full_address("2001:DB8::1", 3389);
        assert_eq!(credential_key(&s).0, "[2001:db8::1]:3389");
    }
}
