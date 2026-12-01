//! File clipboard helpers: `text/uri-list` handling, local file enumeration for offering
//! files to the server, and path construction for files downloaded from the server.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use ironrdp_cliprdr::pdu::{ClipboardFileAttributes, FileDescriptor};

/// Maximum number of entries (files and directories) offered or accepted per transfer.
pub const MAX_ENTRIES: usize = 10_000;
/// Maximum total size accepted from the server per paste: 2 GiB (files stream to disk,
/// so memory use does not depend on it).
pub const MAX_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Maximum directory nesting walked when offering a local folder.
const MAX_DEPTH: usize = 32;

/// One local file or directory offered to the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalFile {
    /// Absolute path on disk.
    pub path: PathBuf,
    /// Parent directories inside the copied collection (empty for top-level entries).
    pub rel_dir: Vec<String>,
    /// File or directory name.
    pub name: String,
    /// Size in bytes (0 for directories).
    pub size: u64,
    /// Whether this is a directory.
    pub is_dir: bool,
    /// Last write time as a Windows FILETIME.
    pub filetime: u64,
}

/// The enumerated tree offered to the server plus the roots reads are confined to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalList {
    /// Entries in server index order.
    pub files: Vec<LocalFile>,
    /// Canonical top-level paths; a file is only served when it resolves below one of them.
    pub roots: Vec<PathBuf>,
    /// The tree was cut at [`MAX_ENTRIES`] or the depth limit.
    pub truncated: bool,
}

impl LocalList {
    /// Whether `path` (after resolving symlinks) lies inside a copied root.
    pub fn allows(&self, path: &Path) -> bool {
        fs::canonicalize(path).is_ok_and(|p| self.roots.iter().any(|r| p.starts_with(r)))
    }
}

fn filetime(t: SystemTime) -> u64 {
    const EPOCH_DIFF_SECS: u64 = 11_644_473_600;
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| {
            d.as_secs()
                .saturating_add(EPOCH_DIFF_SECS)
                .saturating_mul(10_000_000)
                .saturating_add(u64::from(d.subsec_nanos() / 100))
        })
        .unwrap_or(0)
}

/// Add `path` unless it is a symlink (or unreadable). Returns whether it is a directory.
fn push_entry(out: &mut Vec<LocalFile>, path: &Path, rel_dir: &[String]) -> Option<bool> {
    let md = fs::symlink_metadata(path).ok()?;
    if md.file_type().is_symlink() {
        return None;
    }
    let name = path.file_name()?.to_string_lossy().into_owned();
    out.push(LocalFile {
        path: path.to_path_buf(),
        rel_dir: rel_dir.to_vec(),
        name,
        size: if md.is_dir() { 0 } else { md.len() },
        is_dir: md.is_dir(),
        filetime: md.modified().map(filetime).unwrap_or(0),
    });
    Some(md.is_dir())
}

fn walk(dir: &Path, rel: &mut Vec<String>, list: &mut LocalList, depth: usize) {
    if depth > MAX_DEPTH {
        list.truncated = true;
        return;
    }
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) => {
            // The offered tree is incomplete: say so instead of silently dropping it.
            tracing::warn!("clipboard: cannot read directory {}: {e}", dir.display());
            list.truncated = true;
            return;
        }
    };
    let mut children: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
    children.sort();
    for child in children {
        if list.files.len() >= MAX_ENTRIES {
            list.truncated = true;
            return;
        }
        let is_dir = push_entry(&mut list.files, &child, rel);
        if let (Some(true), Some(n)) = (is_dir, child.file_name()) {
            rel.push(n.to_string_lossy().into_owned());
            walk(&child, rel, list, depth + 1);
            rel.pop();
        }
    }
}

/// Enumerate `paths` (files and, recursively, directories) in the order the server will
/// index them. Symlinks (files and directories) and missing paths are skipped; at most
/// [`MAX_ENTRIES`] entries are returned (`truncated` is set when the tree was cut).
pub fn expand_local_paths(paths: &[PathBuf]) -> LocalList {
    let mut list = LocalList::default();
    for p in paths {
        if list.files.len() >= MAX_ENTRIES {
            list.truncated = true;
            break;
        }
        let is_dir = push_entry(&mut list.files, p, &[]);
        if is_dir.is_none() {
            continue;
        }
        if let Ok(root) = fs::canonicalize(p) {
            list.roots.push(root);
        }
        if let (Some(true), Some(n)) = (is_dir, p.file_name()) {
            let mut rel = vec![n.to_string_lossy().into_owned()];
            walk(p, &mut rel, &mut list, 0);
        }
    }
    list
}

/// Replace characters Windows forbids in names.
pub fn wire_name(s: &str) -> String {
    s.chars()
        .map(|c| {
            if matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect()
}

/// `name` with ` (n)` before the extension (appended for directories).
fn wire_suffixed(name: &str, n: u32, is_dir: bool) -> String {
    match name.rfind('.').filter(|i| *i > 0 && !is_dir) {
        Some(i) => format!("{} ({n}){}", &name[..i], &name[i..]),
        None => format!("{name} ({n})"),
    }
}

/// Build the wire descriptors (`\` separated relative paths, FILETIME, sizes). Names that
/// collide after [`wire_name`] (or only differ in case, as Windows compares them) get a
/// numeric suffix, so every entry of one transfer has a distinct path.
pub fn descriptors(files: &[LocalFile]) -> Vec<FileDescriptor> {
    use std::collections::{HashMap, HashSet};
    let key = |parts: &[String]| parts.join("\0");
    // Wire path components of every directory seen so far, by its original path. A
    // directory is always listed before its children.
    let mut dirs: HashMap<String, Vec<String>> = HashMap::new();
    let mut used: HashSet<String> = HashSet::new();
    files
        .iter()
        .map(|f| {
            let parent: Vec<String> = if f.rel_dir.is_empty() {
                Vec::new()
            } else {
                dirs.get(&key(&f.rel_dir))
                    .cloned()
                    .unwrap_or_else(|| f.rel_dir.iter().map(|c| wire_name(c)).collect())
            };
            let base = wire_name(&f.name);
            let mut name = base.clone();
            let mut n = 1;
            while !used.insert(format!("{}\\{}", parent.join("\\"), name).to_lowercase()) {
                n += 1;
                name = wire_suffixed(&base, n, f.is_dir);
            }
            if f.is_dir {
                let mut orig = f.rel_dir.clone();
                orig.push(f.name.clone());
                let mut wire = parent.clone();
                wire.push(name.clone());
                dirs.insert(key(&orig), wire);
            }
            let mut d = FileDescriptor::new(name)
                .with_last_write_time(f.filetime)
                .with_attributes(if f.is_dir {
                    ClipboardFileAttributes::DIRECTORY
                } else {
                    ClipboardFileAttributes::ARCHIVE
                });
            if !f.is_dir {
                d = d.with_file_size(f.size);
            }
            if !parent.is_empty() {
                d = d.with_relative_path(parent.join("\\"));
            }
            d
        })
        .collect()
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// `file://` URI for an absolute path (percent-encoded).
pub fn path_to_uri(path: &Path) -> String {
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    };
    // Windows: `C:\a b` becomes `/C:/a b` (`file:///C:/a%20b`).
    #[cfg(not(unix))]
    let bytes = {
        let p = path.to_string_lossy().replace('\\', "/");
        let p = if p.starts_with('/') {
            p
        } else {
            format!("/{p}")
        };
        p.into_bytes()
    };
    let mut s = String::from("file://");
    for &b in &bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            s.push(char::from(b));
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

/// Absolute path of a `file://` URI (`localhost` host allowed); `None` for other schemes.
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    if !rest.starts_with('/') {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let h = hex(*bytes.get(i + 1)?)?;
            let l = hex(*bytes.get(i + 2)?)?;
            out.push(h << 4 | l);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(PathBuf::from(std::ffi::OsString::from_vec(out)))
    }
    #[cfg(not(unix))]
    {
        // `/C:/a` -> `C:/a`.
        let s = String::from_utf8_lossy(&out).into_owned();
        let b = s.as_bytes();
        let s = if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
            s[1..].to_owned()
        } else {
            s
        };
        Some(PathBuf::from(s))
    }
}

/// Parse a `text/uri-list` payload (comments and non-file URIs ignored).
pub fn parse_uri_list(text: &str) -> Vec<PathBuf> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(uri_to_path)
        .collect()
}

/// Make a `text/uri-list` payload (CRLF terminated lines).
pub fn make_uri_list(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| format!("{}\r\n", path_to_uri(p)))
        .collect()
}

/// Safe single path component: no separators, not `.`/`..`, not empty.
pub fn safe_component(c: &str) -> Option<String> {
    let c: String = c
        .chars()
        .map(|ch| if ch == '/' || ch == '\0' { '_' } else { ch })
        .collect();
    if c.is_empty() || c == "." || c == ".." {
        None
    } else {
        Some(c)
    }
}

/// `path` with ` (n)` inserted before the extension.
fn suffixed(path: &Path, n: u32) -> PathBuf {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = match path.extension() {
        Some(e) => format!("{stem} ({n}).{}", e.to_string_lossy()),
        None => format!("{stem} ({n})"),
    };
    path.with_file_name(name)
}

/// Create a new file at `path`, or at ` (2)`, ` (3)`... when the name is taken (in `used`
/// or on disk). Mode 0600. Returns the file and the path actually used.
pub fn create_unique(
    path: &Path,
    used: &mut std::collections::HashSet<PathBuf>,
) -> std::io::Result<(fs::File, PathBuf)> {
    for n in 1..10_000u32 {
        let cand = if n == 1 {
            path.to_path_buf()
        } else {
            suffixed(path, n)
        };
        if used.contains(&cand) {
            continue;
        }
        match crate::fsutil::private_new_file().open(&cand) {
            Ok(f) => {
                used.insert(cand.clone());
                return Ok((f, cand));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("too many name collisions"))
}

/// Destination of a remote file below `root`: `relative_path` (split at `\`) plus name,
/// every component sanitized so the result cannot escape `root`.
pub fn dest_path(root: &Path, rel: Option<&str>, name: &str) -> Option<PathBuf> {
    let mut p = root.to_path_buf();
    if let Some(rel) = rel {
        for part in rel.split(['\\', '/']) {
            if part.is_empty() {
                continue;
            }
            p.push(safe_component(part)?);
        }
    }
    p.push(safe_component(name)?);
    Some(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_round_trip() {
        let p = PathBuf::from("/tmp/a b/ü#%.txt");
        let u = path_to_uri(&p);
        assert_eq!(u, "file:///tmp/a%20b/%C3%BC%23%25.txt");
        assert_eq!(uri_to_path(&u), Some(p));
        assert_eq!(uri_to_path("http://x/y"), None);
        assert_eq!(uri_to_path("file://localhost/a%2"), None);
        assert_eq!(uri_to_path("file://localhost/a"), Some(PathBuf::from("/a")));
    }

    #[test]
    fn colliding_wire_names_get_suffixes() {
        let f = |rel: &[&str], name: &str, is_dir: bool| LocalFile {
            path: PathBuf::from("/x").join(name),
            rel_dir: rel.iter().map(|s| (*s).to_owned()).collect(),
            name: name.to_owned(),
            size: 1,
            is_dir,
            filetime: 0,
        };
        let files = vec![
            f(&[], "a:b.txt", false),
            f(&[], "a_b.txt", false),
            f(&[], "A_B.TXT", false),
            f(&[], "d:x", true),
            f(&["d:x"], "f", false),
            f(&[], "d_x", true),
            f(&["d_x"], "f", false),
        ];
        let d = descriptors(&files);
        let path = |i: usize| {
            let rel = d[i].relative_path.clone().unwrap_or_default();
            format!("{rel}\\{}", d[i].name)
        };
        assert_eq!(d[0].name, "a_b.txt");
        assert_eq!(d[1].name, "a_b (2).txt");
        assert_eq!(d[2].name, "A_B (3).TXT");
        assert_eq!(path(3), "\\d_x");
        assert_eq!(path(5), "\\d_x (2)");
        // Children follow their renamed parent and stay distinct.
        assert_eq!(path(4), "d_x\\f");
        assert_eq!(path(6), "d_x (2)\\f");
    }

    #[test]
    fn unreadable_subdirectory_marks_truncated() {
        let mut list = LocalList::default();
        walk(
            Path::new("/nonexistent-rdspan-dir"),
            &mut Vec::new(),
            &mut list,
            0,
        );
        assert!(list.truncated);
    }

    #[test]
    fn uri_list_parsing() {
        let l = "# c\r\nfile:///a/b\r\n\r\nhttp://x\r\nfile:///c%20d\n";
        let v = parse_uri_list(l);
        assert_eq!(v, vec![PathBuf::from("/a/b"), PathBuf::from("/c d")]);
        assert_eq!(make_uri_list(&v), "file:///a/b\r\nfile:///c%20d\r\n");
    }

    #[test]
    fn collisions_get_suffix() {
        let base = std::env::temp_dir().join(format!("rdspan-clip-coll-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let mut used = std::collections::HashSet::new();
        let p = base.join("a.txt");
        let (_, p1) = create_unique(&p, &mut used).unwrap();
        let (_, p2) = create_unique(&p, &mut used).unwrap();
        let (_, p3) = create_unique(&base.join("noext"), &mut used).unwrap();
        let (_, p4) = create_unique(&base.join("noext"), &mut used).unwrap();
        assert_eq!(p1, p);
        assert_eq!(p2, base.join("a (2).txt"));
        assert_eq!(p3, base.join("noext"));
        assert_eq!(p4, base.join("noext (2)"));
        assert_eq!(dest_path(&base, Some("\\"), " x "), Some(base.join(" x ")));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn dest_path_cannot_escape() {
        let root = Path::new("/r");
        assert_eq!(
            dest_path(root, Some("d\\sub"), "f.txt"),
            Some(PathBuf::from("/r/d/sub/f.txt"))
        );
        assert_eq!(dest_path(root, Some("..\\x"), "f"), None);
        assert_eq!(dest_path(root, None, ".."), None);
        assert_eq!(dest_path(root, None, "a/b"), Some(PathBuf::from("/r/a_b")));
    }

    #[cfg(unix)]
    #[test]
    fn local_files_to_descriptors() {
        let base = std::env::temp_dir().join(format!("rdspan-clip-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("dir/sub")).unwrap();
        fs::write(base.join("dir/a.txt"), b"hello").unwrap();
        fs::write(base.join("dir/sub/b.bin"), b"").unwrap();
        fs::write(base.join("top.txt"), b"abc").unwrap();
        let outside = std::env::temp_dir().join(format!("rdspan-clip-out-{}", std::process::id()));
        fs::write(&outside, b"secret").unwrap();
        std::os::unix::fs::symlink(&outside, base.join("dir/link.txt")).unwrap();
        std::os::unix::fs::symlink(&outside, base.join("toplink")).unwrap();
        let list = expand_local_paths(&[
            base.join("dir"),
            base.join("top.txt"),
            base.join("missing"),
            base.join("toplink"),
        ]);
        assert!(!list.truncated);
        assert_eq!(list.roots.len(), 2);
        assert!(list.allows(&base.join("dir/a.txt")));
        assert!(!list.allows(&outside), "outside file must not be served");
        assert!(
            !list.allows(&base.join("dir/link.txt")),
            "symlink to outside rejected"
        );
        let _ = fs::remove_file(&outside);
        let files = list.files;
        let names: Vec<(String, String, bool, u64)> = files
            .iter()
            .map(|f| (f.rel_dir.join("\\"), f.name.clone(), f.is_dir, f.size))
            .collect();
        assert_eq!(
            names,
            vec![
                ("".into(), "dir".into(), true, 0),
                ("dir".into(), "a.txt".into(), false, 5),
                ("dir".into(), "sub".into(), true, 0),
                ("dir\\sub".into(), "b.bin".into(), false, 0),
                ("".into(), "top.txt".into(), false, 3),
            ]
        );
        let d = descriptors(&files);
        assert_eq!(d.len(), 5);
        assert_eq!(d[1].relative_path.as_deref(), Some("dir"));
        assert_eq!(d[1].file_size, Some(5));
        assert_eq!(d[3].relative_path.as_deref(), Some("dir\\sub"));
        assert!(
            d[0].attributes
                .unwrap()
                .contains(ClipboardFileAttributes::DIRECTORY)
        );
        assert!(d[4].relative_path.is_none());
        assert!(d[4].last_write_time.unwrap() > 116_444_736_000_000_000);
        let _ = fs::remove_dir_all(&base);
    }
}
