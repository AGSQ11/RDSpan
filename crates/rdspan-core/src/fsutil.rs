//! Small filesystem helpers whose permission handling differs between Unix and Windows.
//! On Windows the per-user profile ACLs already restrict access, so the mode arguments
//! are simply not applied.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// Serialises read-modify-write cycles on the small per-user stores (credentials,
/// known hosts) within this process, across clones and separate instances.
pub(crate) static STORE_LOCK: Mutex<()> = Mutex::new(());

/// Lock [`STORE_LOCK`]; a poisoned lock is still usable (the guarded data is `()`).
pub(crate) fn lock_stores() -> std::sync::MutexGuard<'static, ()> {
    STORE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A temp path next to `path` that is unique per process and call: `<name>.tmp.<pid>.<n>`.
pub(crate) fn unique_tmp_path(path: &Path) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(format!(
        ".tmp.{}.{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    path.with_file_name(name)
}

/// Atomically replace `path` with `bytes`: write a uniquely named temp file created with
/// `create_new` (never following a planted symlink), sync, then rename. `private` gives
/// the temp file (and so the result) mode `0600` on Unix.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8], private: bool) -> std::io::Result<()> {
    let tmp = unique_tmp_path(path);
    let result = (|| -> std::io::Result<()> {
        let mut f = if private {
            private_new_file()
        } else {
            let mut o = fs::OpenOptions::new();
            o.write(true).create_new(true);
            o
        }
        .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Options for creating a new private file: `write`, `create_new`, and mode `0600` on Unix.
pub(crate) fn private_new_file() -> fs::OpenOptions {
    let mut o = fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        o.mode(0o600);
    }
    o
}

/// Create `path` (and parents); mode `0700` on Unix, which is enforced on the final
/// component even if it already existed.
pub(crate) fn mkdir_private(path: &Path) -> std::io::Result<()> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        b.mode(0o700);
    }
    b.create(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}
