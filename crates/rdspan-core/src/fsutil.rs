//! Small filesystem helpers whose permission handling differs between Unix and Windows.
//! On Windows the per-user profile ACLs already restrict access, so the mode arguments
//! are simply not applied.

use std::fs;
use std::path::Path;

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
