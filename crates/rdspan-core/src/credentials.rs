//! Saved credentials: the Secret Service through libsecret when the `keyring`
//! feature is on and the service answers, otherwise a `0600` JSON file.
//!
//! # Security warning
//!
//! [`FileCredentialStore`] only **base64-encodes** passwords. That is
//! obfuscation, not encryption: anyone who can read the file can recover the
//! password. It exists so the app still works on systems without a Secret
//! Service (minimal desktops, containers). The file is created with mode
//! `0600` in a `0700` directory and a `tracing::warn!` is logged on each save.
//!
//! # libsecret binding note
//!
//! The safe `libsecret` crate API needs the `gio` crate to name a
//! `Cancellable`, which `rdspan-core` does not depend on. The Secret Service
//! backend therefore calls the variadic C entry points from `libsecret::ffi`
//! directly (a small, self-contained `unsafe` block).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Secret Service schema name.
pub const SCHEMA_NAME: &str = "io.github.agsq11.rdspan";

/// Errors from credential storage.
#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    /// File system error.
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    /// The credentials file could not be parsed or written.
    #[error("credential file format error: {0}")]
    Format(#[from] serde_json::Error),
    /// The stored value is not valid base64 / UTF-8.
    #[error("corrupt stored credential")]
    Corrupt,
    /// The Secret Service rejected the request.
    #[error("secret service error: {0}")]
    Backend(String),
    /// No storage location is available (no config directory).
    #[error("no credential storage location available")]
    Unavailable,
    /// Host, user or password contains a NUL byte.
    #[error("invalid input: contains NUL byte")]
    InvalidInput,
}

/// Storage for saved passwords keyed by host and user.
pub trait CredentialStore: Send + Sync {
    /// Returns the saved password for `host`/`user`, if any.
    fn get(&self, host: &str, user: &str) -> Result<Option<String>, CredentialError>;
    /// Saves (or replaces) the password for `host`/`user`.
    fn set(&self, host: &str, user: &str, password: &str) -> Result<(), CredentialError>;
    /// Removes the saved password for `host`/`user`; succeeds when none exists.
    fn delete(&self, host: &str, user: &str) -> Result<(), CredentialError>;
}

// ---------------------------------------------------------------------------
// base64 (std only)
// ---------------------------------------------------------------------------

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn b64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn b64_decode(text: &str) -> Option<Vec<u8>> {
    let bytes: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let val = |c: u8| B64.iter().position(|&x| x == c).map(|p| p as u32);
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks(4) {
        let pad = chunk.iter().rev().take_while(|&&c| c == b'=').count();
        if pad > 2 {
            return None;
        }
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            let v = if i >= 4 - pad { 0 } else { val(c)? };
            n = (n << 6) | v;
        }
        out.push((n >> 16) as u8);
        if pad < 2 {
            out.push((n >> 8) as u8);
        }
        if pad < 1 {
            out.push(n as u8);
        }
    }
    Some(out)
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

    fn read(&self) -> Result<FileData, CredentialError> {
        match fs::read(&self.path) {
            Ok(bytes) if bytes.iter().all(u8::is_ascii_whitespace) => Ok(FileData::default()),
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(FileData::default()),
            Err(e) => Err(e.into()),
        }
    }

    fn write(&self, data: &FileData) -> Result<(), CredentialError> {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
        if let Some(dir) = self.path.parent().filter(|d| !d.as_os_str().is_empty()) {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        let json = serde_json::to_vec_pretty(data)?;
        {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(&json)?;
            f.sync_all()?;
        }
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

impl CredentialStore for FileCredentialStore {
    fn get(&self, host: &str, user: &str) -> Result<Option<String>, CredentialError> {
        let data = self.read()?;
        match data
            .entries
            .iter()
            .find(|e| e.host == host && e.user == user)
        {
            None => Ok(None),
            Some(e) => {
                let raw = b64_decode(&e.password_b64).ok_or(CredentialError::Corrupt)?;
                String::from_utf8(raw)
                    .map(Some)
                    .map_err(|_| CredentialError::Corrupt)
            }
        }
    }

    fn set(&self, host: &str, user: &str, password: &str) -> Result<(), CredentialError> {
        tracing::warn!(
            "saving password to {} (base64 obfuscation only, NOT encrypted); \
             install a Secret Service (gnome-keyring, KWallet) for real protection",
            self.path.display()
        );
        let mut data = self.read()?;
        data.entries.retain(|e| !(e.host == host && e.user == user));
        data.entries.push(FileEntry {
            host: host.to_owned(),
            user: user.to_owned(),
            password_b64: b64_encode(password.as_bytes()),
        });
        self.write(&data)
    }

    fn delete(&self, host: &str, user: &str) -> Result<(), CredentialError> {
        let mut data = self.read()?;
        let before = data.entries.len();
        data.entries.retain(|e| !(e.host == host && e.user == user));
        if data.entries.len() != before {
            self.write(&data)?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Secret Service (libsecret)
// ---------------------------------------------------------------------------

#[cfg(feature = "keyring")]
mod secret_service {
    use std::ffi::{CStr, CString, c_char};
    use std::ptr::{null, null_mut};

    use super::{CredentialError, CredentialStore, SCHEMA_NAME};

    /// Credential store backed by libsecret (Secret Service, e.g. gnome-keyring).
    ///
    /// Items use schema `io.github.agsq11.rdspan` with attributes `host` and
    /// `user` and the label `RDSpan: user@host`.
    #[derive(Debug, Default, Clone, Copy)]
    pub struct SecretServiceStore;

    struct SchemaHolder {
        _name: CString,
        _host: CString,
        _user: CString,
        schema: libsecret::ffi::SecretSchema,
    }

    impl SchemaHolder {
        fn new() -> Self {
            let name = CString::new(SCHEMA_NAME).unwrap_or_default();
            let host = CString::new("host").unwrap_or_default();
            let user = CString::new("user").unwrap_or_default();
            // SAFETY: SecretSchema is a plain C struct of integers and raw
            // pointers; all-zero is a valid (empty) value. Attribute slot 2
            // stays zeroed, which is the NULL terminator libsecret expects.
            let mut schema: libsecret::ffi::SecretSchema = unsafe { std::mem::zeroed() };
            schema.name = name.as_ptr();
            schema.flags = libsecret::ffi::SECRET_SCHEMA_NONE;
            schema.attributes[0].name = host.as_ptr();
            schema.attributes[0].type_ = libsecret::ffi::SECRET_SCHEMA_ATTRIBUTE_STRING;
            schema.attributes[1].name = user.as_ptr();
            schema.attributes[1].type_ = libsecret::ffi::SECRET_SCHEMA_ATTRIBUTE_STRING;
            Self {
                _name: name,
                _host: host,
                _user: user,
                schema,
            }
        }
    }

    fn cstr(s: &str) -> Result<CString, CredentialError> {
        CString::new(s).map_err(|_| CredentialError::InvalidInput)
    }

    impl CredentialStore for SecretServiceStore {
        fn get(&self, host: &str, user: &str) -> Result<Option<String>, CredentialError> {
            let (h, u) = (cstr(host)?, cstr(user)?);
            let holder = SchemaHolder::new();
            // SAFETY: all pointers are valid NUL-terminated strings that outlive
            // the call; the variadic list is name/value pairs ended by NULL;
            // cancellable and error may be NULL. The returned string is freed
            // with secret_password_free.
            let raw = unsafe {
                libsecret::ffi::secret_password_lookup_sync(
                    &holder.schema,
                    null_mut(),
                    null_mut(),
                    c"host".as_ptr(),
                    h.as_ptr(),
                    c"user".as_ptr(),
                    u.as_ptr(),
                    null::<c_char>(),
                )
            };
            if raw.is_null() {
                // Not found, or the service is unreachable (indistinguishable
                // without a GError); the caller falls back to the file store.
                return Ok(None);
            }
            // SAFETY: raw is a valid NUL-terminated string from libsecret.
            let out = unsafe { CStr::from_ptr(raw) }
                .to_string_lossy()
                .into_owned();
            // SAFETY: raw came from libsecret and is freed exactly once.
            unsafe { libsecret::ffi::secret_password_free(raw) };
            Ok(Some(out))
        }

        fn set(&self, host: &str, user: &str, password: &str) -> Result<(), CredentialError> {
            let (h, u, p) = (cstr(host)?, cstr(user)?, cstr(password)?);
            let label = cstr(&format!("RDSpan: {user}@{host}"))?;
            let holder = SchemaHolder::new();
            // SAFETY: see `get`; collection is the NUL-terminated default alias.
            let ok = unsafe {
                libsecret::ffi::secret_password_store_sync(
                    &holder.schema,
                    libsecret::ffi::SECRET_COLLECTION_DEFAULT
                        .as_ptr()
                        .cast::<c_char>(),
                    label.as_ptr(),
                    p.as_ptr(),
                    null_mut(),
                    null_mut(),
                    c"host".as_ptr(),
                    h.as_ptr(),
                    c"user".as_ptr(),
                    u.as_ptr(),
                    null::<c_char>(),
                )
            };
            if ok != 0 {
                Ok(())
            } else {
                Err(CredentialError::Backend(
                    "secret_password_store_sync failed".into(),
                ))
            }
        }

        fn delete(&self, host: &str, user: &str) -> Result<(), CredentialError> {
            let (h, u) = (cstr(host)?, cstr(user)?);
            let holder = SchemaHolder::new();
            // SAFETY: see `get`. The return value is FALSE both on error and
            // when nothing matched; deleting a missing item is success here.
            unsafe {
                libsecret::ffi::secret_password_clear_sync(
                    &holder.schema,
                    null_mut(),
                    null_mut(),
                    c"host".as_ptr(),
                    h.as_ptr(),
                    c"user".as_ptr(),
                    u.as_ptr(),
                    null::<c_char>(),
                );
            }
            Ok(())
        }
    }
}

#[cfg(feature = "keyring")]
pub use secret_service::SecretServiceStore;

/// Tries the Secret Service first and falls back to the file store when the
/// service is missing, locked away, or has no entry.
#[cfg(feature = "keyring")]
struct FallbackStore {
    primary: SecretServiceStore,
    file: Option<FileCredentialStore>,
}

#[cfg(feature = "keyring")]
impl CredentialStore for FallbackStore {
    fn get(&self, host: &str, user: &str) -> Result<Option<String>, CredentialError> {
        if let Some(p) = self.primary.get(host, user)? {
            return Ok(Some(p));
        }
        match &self.file {
            Some(f) => f.get(host, user),
            None => Ok(None),
        }
    }

    fn set(&self, host: &str, user: &str, password: &str) -> Result<(), CredentialError> {
        match self.primary.set(host, user, password) {
            Ok(()) => Ok(()),
            Err(CredentialError::InvalidInput) => Err(CredentialError::InvalidInput),
            Err(e) => {
                tracing::warn!("Secret Service unavailable ({e}); using file credential store");
                self.file
                    .as_ref()
                    .ok_or(CredentialError::Unavailable)?
                    .set(host, user, password)
            }
        }
    }

    fn delete(&self, host: &str, user: &str) -> Result<(), CredentialError> {
        self.primary.delete(host, user)?;
        if let Some(f) = &self.file {
            f.delete(host, user)?;
        }
        Ok(())
    }
}

/// Store used when no usable location exists: saving reports `Unavailable`.
#[cfg(not(feature = "keyring"))]
struct NullStore;

#[cfg(not(feature = "keyring"))]
impl CredentialStore for NullStore {
    fn get(&self, _: &str, _: &str) -> Result<Option<String>, CredentialError> {
        Ok(None)
    }
    fn set(&self, _: &str, _: &str, _: &str) -> Result<(), CredentialError> {
        Err(CredentialError::Unavailable)
    }
    fn delete(&self, _: &str, _: &str) -> Result<(), CredentialError> {
        Ok(())
    }
}

/// Returns the best available store: with feature `keyring` the Secret Service
/// with automatic fallback to the `0600` file store, otherwise the file store.
pub fn default_store() -> Box<dyn CredentialStore> {
    let file = FileCredentialStore::at_default_path();
    #[cfg(feature = "keyring")]
    {
        Box::new(FallbackStore {
            primary: SecretServiceStore,
            file,
        })
    }
    #[cfg(not(feature = "keyring"))]
    {
        match file {
            Some(f) => Box::new(f),
            None => Box::new(NullStore),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn temp_path(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rdspan-cred-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir.join("cfg").join("credentials.json")
    }

    #[test]
    fn base64_round_trip() {
        for s in ["", "a", "ab", "abc", "abcd", "pässwörd \u{1F512}", "x\0y"] {
            assert_eq!(b64_decode(&b64_encode(s.as_bytes())).unwrap(), s.as_bytes());
        }
        assert_eq!(b64_encode(b"hunter2"), "aHVudGVyMg==");
        assert!(b64_decode("a").is_none());
        assert!(b64_decode("!!!!").is_none());
    }

    #[test]
    fn file_store_set_get_delete() {
        let path = temp_path("crud");
        let st = FileCredentialStore::new(&path);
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
        fs::remove_dir_all(path.parent().unwrap().parent().unwrap()).ok();
    }

    #[test]
    fn file_store_permissions_and_obfuscation() {
        let path = temp_path("perm");
        let st = FileCredentialStore::new(&path);
        st.set("host", "user", "hunter2").unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dmode = fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dmode, 0o700);
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("hunter2"));
        assert!(text.contains(&b64_encode(b"hunter2")));
        fs::remove_dir_all(path.parent().unwrap().parent().unwrap()).ok();
    }

    #[test]
    fn file_store_corrupt_file_errors() {
        let path = temp_path("corrupt");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "not json").unwrap();
        let st = FileCredentialStore::new(&path);
        assert!(matches!(st.get("h", "u"), Err(CredentialError::Format(_))));
        fs::write(
            &path,
            r#"{"entries":[{"host":"h","user":"u","password_b64":"@@@"}]}"#,
        )
        .unwrap();
        assert!(matches!(st.get("h", "u"), Err(CredentialError::Corrupt)));
        fs::remove_dir_all(path.parent().unwrap().parent().unwrap()).ok();
    }
}
