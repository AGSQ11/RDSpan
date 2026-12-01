//! Drive and printer redirection over the RDPDR static channel ("Local devices and
//! resources" in mstsc).
//!
//! # Design
//!
//! * [`resolve_drives`] turns [`RedirectDrives`] into a list of host folders: `*` is
//!   every real mount from `/proc/self/mountinfo` plus the home directory, an explicit
//!   list is exactly those folders (the `DynamicDrives` token is ignored there).
//! * [`DispatchBackend`] implements [`RdpdrBackend`] and owns one
//!   [`NixRdpdrBackend`] per drive (the native backend resolves every request against a
//!   single root and ignores the device id), routing each IRP by its device id. Printers
//!   are routed the same way, one native backend per CUPS queue.
//! * Hot-plug (`*`, `DynamicDrives`): a std thread watches `/proc/self/mounts` (pollable,
//!   `POLLPRI | POLLERR` fires on every mount-table change; a 2 s timeout makes it a
//!   poller as well) and announces / removes mounts under `/media`, `/run/media` and
//!   `/mnt` with [`Rdpdr::add_dynamic_drive`] / [`Rdpdr::remove_drive`] through
//!   [`InternalCommand::WithStage`].
//! * Printers: `lpstat -e` / `lpstat -d` ([`cups_printers`]); without a reachable cupsd
//!   nothing is redirected. Jobs are PostScript handed to `lp -d <queue>` by the native
//!   backend (the server renders with the "MS Publisher Imagesetter" PostScript driver);
//!   there is no other driver mapping and no raw (`smart_raw_printers`) passthrough.
//!
//! # Path confinement
//!
//! Confinement is done by the native backend: every server path is split into components
//! and opened one at a time with `openat2` (`RESOLVE_NO_SYMLINKS | RESOLVE_NO_XDEV`) or
//! `O_NOFOLLOW` relative to a directory fd, `..` and absolute components are refused, and
//! the open-file table is bounded to `min(1024, RLIMIT_NOFILE / 4)`. Decision: symbolic
//! links *inside* a share are **not followed** (stricter than FreeRDP, which follows
//! them) and mount points below a share are not crossed (so `*` shares each mount on its
//! own, and a bind mount below a share is invisible). The share root itself may be a
//! symlink (it is canonicalised when configured). Tests below check `..` and symlink
//! escapes against [`DispatchBackend`].
//!
//! * Smart cards (`redirect_smartcards`, feature `smartcard`): the device is announced with
//!   [`Rdpdr::with_smartcard`] when `pcscd` answers, and every `SCARD_IOCTL_*` goes to
//!   [`super::scard::ScardBackend`] (PC/SC); see that module. Without the feature the
//!   device is not announced and a one-time notice is logged.
//!
//! * Serial ports (`redirect_comports`): discovered in [`prepare`] by
//!   [`super::serial::discover`] and announced with [`Rdpdr::with_port`] at ids from
//!   [`SERIAL_ID_BASE`]; every port IRP goes to [`super::serial::SerialBackend`]
//!   (MS-RDPESP; see that module). Parallel ports are not provided.
//!
//! Not provided: parallel ports and USB (see `docs/ARCHITECTURE.md`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ironrdp_core::impl_as_any;
use ironrdp_pdu::PduResult;
use ironrdp_rdpdr::pdu::RdpdrPdu;
use ironrdp_rdpdr::pdu::efs::{
    DEFAULT_PRINTER_DRIVER_NAME, DeviceControlRequest, DeviceFlushBuffersResponse, DeviceIoRequest,
    DeviceIoResponse, FileInformationClassLevel, NtStatus, PrinterIoRequest,
    ServerDeviceAnnounceResponse, ServerDriveIoRequest,
};
use ironrdp_rdpdr::pdu::esc::{ScardCall, ScardIoCtlCode};
use ironrdp_rdpdr::pdu::esp::PortIoRequest;
use ironrdp_rdpdr::{Rdpdr, RdpdrBackend, RdpdrPort, RdpdrPortKind, RdpdrPrinter};
use ironrdp_rdpdr_native::backend::NixRdpdrBackend;
use ironrdp_rdpdr_native::printer::PrintTarget;
use ironrdp_svc::{SvcMessage, SvcProcessorMessages};
use tracing::{debug, info, warn};

use super::channels::{EngineContext, InternalCommand, SessionInput};
use super::config::client_name;
use crate::settings::RedirectDrives;

/// Longest drive name we announce (it travels as Unicode in the device data; the
/// 7-character DOS name is derived from it by the PDU layer).
const MAX_DRIVE_NAME: usize = 32;
/// First device id handed to printers; drives count up from 1 and never reach it.
const PRINTER_ID_BASE: u32 = 0x0001_0000;
/// First device id handed to serial ports (above printers and the smart card).
const SERIAL_ID_BASE: u32 = 0x0003_0000;
/// Poll period of the mount watcher when `/proc/self/mounts` is not pollable.
const WATCH_PERIOD: Duration = Duration::from_secs(2);
/// Upper bound for one `lpstat` call.
const LPSTAT_TIMEOUT: Duration = Duration::from_secs(4);
/// Overall deadline of [`prepare`] (drive resolution, CUPS, PC/SC probe, serial discovery).
const PREPARE_DEADLINE: Duration = Duration::from_secs(5);
/// Most drives announced at once (each share holds descriptors and server-side state).
const MAX_DRIVES: usize = 16;

// ---------------------------------------------------------------------------------
// Mount table
// ---------------------------------------------------------------------------------

/// One line of `/proc/self/mountinfo` (only the fields we use).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountEntry {
    /// `major:minor` of the backing device.
    pub dev: String,
    /// Root of the mount within its filesystem (`/` unless it is a bind mount or
    /// subvolume).
    pub root: String,
    /// Where it is mounted.
    pub mount_point: PathBuf,
    /// Filesystem type, e.g. `ext4`, `fuse.sshfs`.
    pub fstype: String,
}

/// Undo the octal escapes (`\040` for a space) of mountinfo path fields.
fn unescape_mount(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let oct = |k: usize| b.get(i + k).filter(|c| (b'0'..=b'7').contains(c));
        if b[i] == b'\\'
            && let (Some(a), Some(c), Some(d)) = (oct(1), oct(2), oct(3))
        {
            let v = (u32::from(a - b'0') << 6) | (u32::from(c - b'0') << 3) | u32::from(d - b'0');
            out.push(u8::try_from(v & 0xff).unwrap_or(b'?'));
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse the text of `/proc/self/mountinfo`; malformed lines are skipped.
pub fn parse_mountinfo(text: &str) -> Vec<MountEntry> {
    let mut out = Vec::new();
    for line in text.lines() {
        // id parent major:minor root mount-point opts [optional...] - fstype source super
        let mut it = line.split_whitespace();
        let (Some(_id), Some(_parent), Some(dev), Some(root), Some(mp)) =
            (it.next(), it.next(), it.next(), it.next(), it.next())
        else {
            continue;
        };
        let rest: Vec<&str> = it.collect();
        let Some(sep) = rest.iter().position(|f| *f == "-") else {
            continue;
        };
        let Some(fstype) = rest.get(sep + 1) else {
            continue;
        };
        out.push(MountEntry {
            dev: dev.to_owned(),
            root: unescape_mount(root),
            mount_point: PathBuf::from(unescape_mount(mp)),
            fstype: (*fstype).to_owned(),
        });
    }
    out
}

/// Filesystems that never hold user files.
const PSEUDO_FS: &[&str] = &[
    "proc",
    "sysfs",
    "cgroup",
    "cgroup2",
    "devtmpfs",
    "devpts",
    "overlay",
    "aufs",
    "nsfs",
    "securityfs",
    "debugfs",
    "tracefs",
    "configfs",
    "fusectl",
    "pstore",
    "bpf",
    "mqueue",
    "hugetlbfs",
    "autofs",
    "binfmt_misc",
    "rpc_pipefs",
    "efivarfs",
    "ramfs",
    "selinuxfs",
    "fuse.portal",
    "fuse.gvfsd-fuse",
    "fuse.lxcfs",
    "fuse.snapfuse",
    "binder",
];

/// Network filesystems: a hung server would stall every `stat` of the session, so `*`
/// and the hot-plug watcher leave them out (an explicit list may name one).
pub fn is_network_fs(fstype: &str) -> bool {
    fstype.starts_with("nfs")
        || matches!(
            fstype,
            "cifs"
                | "smb3"
                | "smbfs"
                | "fuse.sshfs"
                | "9p"
                | "ceph"
                | "fuse.ceph"
                | "glusterfs"
                | "fuse.glusterfs"
                | "afs"
                | "davfs"
                | "fuse.davfs"
        )
}

/// Mount points that are never offered (system internals).
const SKIP_PREFIXES: &[&str] = &[
    "/proc",
    "/sys",
    "/dev",
    "/snap",
    "/boot",
    "/var/lib/snapd",
    "/var/lib/docker",
    "/var/lib/containers",
    "/var/lib/kubelet",
];

/// Whether `p` is `prefix` or below it (component-wise).
fn under(p: &Path, prefix: &str) -> bool {
    p.starts_with(prefix)
}

/// Directories where removable media is mounted.
const REMOVABLE_ROOTS: &[&str] = &["/media", "/run/media", "/mnt"];

/// A mount strictly below one of [`REMOVABLE_ROOTS`] (the root directory itself is not
/// a drive).
pub fn is_removable_location(p: &Path) -> bool {
    REMOVABLE_ROOTS
        .iter()
        .any(|r| under(p, r) && p != Path::new(r))
}

/// Whether a mount is a "real" drive worth redirecting.
pub fn is_real_mount(m: &MountEntry) -> bool {
    let p = m.mount_point.as_path();
    if PSEUDO_FS.contains(&m.fstype.as_str()) || is_network_fs(&m.fstype) {
        return false;
    }
    // tmpfs only where desktops mount removable media.
    if m.fstype == "tmpfs" && !(under(p, "/media") || under(p, "/run/media")) {
        return false;
    }
    if m.fstype == "squashfs" && (under(p, "/snap") || under(p, "/var/lib/snapd")) {
        return false;
    }
    if under(p, "/run") && !under(p, "/run/media") {
        return false;
    }
    !SKIP_PREFIXES.iter().any(|s| under(p, s))
}

/// Real mounts, one per backing (device, root) pair (the shortest mount point wins, so
/// bind mounts of the same tree are not listed twice), sorted by mount point.
pub fn real_mounts(all: &[MountEntry]) -> Vec<MountEntry> {
    let mut best: HashMap<(String, String), MountEntry> = HashMap::new();
    for m in all.iter().filter(|m| is_real_mount(m)) {
        let key = (m.dev.clone(), m.root.clone());
        match best.get(&key) {
            Some(cur) if cur.mount_point.as_os_str().len() <= m.mount_point.as_os_str().len() => {}
            _ => {
                best.insert(key, m.clone());
            }
        }
    }
    let mut v: Vec<MountEntry> = best.into_values().collect();
    v.sort_by(|a, b| a.mount_point.cmp(&b.mount_point));
    v
}

fn read_mounts() -> Vec<MountEntry> {
    match std::fs::read_to_string("/proc/self/mountinfo") {
        Ok(t) => parse_mountinfo(&t),
        Err(e) => {
            warn!(error = %e, "cannot read /proc/self/mountinfo");
            Vec::new()
        }
    }
}

// ---------------------------------------------------------------------------------
// Names and registry
// ---------------------------------------------------------------------------------

/// Display name for a drive rooted at `path`: the last path component (`/` is `root`),
/// with characters Windows forbids in names replaced by `_`, at most
/// [`MAX_DRIVE_NAME`] characters; `drive` when nothing is left. `home` marks the user's
/// home directory, which is always called `home`.
pub fn drive_name_for(path: &Path, home: Option<&Path>) -> String {
    if home.is_some_and(|h| h == path) {
        return "home".to_owned();
    }
    let raw = path
        .file_name()
        .map_or_else(|| "root".to_owned(), |n| n.to_string_lossy().into_owned());
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .take(MAX_DRIVE_NAME)
        .collect();
    let cleaned = cleaned.trim().to_owned();
    if cleaned.is_empty() {
        "drive".to_owned()
    } else {
        cleaned
    }
}

/// The DOS name (`PreferredDosName`, at most 7 characters) the PDU layer derives from a
/// drive name: leading characters that are ASCII alphanumeric, space, `_`, `-` or `.`.
/// Lower-cased for comparison.
pub fn dos_prefix(name: &str) -> String {
    let mut out = String::new();
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, ' ' | '_' | '-' | '.') {
            out.push(ch.to_ascii_lowercase());
        } else {
            break;
        }
        if out.len() == 7 {
            break;
        }
    }
    if out.is_empty() {
        "drive".to_owned()
    } else {
        out
    }
}

/// Make `name` unique against `taken` (lower-cased full names), both as a whole
/// (case-insensitively, like Windows) and on its 7-character DOS prefix, by appending
/// `_2`, `_3`, ... inside the first 7 characters.
pub fn unique_name(name: &str, taken: &HashSet<String>) -> String {
    let taken_dos: HashSet<String> = taken.iter().map(|t| dos_prefix(t)).collect();
    if !taken.contains(&name.to_lowercase()) && !taken_dos.contains(&dos_prefix(name)) {
        return name.to_owned();
    }
    for n in 2u32.. {
        let suffix = format!("_{n}");
        let keep = 7usize.saturating_sub(suffix.len());
        let base: String = name.chars().take(keep).collect();
        let cand = format!("{base}{suffix}");
        if !taken.contains(&cand.to_lowercase()) && !taken_dos.contains(&dos_prefix(&cand)) {
            return cand;
        }
    }
    name.to_owned()
}

#[derive(Debug, Clone)]
struct DriveInfo {
    path: PathBuf,
    name: String,
}

impl DriveInfo {
    /// Removable mounts are reopened by path (the device can change); other shares are
    /// pinned by descriptor when activated.
    fn removable(&self) -> bool {
        is_removable_location(&self.path)
    }
}

/// Shared between the dispatcher and the mount watcher: id allocation and names.
#[derive(Debug)]
struct Registry {
    next_id: u32,
    drives: HashMap<u32, DriveInfo>,
}

impl Registry {
    fn new() -> Self {
        Self {
            next_id: 1,
            drives: HashMap::new(),
        }
    }

    /// Register `path`, returning its device id and unique announced name.
    fn alloc(&mut self, path: PathBuf, name: &str) -> Option<(u32, String)> {
        if self.next_id >= PRINTER_ID_BASE || self.drives.len() >= MAX_DRIVES {
            return None;
        }
        let taken: HashSet<String> = self
            .drives
            .values()
            .map(|d| d.name.to_lowercase())
            .collect();
        let name = unique_name(name, &taken);
        let id = self.next_id;
        self.next_id += 1;
        self.drives.insert(
            id,
            DriveInfo {
                path,
                name: name.clone(),
            },
        );
        Some((id, name))
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------------------------
// Drive list resolution
// ---------------------------------------------------------------------------------

/// What [`resolve_drives`] decided.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DrivePlan {
    /// Folders to announce at logon, with their preferred names.
    pub initial: Vec<(PathBuf, String)>,
    /// Watch for removable media being mounted later.
    pub hotplug: bool,
}

/// Home directory of the user running the client.
fn home_dir() -> Option<PathBuf> {
    dirs::home_dir().and_then(|h| h.canonicalize().ok())
}

/// Folders an explicit list may not share (a phishing `.rdp` file could name them)
/// unless `RDSPAN_ALLOW_ROOT_SHARE=1` is set and the entry is exactly that path.
const SENSITIVE_ROOTS: &[&str] = &["/", "/etc", "/proc", "/sys", "/dev", "/boot"];

/// Expand a leading `~` and canonicalise; `None` (with a log line) when it is not an
/// existing directory (this is where Windows-style `C:\` entries of an `.rdp` file fall
/// out) or is a system folder (see [`SENSITIVE_ROOTS`]). Warns when the folder lies on a
/// network filesystem.
fn resolve_folder(entry: &str, home: Option<&Path>, mounts: &[MountEntry]) -> Option<PathBuf> {
    let e = entry.trim();
    let expanded = match (e.strip_prefix("~/"), e, home) {
        (Some(rest), _, Some(h)) => h.join(rest),
        (None, "~", Some(h)) => h.to_path_buf(),
        _ => PathBuf::from(e),
    };
    let p = match expanded.canonicalize() {
        Ok(p) if p.is_dir() => p,
        Ok(_) => {
            warn!(entry = e, "drive entry is not a directory; not redirected");
            return None;
        }
        Err(err) => {
            warn!(entry = e, error = %err, "drive entry not usable; not redirected");
            return None;
        }
    };
    if SENSITIVE_ROOTS.iter().any(|r| p == Path::new(r)) {
        let exact = Path::new(e) == p;
        if !(exact && std::env::var("RDSPAN_ALLOW_ROOT_SHARE").as_deref() == Ok("1")) {
            warn!(
                entry = e,
                "refusing to share a system folder (set RDSPAN_ALLOW_ROOT_SHARE=1 and name it exactly to allow)"
            );
            return None;
        }
    }
    if let Some(m) = mounts
        .iter()
        .filter(|m| p.starts_with(&m.mount_point))
        .max_by_key(|m| m.mount_point.as_os_str().len())
        && is_network_fs(&m.fstype)
    {
        warn!(
            entry = e,
            fstype = %m.fstype,
            "shared folder is on a network filesystem; a hung mount can stall the session"
        );
    }
    Some(p)
}

/// Core of [`resolve_drives`] with the mount table and home directory injected (no
/// filesystem access besides canonicalising explicit list entries).
///
/// `*` is the home directory plus every real, non-network mount except `/` (sharing the
/// whole root filesystem is only possible with an explicit list entry and
/// `RDSPAN_ALLOW_ROOT_SHARE=1`).
pub fn plan_drives(
    setting: &RedirectDrives,
    mounts: &[MountEntry],
    home: Option<&Path>,
) -> DrivePlan {
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut hotplug = false;
    match setting {
        RedirectDrives::None => {}
        RedirectDrives::DynamicDrives => hotplug = true,
        RedirectDrives::All => {
            hotplug = true;
            if let Some(h) = home {
                paths.push(h.to_path_buf());
            }
            paths.extend(
                real_mounts(mounts)
                    .into_iter()
                    .map(|m| m.mount_point)
                    .filter(|p| p != Path::new("/")),
            );
        }
        RedirectDrives::List(list) => {
            for e in list {
                if e.eq_ignore_ascii_case("DynamicDrives") {
                    hotplug = true;
                } else if !e.trim().is_empty()
                    && let Some(p) = resolve_folder(e, home, mounts)
                {
                    paths.push(p);
                }
            }
        }
    }
    let mut seen = HashSet::new();
    let mut taken = HashSet::new();
    let mut initial = Vec::new();
    for p in paths {
        if !seen.insert(p.clone()) {
            continue;
        }
        let name = unique_name(&drive_name_for(&p, home), &taken);
        taken.insert(name.to_lowercase());
        initial.push((p, name));
    }
    DrivePlan { initial, hotplug }
}

// ---------------------------------------------------------------------------------
// Dispatching backend
// ---------------------------------------------------------------------------------

fn drive_io_device_id(req: &ServerDriveIoRequest) -> u32 {
    use ServerDriveIoRequest as R;
    match req {
        R::ServerCreateDriveRequest(r) => r.device_io_request.device_id,
        R::ServerDriveQueryInformationRequest(r) => r.device_io_request.device_id,
        R::DeviceCloseRequest(r) => r.device_io_request.device_id,
        R::ServerDriveQueryDirectoryRequest(r) => r.device_io_request.device_id,
        R::ServerDriveNotifyChangeDirectoryRequest(r) => r.device_io_request.device_id,
        R::ServerDriveQueryVolumeInformationRequest(r) => r.device_io_request.device_id,
        R::DeviceControlRequest(r) => r.header.device_id,
        R::DeviceReadRequest(r) => r.device_io_request.device_id,
        R::DeviceWriteRequest(r) => r.device_io_request.device_id,
        R::DeviceFlushBuffersRequest(r) => r.device_io_request.device_id,
        R::ServerDriveSetInformationRequest(r) => r.device_io_request.device_id,
        R::ServerDriveLockControlRequest(r) => r.device_io_request.device_id,
        R::ServerDriveQuerySecurityRequest(r) => r.device_io_request.device_id,
        R::ServerDriveSetSecurityRequest(r) => r.device_io_request.device_id,
    }
}

fn printer_io_device_id(req: &PrinterIoRequest) -> u32 {
    match req {
        PrinterIoRequest::Create(r) => r.device_io_request.device_id,
        PrinterIoRequest::Write(r) => r.device_io_request.device_id,
        PrinterIoRequest::Close(r) => r.device_io_request.device_id,
    }
}

/// Raise the soft `RLIMIT_NOFILE` to the hard limit, once per process, before the first
/// native backend computes its open-file cap from it.
fn raise_nofile_limit() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let mut lim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `lim` is a valid, writable rlimit.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut lim) } != 0 {
            warn!("getrlimit(RLIMIT_NOFILE) failed");
            return;
        }
        let before = lim.rlim_cur;
        // Cap at a sane value: some hosts report an effectively unlimited hard limit.
        let target = lim.rlim_max.min(1 << 20);
        if target > before {
            let new = libc::rlimit {
                rlim_cur: target,
                rlim_max: lim.rlim_max,
            };
            // SAFETY: `new` is a valid rlimit with cur <= max.
            let r = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const new) };
            info!(before, target, ok = r == 0, "raised RLIMIT_NOFILE");
        } else {
            debug!(before, "RLIMIT_NOFILE already at the hard limit");
        }
    });
}

/// Open `path` as a directory once and serve it through `/proc/self/fd/<n>`, so a later
/// swap of the path (rename, symlink, remount) cannot redirect the share.
fn pinned_drive_backend(path: &Path) -> Option<(NixRdpdrBackend, std::os::fd::OwnedFd)> {
    use std::os::fd::{AsRawFd as _, OwnedFd};
    use std::os::unix::fs::OpenOptionsExt as _;
    raise_nofile_limit();
    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| warn!(path = %path.display(), error = %e, "cannot open shared folder"))
        .ok()?;
    let fd = OwnedFd::from(dir);
    let base = format!("/proc/self/fd/{}", fd.as_raw_fd());
    Some((NixRdpdrBackend::new(base), fd))
}

/// Backend that resolves `path` on every request (removable mounts: the device behind
/// the path may change, and the watcher re-announces it).
fn path_drive_backend(path: &Path) -> Option<NixRdpdrBackend> {
    raise_nofile_limit();
    match path.to_str() {
        Some(s) => Some(NixRdpdrBackend::new(s.to_owned())),
        None => {
            warn!(path = %path.display(), "drive path is not valid UTF-8; not redirected");
            None
        }
    }
}

/// The native backend only answers directory queries in `FileBothDirectoryInformation`,
/// but xrdp (and Windows) also ask for `FileDirectoryInformation`,
/// `FileFullDirectoryInformation` and `FileNamesInformation`. Re-encode a successful
/// both-directory answer into the class the server asked for.
fn convert_dir_response(
    msgs: Vec<SvcMessage>,
    io: &DeviceIoRequest,
    want: FileInformationClassLevel,
) -> Vec<SvcMessage> {
    use ironrdp_core::ReadCursor;
    use ironrdp_rdpdr::pdu::efs::{
        ClientDriveQueryDirectoryResponse, FileDirectoryInformation, FileFullDirectoryInformation,
        FileInformationClass, FileNamesInformation,
    };
    msgs.into_iter()
        .map(|m| {
            let Ok(bytes) = m.encode_unframed_pdu() else {
                return m;
            };
            // RDPDR header (4) + DeviceId + CompletionId + IoStatus (12), then the body.
            let ok = bytes.get(12..16) == Some(&[0, 0, 0, 0]);
            let Some(body) = bytes.get(16..).filter(|_| ok) else {
                return m;
            };
            let mut cur = ReadCursor::new(body);
            let Ok(resp) = ClientDriveQueryDirectoryResponse::decode_for_class(
                FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION,
                DeviceIoResponse::new(io.clone(), NtStatus::SUCCESS),
                &mut cur,
            ) else {
                return m;
            };
            let Some(FileInformationClass::BothDirectory(b)) = resp.buffer else {
                return m;
            };
            let converted = if want == FileInformationClassLevel::FILE_DIRECTORY_INFORMATION {
                FileInformationClass::Directory(FileDirectoryInformation::new(
                    b.creation_time,
                    b.last_access_time,
                    b.last_write_time,
                    b.change_time,
                    b.end_of_file,
                    b.file_attributes,
                    b.file_name,
                ))
            } else if want == FileInformationClassLevel::FILE_FULL_DIRECTORY_INFORMATION {
                FileInformationClass::FullDirectory(FileFullDirectoryInformation::new(
                    b.creation_time,
                    b.last_access_time,
                    b.last_write_time,
                    b.change_time,
                    b.end_of_file,
                    b.file_attributes,
                    b.file_name,
                ))
            } else {
                FileInformationClass::Names(FileNamesInformation::new(b.file_name))
            };
            SvcMessage::from(RdpdrPdu::ClientDriveQueryDirectoryResponse(
                ClientDriveQueryDirectoryResponse {
                    device_io_reply: DeviceIoResponse::new(io.clone(), NtStatus::SUCCESS),
                    buffer: Some(converted),
                },
            ))
        })
        .collect()
}

/// [`RdpdrBackend`] that routes every IRP to the native backend of its device id.
#[derive(Debug)]
pub struct DispatchBackend {
    drives: HashMap<u32, NixRdpdrBackend>,
    /// Descriptors pinning the roots of non-removable shares (see [`pinned_drive_backend`]).
    roots: HashMap<u32, std::os::fd::OwnedFd>,
    printers: HashMap<u32, NixRdpdrBackend>,
    registry: Arc<Mutex<Registry>>,
    /// Set on drop so the mount watcher thread of this connection ends.
    stop: Arc<AtomicBool>,
    /// PC/SC backend of the redirected smart card device, when announced.
    #[cfg(feature = "smartcard")]
    scard: Option<super::scard::ScardBackend>,
    /// Serial port backend, when ports are announced.
    serial: Option<super::serial::SerialBackend>,
}

impl_as_any!(DispatchBackend);

impl DispatchBackend {
    fn new(registry: Arc<Mutex<Registry>>, stop: Arc<AtomicBool>) -> Self {
        Self {
            drives: HashMap::new(),
            roots: HashMap::new(),
            printers: HashMap::new(),
            registry,
            stop,
            #[cfg(feature = "smartcard")]
            scard: None,
            serial: None,
        }
    }

    /// Create the per-drive backend for `id` from the registry.
    fn activate(&mut self, id: u32) -> PduResult<()> {
        if self.drives.contains_key(&id) {
            return Ok(());
        }
        let info = lock(&self.registry).drives.get(&id).cloned();
        let unusable = || ironrdp_pdu::pdu_other_err!("unknown or unusable drive device id");
        let info = info.ok_or_else(unusable)?;
        if info.removable() {
            let b = path_drive_backend(&info.path).ok_or_else(unusable)?;
            self.drives.insert(id, b);
        } else {
            let (b, fd) = pinned_drive_backend(&info.path).ok_or_else(unusable)?;
            self.roots.insert(id, fd);
            self.drives.insert(id, b);
        }
        Ok(())
    }

    /// Number of live drive backends.
    #[cfg(test)]
    fn drive_count(&self) -> usize {
        self.drives.len()
    }
}

impl Drop for DispatchBackend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl RdpdrBackend for DispatchBackend {
    fn reset(&mut self) -> PduResult<()> {
        for b in self.drives.values_mut().chain(self.printers.values_mut()) {
            b.reset()?;
        }
        #[cfg(feature = "smartcard")]
        if let Some(sc) = self.scard.as_mut() {
            sc.reset();
        }
        if let Some(sp) = self.serial.as_mut() {
            sp.reset();
        }
        Ok(())
    }

    fn restore_drive(&mut self, device_id: u32) -> PduResult<()> {
        self.activate(device_id)
    }

    fn add_drive(&mut self, device_id: u32) -> PduResult<()> {
        self.activate(device_id)
    }

    fn remove_drive(&mut self, device_id: u32) -> PduResult<Vec<SvcMessage>> {
        // Dropping the native backend closes its files (pending deletes included).
        let msgs = match self.drives.get_mut(&device_id) {
            Some(b) => {
                b.reset()?;
                b.poll_deferred_messages()?
            }
            None => Vec::new(),
        };
        self.drives.remove(&device_id);
        self.roots.remove(&device_id);
        Ok(msgs)
    }

    fn handle_server_device_announce_response(
        &mut self,
        pdu: ServerDeviceAnnounceResponse,
    ) -> PduResult<()> {
        let ok = pdu.result_code == NtStatus::SUCCESS;
        if let Some(sp) = self.serial.as_mut()
            && sp.owns(pdu.device_id)
        {
            if !ok {
                warn!(device_id = pdu.device_id, status = ?pdu.result_code, "server rejected redirected serial port");
                sp.close_device(pdu.device_id);
            }
            return Ok(());
        }
        if let Some(b) = self.printers.get_mut(&pdu.device_id) {
            return b.handle_server_device_announce_response(pdu);
        }
        if self.drives.contains_key(&pdu.device_id) {
            if ok {
                info!(
                    device_id = pdu.device_id,
                    "server accepted redirected drive"
                );
            } else {
                warn!(
                    device_id = pdu.device_id,
                    status = ?pdu.result_code,
                    "server rejected redirected drive"
                );
                self.drives.remove(&pdu.device_id);
                self.roots.remove(&pdu.device_id);
            }
        }
        Ok(())
    }

    fn handle_scard_call(
        &mut self,
        req: DeviceControlRequest<ScardIoCtlCode>,
        call: ScardCall,
    ) -> PduResult<Vec<SvcMessage>> {
        #[cfg(feature = "smartcard")]
        if let Some(sc) = self.scard.as_mut() {
            return sc.handle_scard_call(req, call);
        }
        // Without the smart card device nothing is announced, so no call should arrive.
        let _ = (req, call);
        Ok(Vec::new())
    }

    fn handle_drive_io_request(
        &mut self,
        mut req: ServerDriveIoRequest,
    ) -> PduResult<Vec<SvcMessage>> {
        // xrdp opens files as "/name"; the protocol separator is `\`. A `/` can never be
        // part of a Linux file name, so treat it as a separator (`..` is still refused by
        // the native path parser).
        match &mut req {
            ServerDriveIoRequest::ServerCreateDriveRequest(c) if c.path.contains('/') => {
                c.path = c.path.replace('/', "\\");
            }
            ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(q) if q.path.contains('/') => {
                q.path = q.path.replace('/', "\\");
            }
            _ => {}
        }
        let id = drive_io_device_id(&req);
        // The native backend answers flush with NOT_SUPPORTED, which makes Windows
        // report write errors on FlushFileBuffers; every write is already flushed.
        if let ServerDriveIoRequest::DeviceFlushBuffersRequest(f) = &req
            && self.drives.contains_key(&id)
        {
            return Ok(vec![SvcMessage::from(
                RdpdrPdu::DeviceFlushBuffersResponse(DeviceFlushBuffersResponse {
                    device_io_response: DeviceIoResponse::new(
                        f.device_io_request.clone(),
                        NtStatus::SUCCESS,
                    ),
                }),
            )]);
        }
        if let ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(q) = &req
            && let Some(b) = self.drives.get_mut(&id)
            && [
                FileInformationClassLevel::FILE_DIRECTORY_INFORMATION,
                FileInformationClassLevel::FILE_FULL_DIRECTORY_INFORMATION,
                FileInformationClassLevel::FILE_NAMES_INFORMATION,
            ]
            .contains(&q.file_info_class_lvl)
        {
            let (io, want) = (q.device_io_request.clone(), q.file_info_class_lvl.clone());
            let mut q2 = q.clone();
            q2.file_info_class_lvl = FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION;
            let msgs = b.handle_drive_io_request(
                ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(q2),
            )?;
            return Ok(convert_dir_response(msgs, &io, want));
        }
        match self.drives.get_mut(&id) {
            Some(b) => b.handle_drive_io_request(req),
            None => {
                warn!(
                    device_id = id,
                    "I/O request for an unknown drive device; ignored"
                );
                Ok(Vec::new())
            }
        }
    }

    fn poll_deferred_messages(&mut self) -> PduResult<Vec<SvcMessage>> {
        let mut out = Vec::new();
        for b in self.drives.values_mut() {
            out.extend(b.poll_deferred_messages()?);
        }
        #[cfg(feature = "smartcard")]
        if let Some(sc) = self.scard.as_mut() {
            out.extend(sc.poll_deferred());
        }
        if let Some(sp) = self.serial.as_mut() {
            out.extend(sp.poll_deferred());
        }
        Ok(out)
    }

    fn handle_port_io_request(&mut self, req: PortIoRequest) -> PduResult<Vec<SvcMessage>> {
        match self.serial.as_mut() {
            Some(sp) => sp.handle(req),
            None => Ok(vec![SvcMessage::from(
                req.failure_response(NtStatus::NOT_SUPPORTED),
            )]),
        }
    }

    fn handle_printer_io_request(&mut self, req: PrinterIoRequest) -> PduResult<Vec<SvcMessage>> {
        let id = printer_io_device_id(&req);
        match self.printers.get_mut(&id) {
            Some(b) => b.handle_printer_io_request(req),
            None => {
                warn!(
                    device_id = id,
                    "I/O request for an unknown printer device; ignored"
                );
                Ok(Vec::new())
            }
        }
    }

    fn reject_printer_write(&mut self, req: DeviceIoRequest) -> PduResult<Vec<SvcMessage>> {
        match self.printers.get_mut(&req.device_id) {
            Some(b) => b.reject_printer_write(req),
            None => Err(ironrdp_pdu::pdu_other_err!(
                "write to an unknown printer device"
            )),
        }
    }
}

// ---------------------------------------------------------------------------------
// CUPS
// ---------------------------------------------------------------------------------

/// CUPS destinations found on this host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CupsPrinters {
    /// Queue names (`lpstat -e`).
    pub names: Vec<String>,
    /// System default destination (`lpstat -d`), when set.
    pub default: Option<String>,
}

/// Parse `lpstat -e` output: one destination per line.
pub fn parse_lpstat_e(out: &str) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    for l in out.lines() {
        let n = l.trim();
        if !n.is_empty() && !v.iter().any(|x| x == n) {
            v.push(n.to_owned());
        }
    }
    v
}

/// Parse `lpstat -d` output (`system default destination: NAME`).
pub fn parse_lpstat_d(out: &str) -> Option<String> {
    out.lines()
        .find_map(|l| l.split_once("system default destination:"))
        .map(|(_, n)| n.trim().to_owned())
        .filter(|n| !n.is_empty())
}

/// Parse `lpoptions` output: the line starting with `Default <queue>`.
pub fn parse_lpoptions(out: &str) -> Option<String> {
    out.lines()
        .find_map(|l| l.strip_prefix("Default "))
        .and_then(|r| r.split_whitespace().next())
        .map(str::to_owned)
}

/// Run `prog args` (C locale), returning stdout when it exits 0 within `timeout`.
/// Stdout is read on its own thread so a chatty child cannot deadlock on a full pipe.
fn run_capture(prog: &str, args: &[&str], timeout: Duration) -> Option<String> {
    use std::io::Read as _;
    let mut child = Command::new(prog)
        .args(args)
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut out = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = tx.send(out.read_to_string(&mut s).ok().map(|_| s));
    });
    let start = Instant::now();
    let text = rx.recv_timeout(timeout).ok().flatten();
    let ok = text.is_some() && {
        // Output ended; the child should be exiting.
        loop {
            match child.try_wait() {
                Ok(Some(st)) => break st.success(),
                Ok(None) if start.elapsed() < timeout => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => break false,
            }
        }
    };
    if !ok {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    text
}

/// Enumerate CUPS destinations. `None` when `lpstat` is missing, cupsd is not reachable
/// or fails (then nothing is redirected). The default comes from `lpstat -d`, then
/// `lpoptions`.
pub fn cups_printers() -> Option<CupsPrinters> {
    let names = parse_lpstat_e(&run_capture("lpstat", &["-e"], LPSTAT_TIMEOUT)?);
    let default = run_capture("lpstat", &["-d"], LPSTAT_TIMEOUT)
        .as_deref()
        .and_then(parse_lpstat_d)
        .or_else(|| {
            run_capture("lpoptions", &[], LPSTAT_TIMEOUT)
                .as_deref()
                .and_then(parse_lpoptions)
        });
    Some(CupsPrinters { names, default })
}

// ---------------------------------------------------------------------------------
// Channel construction
// ---------------------------------------------------------------------------------

/// What the watcher remembers about a mount point it has seen.
#[derive(Debug, Clone)]
struct KnownMount {
    dev: String,
    root: String,
    /// Announced as this device id; `None` for mounts that stay local.
    id: Option<u32>,
}

/// Everything the hot-plug watcher needs.
struct Watcher {
    registry: Arc<Mutex<Registry>>,
    stop: Arc<AtomicBool>,
    tx: tokio::sync::mpsc::UnboundedSender<SessionInput>,
    home: Option<PathBuf>,
    /// Mount points already seen. A different (device, root) at the same path counts as
    /// a new drive.
    known: HashMap<PathBuf, KnownMount>,
    /// Mount table source (injectable for tests).
    read: Box<dyn Fn() -> Vec<MountEntry> + Send>,
    is_dir: fn(&Path) -> bool,
}

/// Run `f` against the channel and log (never propagate) its failure: a failed hot-plug
/// must not end the session. With `expect`, the command is dropped unless that registry
/// belongs to the live backend (it was queued for an earlier connection).
fn apply_op(
    rdpdr: &mut Rdpdr,
    expect: Option<&Arc<Mutex<Registry>>>,
    f: impl FnOnce(&mut Rdpdr) -> PduResult<Vec<SvcMessage>>,
) -> Vec<SvcMessage> {
    if let Some(reg) = expect {
        let live = rdpdr
            .downcast_backend::<DispatchBackend>()
            .is_some_and(|b| Arc::ptr_eq(&b.registry, reg));
        if !live {
            debug!("stale rdpdr command dropped");
            return Vec::new();
        }
    }
    match f(rdpdr) {
        Ok(m) => m,
        Err(e) => {
            warn!(error = %e, "rdpdr operation failed");
            Vec::new()
        }
    }
}

fn stage_cmd_inner(
    expect: Option<Arc<Mutex<Registry>>>,
    f: impl FnOnce(&mut Rdpdr) -> PduResult<Vec<SvcMessage>> + Send + 'static,
) -> SessionInput {
    SessionInput::Internal(InternalCommand::WithStage(Box::new(move |stage| {
        let Some(rdpdr) = stage.get_svc_processor_mut::<Rdpdr>() else {
            return Ok(Vec::new());
        };
        let msgs = apply_op(rdpdr, expect.as_ref(), f);
        if msgs.is_empty() {
            return Ok(Vec::new());
        }
        stage.process_svc_processor_messages(SvcProcessorMessages::<Rdpdr>::from(msgs))
    })))
}

/// Command for the session loop that runs `f` on the channel (no connection check).
fn stage_cmd(
    f: impl FnOnce(&mut Rdpdr) -> PduResult<Vec<SvcMessage>> + Send + 'static,
) -> SessionInput {
    stage_cmd_inner(None, f)
}

/// Like [`stage_cmd`], but a no-op unless `reg` belongs to the live connection.
fn stage_cmd_for(
    reg: &Arc<Mutex<Registry>>,
    f: impl FnOnce(&mut Rdpdr) -> PduResult<Vec<SvcMessage>> + Send + 'static,
) -> SessionInput {
    stage_cmd_inner(Some(Arc::clone(reg)), f)
}

impl Watcher {
    fn removable_now(&self) -> Vec<MountEntry> {
        // `real_mounts` already leaves out network filesystems, so `is_dir` never
        // touches a possibly hung mount.
        real_mounts(&(self.read)())
            .into_iter()
            .filter(|m| is_removable_location(&m.mount_point) && (self.is_dir)(&m.mount_point))
            .collect()
    }

    /// Queue `cmd` unless the connection is gone; `false` ends the watcher.
    fn send(&self, cmd: SessionInput) -> bool {
        !self.stop.load(Ordering::Relaxed) && self.tx.send(cmd).is_ok()
    }

    /// One scan; `false` when the session is gone.
    fn scan(&mut self) -> bool {
        let now = self.removable_now();
        let cur: HashMap<&PathBuf, &MountEntry> = now.iter().map(|m| (&m.mount_point, m)).collect();
        let gone: Vec<PathBuf> = self
            .known
            .iter()
            .filter(|(p, k)| {
                is_removable_location(p)
                    && cur
                        .get(*p)
                        .is_none_or(|m| m.dev != k.dev || m.root != k.root)
            })
            .map(|(p, _)| p.clone())
            .collect();
        for p in gone {
            let Some(KnownMount { id: Some(id), .. }) = self.known.remove(&p) else {
                continue;
            };
            debug!(path = %p.display(), id, "drive unmounted; removing");
            // Free the name now so a quick re-mount can reuse it.
            lock(&self.registry).drives.remove(&id);
            if !self.send(stage_cmd_for(&self.registry, move |r| r.remove_drive(id))) {
                return false;
            }
        }
        for m in &now {
            if self.known.contains_key(&m.mount_point) {
                continue;
            }
            let name = drive_name_for(&m.mount_point, self.home.as_deref());
            let alloc = lock(&self.registry).alloc(m.mount_point.clone(), &name);
            let Some((id, name)) = alloc else {
                warn!("too many redirected drives or out of device ids; drive not redirected");
                self.known.insert(
                    m.mount_point.clone(),
                    KnownMount {
                        dev: m.dev.clone(),
                        root: m.root.clone(),
                        id: None,
                    },
                );
                continue;
            };
            info!(path = %m.mount_point.display(), id, %name, "new drive; announcing");
            self.known.insert(
                m.mount_point.clone(),
                KnownMount {
                    dev: m.dev.clone(),
                    root: m.root.clone(),
                    id: Some(id),
                },
            );
            let reg = Arc::clone(&self.registry);
            let cmd = stage_cmd_for(&self.registry, move |r| {
                let res = r.add_dynamic_drive(id, name);
                if res.is_err() {
                    lock(&reg).drives.remove(&id);
                }
                res
            });
            if !self.send(cmd) {
                return false;
            }
        }
        true
    }

    fn run(mut self) {
        let mounts = std::fs::File::open("/proc/self/mounts").ok();
        // Catch anything mounted between planning and now.
        if !self.stop.load(Ordering::Relaxed) && self.scan() {
            while !self.stop.load(Ordering::Relaxed) {
                let changed = match &mounts {
                    Some(f) => wait_mounts_changed(f, WATCH_PERIOD),
                    None => {
                        std::thread::sleep(WATCH_PERIOD);
                        true
                    }
                };
                if self.stop.load(Ordering::Relaxed) || (changed && !self.scan()) {
                    break;
                }
            }
        }
        debug!("rdpdr mount watcher stopped");
    }
}

/// Block until the mount table changes or `timeout` elapses; `true` when a scan is due
/// (a change, or the file is not pollable).
fn wait_mounts_changed(f: &std::fs::File, timeout: Duration) -> bool {
    use std::os::fd::AsRawFd as _;
    let mut pfd = libc::pollfd {
        fd: f.as_raw_fd(),
        events: libc::POLLPRI | libc::POLLERR,
        revents: 0,
    };
    let ms = i32::try_from(timeout.as_millis()).unwrap_or(2000);
    // SAFETY: `pfd` is a valid pollfd and we pass a count of exactly one.
    let r = unsafe { libc::poll(&raw mut pfd, 1, ms) };
    if r > 0 {
        // Changes are debounced: mounting a stick produces several events.
        std::thread::sleep(Duration::from_millis(300));
        true
    } else if r < 0 {
        std::thread::sleep(timeout);
        true
    } else {
        false
    }
}

/// Device id of the redirected smart card reader (drives count up from 1, printers from
/// [`PRINTER_ID_BASE`]).
#[cfg(feature = "smartcard")]
const SMARTCARD_DEVICE_ID: u32 = 0x0002_0000;

/// Probe the PC/SC resource manager once: with no `pcscd` (and no socket activation)
/// there is nothing to redirect and announcing a dead device would only confuse the
/// server. Blocking; called from [`prepare`].
#[cfg(feature = "smartcard")]
fn probe_scard() -> bool {
    use super::scard::{PcscApi as _, RealPcsc};
    let api = RealPcsc::new();
    match api.establish(ironrdp_rdpdr::pdu::esc::Scope::System) {
        Ok(c) => {
            let _ = api.release(c);
            true
        }
        Err(code) => {
            info!(
                ?code,
                "PC/SC resource manager not reachable; smart cards not redirected"
            );
            false
        }
    }
}

#[cfg(not(feature = "smartcard"))]
fn probe_scard() -> bool {
    false
}

/// The PC/SC backend for this session when [`prepare`] found `pcscd` reachable.
#[cfg(feature = "smartcard")]
fn smartcard_backend(ctx: &EngineContext) -> Option<super::scard::ScardBackend> {
    use super::scard::{RealPcsc, ScardBackend};
    if !ctx.settings.redirect_smartcards || !ctx.rdpdr.scard_ok {
        return None;
    }
    let api = Arc::new(RealPcsc::new());
    let tx = ctx.session_tx.clone();
    let notify: super::scard::Notify = Arc::new(move || {
        let _ = tx.send(stage_cmd(|r| r.poll_deferred_messages()));
    });
    info!("redirecting smart card readers through PC/SC");
    Some(ScardBackend::new(api, notify))
}

/// Without the `smartcard` feature the setting is honoured by saying so, once.
#[cfg(not(feature = "smartcard"))]
fn smartcard_backend(ctx: &EngineContext) -> Option<()> {
    static NOTICE: AtomicBool = AtomicBool::new(false);
    if ctx.settings.redirect_smartcards && !NOTICE.swap(true, Ordering::Relaxed) {
        info!("smart card redirection requested but this build lacks the `smartcard` feature");
    }
    None
}

/// Result of the blocking discovery done before the connector is built (see
/// [`prepare`]); [`build_rdpdr`] only consumes it.
#[derive(Debug, Clone, Default)]
pub struct RdpdrPlan {
    drives: DrivePlan,
    printers: Option<CupsPrinters>,
    #[cfg_attr(not(feature = "smartcard"), allow(dead_code))]
    scard_ok: bool,
    ports: Vec<super::serial::PortSpec>,
    home: Option<PathBuf>,
    mounts: Vec<MountEntry>,
}

/// Settings key holding the explicit serial port list (`path=COMn;...`).
pub const SERIAL_PORTS_KEY: &str = "rdspan serialports";

fn prepare_blocking(
    drives: &RedirectDrives,
    printers: bool,
    scard: bool,
    ports: Option<Option<String>>,
) -> RdpdrPlan {
    let home = home_dir();
    let mounts = read_mounts();
    let mut dp = plan_drives(drives, &mounts, home.as_deref());
    // Mounts that vanished or are not directories are dropped here, not in the pure part.
    dp.initial.retain(|(p, _)| p.is_dir());
    let printers = if printers {
        match cups_printers() {
            Some(p) if !p.names.is_empty() => Some(p),
            Some(_) => {
                debug!("CUPS reports no printers; printer redirection skipped");
                None
            }
            None => {
                debug!("CUPS not reachable (lpstat failed); printer redirection skipped");
                None
            }
        }
    } else {
        None
    };
    RdpdrPlan {
        drives: dp,
        printers,
        scard_ok: scard && probe_scard(),
        ports: ports
            .map(|o| super::serial::discover(o.as_deref()))
            .unwrap_or_default(),
        home,
        mounts,
    }
}

/// Resolve drives, enumerate CUPS printers, probe PC/SC and discover serial ports on a
/// blocking thread, with an overall 5 s deadline (on expiry nothing is redirected).
/// Serial discovery reads sysfs and, only when sysfs lacks the `type` attribute, opens the
/// node with `O_NONBLOCK | O_NOCTTY`, so it does not hang on modem lines. The runner calls this right
/// before building the connector and hands the result over in [`EngineContext`].
pub async fn prepare(settings: &crate::settings::ConnectionSettings) -> RdpdrPlan {
    let drives = settings.drives_to_redirect.clone();
    let (printers, scard) = (settings.redirect_printers, settings.redirect_smartcards);
    let ports = settings.redirect_comports.then(|| {
        settings
            .extra
            .get::<&str>(SERIAL_PORTS_KEY)
            .map(str::to_owned)
    });
    if matches!(drives, RedirectDrives::None) && !printers && !scard && ports.is_none() {
        return RdpdrPlan::default();
    }
    let job =
        tokio::task::spawn_blocking(move || prepare_blocking(&drives, printers, scard, ports));
    match tokio::time::timeout(PREPARE_DEADLINE, job).await {
        Ok(Ok(plan)) => plan,
        Ok(Err(e)) => {
            warn!(error = %e, "device discovery failed; no devices redirected");
            RdpdrPlan::default()
        }
        Err(_) => {
            warn!("device discovery timed out; no devices redirected");
            RdpdrPlan::default()
        }
    }
}

/// Build the RDPDR channel for the session from the prepared plan, or `None` when
/// none of drives, printers, smart cards or serial ports are to be redirected. Starts the hot-plug
/// watcher when requested. Does no blocking discovery itself.
pub fn build_rdpdr(ctx: &EngineContext) -> Option<Rdpdr> {
    let plan = &ctx.rdpdr;
    let printers = plan.printers.as_ref();
    let scard = smartcard_backend(ctx);
    // Built first so the emptiness check below sees only ports that really attach.
    let mut rdpdr_ports = Vec::new();
    let mut port_specs = Vec::new();
    for (id, p) in (SERIAL_ID_BASE..).zip(&plan.ports) {
        match RdpdrPort::new(id, RdpdrPortKind::Serial, p.name.clone()) {
            Ok(port) => {
                info!(path = %p.path.display(), id, name = %p.name, "redirecting serial port");
                port_specs.push((id, p.path.clone(), p.name.clone()));
                rdpdr_ports.push(port);
            }
            Err(_) => warn!(name = %p.name, "invalid serial port name; skipped"),
        }
    }
    if plan.drives.initial.is_empty()
        && !plan.drives.hotplug
        && printers.is_none()
        && scard.is_none()
        && rdpdr_ports.is_empty()
    {
        return None;
    }

    let registry = Arc::new(Mutex::new(Registry::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let mut backend = DispatchBackend::new(Arc::clone(&registry), Arc::clone(&stop));

    let mut drives = Vec::new();
    let mut announced: Vec<(PathBuf, u32)> = Vec::new();
    for (path, name) in &plan.drives.initial {
        let Some((id, name)) = lock(&registry).alloc(path.clone(), name) else {
            warn!(
                path = %path.display(),
                "drive limit ({MAX_DRIVES}) reached; remaining drives not redirected"
            );
            break;
        };
        if backend.activate(id).is_err() {
            lock(&registry).drives.remove(&id);
            continue;
        }
        info!(path = %path.display(), id, %name, "redirecting drive");
        announced.push((path.clone(), id));
        drives.push((id, name));
    }

    let mut rdpdr_printers = Vec::new();
    if let Some(p) = printers {
        for (id, name) in (PRINTER_ID_BASE..).zip(&p.names) {
            raise_nofile_limit();
            backend.printers.insert(
                id,
                NixRdpdrBackend::new(String::new())
                    .with_printer(id, PrintTarget::Printer(name.clone())),
            );
            let is_default = p.default.as_deref() == Some(name.as_str());
            info!(%name, id, is_default, "redirecting printer");
            rdpdr_printers.push(
                RdpdrPrinter::new(id, name.clone(), DEFAULT_PRINTER_DRIVER_NAME.to_owned())
                    .with_network(false)
                    .with_default(is_default),
            );
        }
    }

    #[cfg(feature = "smartcard")]
    let announce_scard = scard.is_some();
    #[cfg(feature = "smartcard")]
    {
        backend.scard = scard;
    }
    #[cfg(not(feature = "smartcard"))]
    let _ = scard;
    if !rdpdr_ports.is_empty() {
        let tx = ctx.session_tx.clone();
        let notify: super::serial::Notify = Arc::new(move || {
            let _ = tx.send(stage_cmd(|r| r.poll_deferred_messages()));
        });
        backend.serial = Some(super::serial::SerialBackend::new(port_specs, notify));
    }
    let mut rdpdr = Rdpdr::new(Box::new(backend), client_name());
    for port in rdpdr_ports {
        rdpdr = rdpdr.with_port(port);
    }
    #[cfg(feature = "smartcard")]
    if announce_scard {
        rdpdr = rdpdr.with_smartcard(SMARTCARD_DEVICE_ID);
    }
    if !drives.is_empty() || plan.drives.hotplug {
        rdpdr = rdpdr.with_drives(Some(drives.clone()));
    }
    for pr in rdpdr_printers {
        rdpdr = rdpdr.with_redirected_printer(pr);
    }

    if plan.drives.hotplug {
        let key = |p: &Path| {
            plan.mounts
                .iter()
                .find(|m| m.mount_point == p)
                .map(|m| (m.dev.clone(), m.root.clone()))
                .unwrap_or_default()
        };
        let mut known: HashMap<PathBuf, KnownMount> = HashMap::new();
        // `DynamicDrives` alone means "drives connected later": what is mounted now stays
        // local.
        for m in real_mounts(&plan.mounts) {
            known.insert(
                m.mount_point,
                KnownMount {
                    dev: m.dev,
                    root: m.root,
                    id: None,
                },
            );
        }
        for (p, id) in announced {
            let (dev, root) = key(&p);
            known.insert(
                p,
                KnownMount {
                    dev,
                    root,
                    id: Some(id),
                },
            );
        }
        let w = Watcher {
            registry,
            stop,
            tx: ctx.session_tx.clone(),
            home: plan.home.clone(),
            known,
            read: Box::new(read_mounts),
            is_dir: |p| p.is_dir(),
        };
        if let Err(e) = std::thread::Builder::new()
            .name("rdpdr-mounts".into())
            .spawn(move || w.run())
        {
            warn!(error = %e, "cannot start the mount watcher; drives will not hot-plug");
        }
    }
    Some(rdpdr)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use ironrdp_rdpdr::pdu::efs::{
        CreateDisposition, CreateOptions, DesiredAccess, DeviceCreateRequest, FileAttributes,
        MajorFunction, MinorFunction, SharedAccess,
    };

    use super::*;

    const SAMPLE: &str = "\
22 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw,errors=remount-ro
23 22 0:21 / /proc rw,nosuid,nodev,noexec,relatime shared:12 - proc proc rw
24 22 0:22 / /sys rw shared:2 - sysfs sysfs rw
25 22 0:6 / /dev rw shared:3 - devtmpfs udev rw
26 22 0:25 / /run rw shared:5 - tmpfs tmpfs rw,mode=755
27 22 0:30 / /dev/shm rw - tmpfs tmpfs rw
28 22 259:1 / /boot/efi rw - vfat /dev/nvme0n1p1 rw
29 22 7:0 / /snap/core/1 ro - squashfs /dev/loop0 ro
30 22 0:40 / /run/user/1000/doc rw - fuse.portal portal rw
31 22 0:41 / /run/media/me/My\\040Stick rw - vfat /dev/sdb1 rw
32 22 0:42 / /media/tmpusb rw - tmpfs tmpfs rw
33 22 259:2 /home /home rw,relatime - ext4 /dev/nvme0n1p2 rw
34 22 259:2 /home /srv/bind rw,relatime - ext4 /dev/nvme0n1p2 rw
35 22 0:43 / /mnt/nas rw - fuse.sshfs me@nas: rw
36 22 0:44 / / rw - overlay overlay rw
broken line
";

    #[test]
    fn mountinfo_parse_and_filter() {
        let all = parse_mountinfo(SAMPLE);
        assert_eq!(all.len(), 15);
        assert_eq!(
            all[9].mount_point,
            PathBuf::from("/run/media/me/My Stick"),
            "octal escape"
        );
        let real: Vec<String> = real_mounts(&all)
            .iter()
            .map(|m| m.mount_point.display().to_string())
            .collect();
        assert_eq!(
            real,
            ["/", "/home", "/media/tmpusb", "/run/media/me/My Stick"],
            "sshfs (/mnt/nas), pseudo and snap mounts are left out"
        );
        assert!(is_network_fs("nfs4") && is_network_fs("cifs") && !is_network_fs("ext4"));
    }

    #[test]
    fn removable_locations() {
        assert!(is_removable_location(Path::new("/media/x")));
        assert!(is_removable_location(Path::new("/run/media/u/x")));
        assert!(is_removable_location(Path::new("/mnt/a")));
        assert!(!is_removable_location(Path::new("/mnt")));
        assert!(!is_removable_location(Path::new("/home")));
        assert!(!is_removable_location(Path::new("/mntx/a")));
    }

    #[test]
    fn names() {
        let home = Path::new("/home/me");
        assert_eq!(drive_name_for(home, Some(home)), "home");
        assert_eq!(drive_name_for(Path::new("/"), None), "root");
        assert_eq!(
            drive_name_for(Path::new("/run/media/me/US:B*"), None),
            "US_B_"
        );
        assert_eq!(
            drive_name_for(Path::new(&format!("/x/{}", "a".repeat(80))), None)
                .chars()
                .count(),
            MAX_DRIVE_NAME
        );
        let mut taken = HashSet::new();
        taken.insert("home".to_owned());
        assert_eq!(unique_name("Home", &taken), "Home_2");
        taken.insert("home_2".to_owned());
        assert_eq!(unique_name("home", &taken), "home_3");
        // Names that differ only after the 7th character share a DOS name.
        let mut taken = HashSet::new();
        taken.insert("documents1".to_owned());
        let u = unique_name("Documents2", &taken);
        assert_ne!(dos_prefix(&u), dos_prefix("documents1"), "{u}");
        assert!(u.len() <= 7 + 2);
        assert_eq!(dos_prefix("Photos & more"), "photos ");
    }

    #[test]
    fn plan_all_list_dynamic() {
        let all = parse_mountinfo(SAMPLE);
        let home = Path::new("/home/me");
        let p = plan_drives(&RedirectDrives::All, &all, Some(home));
        assert!(p.hotplug);
        let names: Vec<&str> = p.initial.iter().map(|d| d.1.as_str()).collect();
        assert_eq!(names, ["home", "home_2", "tmpusb", "My Stick"]);
        assert!(
            p.initial.iter().all(|(d, _)| d != Path::new("/")),
            "`*` must not share /"
        );

        let p = plan_drives(&RedirectDrives::DynamicDrives, &all, Some(home));
        assert!(p.hotplug && p.initial.is_empty());

        let dir = tempdir("plan");
        let list = RedirectDrives::List(vec![
            dir.display().to_string(),
            "DynamicDrives".into(),
            "C:\\".into(),
            "/definitely/not/here".into(),
        ]);
        let p = plan_drives(&list, &all, None);
        assert!(p.hotplug);
        assert_eq!(p.initial.len(), 1);
        let list = RedirectDrives::List(vec![dir.display().to_string()]);
        assert!(!plan_drives(&list, &all, None).hotplug);
        assert_eq!(
            plan_drives(&RedirectDrives::None, &all, None),
            DrivePlan::default()
        );
    }

    #[test]
    fn explicit_list_refuses_system_folders() {
        let home = Path::new("/home/me");
        for bad in ["/", "/etc", "/proc", "/sys", "/dev", "/boot"] {
            let list = RedirectDrives::List(vec![bad.into()]);
            assert!(
                plan_drives(&list, &[], Some(home)).initial.is_empty(),
                "{bad} must be refused"
            );
        }
        // A symlink to / is refused as well (the check is on the canonical path).
        let d = tempdir("rootlink");
        symlink("/", d.join("r")).expect("symlink");
        let list = RedirectDrives::List(vec![d.join("r").display().to_string()]);
        assert!(plan_drives(&list, &[], Some(home)).initial.is_empty());
    }

    #[test]
    fn lpstat_parsing() {
        assert_eq!(
            parse_lpoptions("Default Office_Laser copies=1 sides=one-sided\nDest Other\n")
                .as_deref(),
            Some("Office_Laser")
        );
        assert_eq!(parse_lpstat_e("A\nB\n\nA\n"), ["A", "B"]);
        assert_eq!(
            parse_lpstat_d("system default destination: Office_Laser\n").as_deref(),
            Some("Office_Laser")
        );
        assert_eq!(parse_lpstat_d("no system default destination\n"), None);
    }

    fn tempdir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "rdspan-rdpdr-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.subsec_nanos())
        ));
        std::fs::create_dir_all(&p).expect("create temp dir");
        p.canonicalize().expect("canonicalize temp dir")
    }

    fn create_status(b: &mut DispatchBackend, device_id: u32, path: &str) -> u32 {
        let req = DeviceCreateRequest {
            device_io_request: DeviceIoRequest {
                device_id,
                file_id: 0,
                completion_id: 7,
                major_function: MajorFunction::Create,
                minor_function: MinorFunction::from(0u32),
            },
            desired_access: DesiredAccess::from_bits_retain(0x8000_0000),
            allocation_size: 0,
            file_attributes: FileAttributes::empty(),
            shared_access: SharedAccess::from_bits_retain(7),
            create_disposition: CreateDisposition::FILE_OPEN,
            create_options: CreateOptions::from_bits_retain(0x40),
            path: path.to_owned(),
        };
        let msgs = b
            .handle_drive_io_request(ServerDriveIoRequest::ServerCreateDriveRequest(req))
            .expect("handled");
        assert_eq!(msgs.len(), 1);
        let bytes = msgs[0].encode_unframed_pdu().expect("encode");
        // RDPDR header (4) + DeviceId + CompletionId + IoStatus.
        u32::from_le_bytes(bytes[12..16].try_into().expect("4 bytes"))
    }

    fn two_drive_backend(a: &Path, b: &Path) -> DispatchBackend {
        let reg = Arc::new(Mutex::new(Registry::new()));
        let mut be = DispatchBackend::new(Arc::clone(&reg), Arc::new(AtomicBool::new(false)));
        let (ia, _) = lock(&reg).alloc(a.to_path_buf(), "a").expect("id");
        let (ib, _) = lock(&reg).alloc(b.to_path_buf(), "b").expect("id");
        assert_eq!((ia, ib), (1, 2));
        be.add_drive(ia).expect("add a");
        be.add_drive(ib).expect("add b");
        assert_eq!(be.drive_count(), 2);
        be
    }

    #[test]
    fn dispatch_routes_by_device_id_and_confines_paths() {
        let a = tempdir("a");
        let b = tempdir("b");
        let outside = tempdir("outside");
        std::fs::write(a.join("only_a.txt"), b"a").expect("write");
        std::fs::write(b.join("only_b.txt"), b"b").expect("write");
        std::fs::write(outside.join("secret.txt"), b"s").expect("write");
        std::fs::create_dir(a.join("sub")).expect("mkdir");
        symlink(outside.join("secret.txt"), a.join("link_file")).expect("symlink");
        symlink(&outside, a.join("link_dir")).expect("symlink");

        let mut be = two_drive_backend(&a, &b);
        // Routing: each file exists only on its own drive.
        assert_eq!(create_status(&mut be, 1, "\\only_a.txt"), 0);
        assert_ne!(create_status(&mut be, 1, "\\only_b.txt"), 0);
        assert_eq!(create_status(&mut be, 2, "\\only_b.txt"), 0);
        assert_ne!(create_status(&mut be, 2, "\\only_a.txt"), 0);

        // Traversal and escapes are refused.
        assert_ne!(create_status(&mut be, 1, "\\..\\only_b.txt"), 0);
        assert_ne!(create_status(&mut be, 1, "\\sub\\..\\..\\only_b.txt"), 0);
        assert_ne!(
            create_status(&mut be, 1, "\\..\\..\\..\\..\\etc\\passwd"),
            0
        );
        assert_ne!(create_status(&mut be, 1, "\\link_file"), 0, "symlink file");
        assert_ne!(
            create_status(&mut be, 1, "\\link_dir\\secret.txt"),
            0,
            "symlink dir"
        );
    }

    #[test]
    fn remove_drive_forgets_backend() {
        let a = tempdir("ra");
        let b = tempdir("rb");
        let mut be = two_drive_backend(&a, &b);
        assert!(be.remove_drive(1).expect("remove").is_empty());
        assert_eq!(be.drive_count(), 1);
        assert!(be.add_drive(99).is_err(), "unregistered id");
        assert!(
            be.handle_drive_io_request(ServerDriveIoRequest::ServerCreateDriveRequest(
                DeviceCreateRequest {
                    device_io_request: DeviceIoRequest {
                        device_id: 1,
                        file_id: 0,
                        completion_id: 1,
                        major_function: MajorFunction::Create,
                        minor_function: MinorFunction::from(0u32),
                    },
                    desired_access: DesiredAccess::empty(),
                    allocation_size: 0,
                    file_attributes: FileAttributes::empty(),
                    shared_access: SharedAccess::empty(),
                    create_disposition: CreateDisposition::FILE_OPEN,
                    create_options: CreateOptions::empty(),
                    path: "\\".into(),
                }
            ))
            .expect("ignored")
            .is_empty()
        );
    }

    #[test]
    fn drop_stops_watcher_flag() {
        let stop = Arc::new(AtomicBool::new(false));
        let be = DispatchBackend::new(Arc::new(Mutex::new(Registry::new())), Arc::clone(&stop));
        drop(be);
        assert!(stop.load(Ordering::Relaxed));
    }

    #[test]
    fn one_native_backend_per_drive() {
        // The native backend bounds open files to min(1024, RLIMIT_NOFILE / 4); we rely
        // on it per drive. Check the dispatcher keeps one backend per drive (so the bound
        // applies per share rather than being shared by accident).
        let a = tempdir("la");
        let b = tempdir("lb");
        let be = two_drive_backend(&a, &b);
        assert_eq!(be.drive_count(), 2);
    }

    #[test]
    fn hostile_names_and_pinned_root() {
        let a = tempdir("ha");
        let b = tempdir("hb");
        let outside = tempdir("hout");
        std::fs::write(a.join("f.txt"), b"a").expect("write");
        std::fs::write(outside.join("o.txt"), b"o").expect("write");
        let mut be = two_drive_backend(&a, &b);
        for bad in [
            "\\\\?\\C:\\f.txt",
            "\\?\\C:\\f.txt",
            "C:\\f.txt",
            "a\0b",
            "/../o.txt",
            "..\\..\\o.txt",
            "\\f.txt\\..\\..\\o.txt",
            "\\.\\..\\o.txt",
        ] {
            assert_ne!(create_status(&mut be, 1, bad), 0, "{bad:?}");
        }
        assert_eq!(create_status(&mut be, 1, "\\f.txt"), 0);
        assert_eq!(
            create_status(&mut be, 1, "/f.txt"),
            0,
            "xrdp spells paths with /"
        );

        // The root is pinned by descriptor: replacing the path with a symlink to another
        // folder after activation does not redirect the share.
        let moved = a.with_extension("moved");
        std::fs::rename(&a, &moved).expect("rename");
        symlink(&outside, &a).expect("symlink");
        assert_eq!(
            create_status(&mut be, 1, "\\f.txt"),
            0,
            "still the old folder"
        );
        assert_ne!(
            create_status(&mut be, 1, "\\o.txt"),
            0,
            "not the swapped-in folder"
        );
    }

    #[test]
    fn failed_or_stale_stage_ops_never_error() {
        let reg = Arc::new(Mutex::new(Registry::new()));
        let be = DispatchBackend::new(Arc::clone(&reg), Arc::new(AtomicBool::new(false)));
        let mut rdpdr = Rdpdr::new(Box::new(be), "T".into());
        // A failing operation is logged and swallowed.
        let out = apply_op(&mut rdpdr, Some(&reg), |_| {
            Err(ironrdp_pdu::pdu_other_err!("boom"))
        });
        assert!(out.is_empty());
        // An unknown device id fails inside the channel; still no error.
        let out = apply_op(&mut rdpdr, Some(&reg), |r| r.remove_drive(77));
        assert!(out.is_empty());
        // A command queued for another connection does not run.
        let other = Arc::new(Mutex::new(Registry::new()));
        let mut ran = false;
        let _ = apply_op(&mut rdpdr, Some(&other), |_| {
            ran = true;
            Ok(Vec::new())
        });
        assert!(!ran, "stale command must be dropped");
    }

    fn mnt(dev: &str, mp: &str, fs: &str) -> MountEntry {
        MountEntry {
            dev: dev.into(),
            root: "/".into(),
            mount_point: PathBuf::from(mp),
            fstype: fs.into(),
        }
    }

    #[test]
    fn watcher_scan_announces_removes_and_reannounces() {
        let table = Arc::new(Mutex::new(vec![mnt("8:1", "/media/usb", "vfat")]));
        let t2 = Arc::clone(&table);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let stop = Arc::new(AtomicBool::new(false));
        let reg = Arc::new(Mutex::new(Registry::new()));
        let mut w = Watcher {
            registry: Arc::clone(&reg),
            stop: Arc::clone(&stop),
            tx,
            home: None,
            known: HashMap::new(),
            read: Box::new(move || lock(&t2).clone()),
            is_dir: |_| true,
        };
        let count = |rx: &mut tokio::sync::mpsc::UnboundedReceiver<SessionInput>| {
            let mut n = 0;
            while rx.try_recv().is_ok() {
                n += 1;
            }
            n
        };
        assert!(w.scan());
        assert_eq!(count(&mut rx), 1, "new stick announced");
        assert_eq!(lock(&reg).drives.len(), 1);
        assert!(w.scan());
        assert_eq!(count(&mut rx), 0, "unchanged table: nothing");

        // Another device at the same path: removal plus announcement.
        *lock(&table) = vec![mnt("8:17", "/media/usb", "vfat")];
        assert!(w.scan());
        assert_eq!(count(&mut rx), 2);
        assert_eq!(lock(&reg).drives.len(), 1);

        // Network mounts and non-removable locations are ignored.
        lock(&table).push(mnt("0:50", "/mnt/nas", "nfs4"));
        lock(&table).push(mnt("8:33", "/srv/data", "ext4"));
        assert!(w.scan());
        assert_eq!(count(&mut rx), 0);

        // Unmount frees the name immediately and queues one removal.
        lock(&table).clear();
        assert!(w.scan());
        assert_eq!(count(&mut rx), 1);
        assert!(lock(&reg).drives.is_empty());

        // Once the connection is gone the watcher stops instead of sending.
        *lock(&table) = vec![mnt("8:1", "/media/usb", "vfat")];
        stop.store(true, Ordering::Relaxed);
        assert!(!w.scan());
        assert_eq!(count(&mut rx), 0);
    }

    #[test]
    fn drive_cap_is_enforced() {
        let mut reg = Registry::new();
        for i in 0..MAX_DRIVES {
            assert!(reg.alloc(PathBuf::from(format!("/x/{i}")), "d").is_some());
        }
        assert!(reg.alloc(PathBuf::from("/x/extra"), "d").is_none());
    }
}
