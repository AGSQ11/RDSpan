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
//! Not provided: smart cards, serial/parallel ports and USB (see `docs/ARCHITECTURE.md`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ironrdp_core::impl_as_any;
use ironrdp_pdu::PduResult;
use ironrdp_rdpdr::pdu::efs::{
    DEFAULT_PRINTER_DRIVER_NAME, DeviceControlRequest, DeviceIoRequest, NtStatus, PrinterIoRequest,
    ServerDeviceAnnounceResponse, ServerDriveIoRequest,
};
use ironrdp_rdpdr::pdu::esc::{ScardCall, ScardIoCtlCode};
use ironrdp_rdpdr::{Rdpdr, RdpdrBackend, RdpdrPrinter};
use ironrdp_rdpdr_native::backend::NixRdpdrBackend;
use ironrdp_rdpdr_native::printer::PrintTarget;
use ironrdp_session::SessionErrorExt as _;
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
/// Poll period of the mount watcher when `/proc/self/mounts` is not pollable.
const WATCH_PERIOD: Duration = Duration::from_secs(2);
/// Upper bound for one `lpstat` call.
const LPSTAT_TIMEOUT: Duration = Duration::from_secs(4);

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
    if PSEUDO_FS.contains(&m.fstype.as_str()) {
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

/// Make `name` unique (case-insensitively, like Windows) against `taken` by appending
/// `_2`, `_3`, ...; the suffix is kept within [`MAX_DRIVE_NAME`].
pub fn unique_name(name: &str, taken: &HashSet<String>) -> String {
    if !taken.contains(&name.to_lowercase()) {
        return name.to_owned();
    }
    for n in 2u32.. {
        let suffix = format!("_{n}");
        let keep = MAX_DRIVE_NAME.saturating_sub(suffix.chars().count());
        let base: String = name.chars().take(keep).collect();
        let cand = format!("{base}{suffix}");
        if !taken.contains(&cand.to_lowercase()) {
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
        if self.next_id >= PRINTER_ID_BASE {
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

/// Expand a leading `~` and canonicalise; `None` (with a log line) when it is not an
/// existing directory (this is where Windows-style `C:\` entries of an `.rdp` file fall
/// out).
fn resolve_folder(entry: &str, home: Option<&Path>) -> Option<PathBuf> {
    let e = entry.trim();
    let expanded = match (e.strip_prefix("~/"), e, home) {
        (Some(rest), _, Some(h)) => h.join(rest),
        (None, "~", Some(h)) => h.to_path_buf(),
        _ => PathBuf::from(e),
    };
    match expanded.canonicalize() {
        Ok(p) if p.is_dir() => Some(p),
        Ok(_) => {
            warn!(entry = e, "drive entry is not a directory; not redirected");
            None
        }
        Err(err) => {
            warn!(entry = e, error = %err, "drive entry not usable; not redirected");
            None
        }
    }
}

/// Core of [`resolve_drives`] with the mount table and home directory injected.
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
            paths.extend(real_mounts(mounts).into_iter().map(|m| m.mount_point));
        }
        RedirectDrives::List(list) => {
            for e in list {
                if e.eq_ignore_ascii_case("DynamicDrives") {
                    hotplug = true;
                } else if !e.trim().is_empty()
                    && let Some(p) = resolve_folder(e, home)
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

/// Resolve `setting` against the live mount table and the user's home directory.
pub fn resolve_drives(setting: &RedirectDrives) -> DrivePlan {
    let home = home_dir();
    plan_drives(setting, &read_mounts(), home.as_deref())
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

fn new_drive_backend(path: &Path) -> Option<NixRdpdrBackend> {
    match path.to_str() {
        Some(s) => Some(NixRdpdrBackend::new(s.to_owned())),
        None => {
            warn!(path = %path.display(), "drive path is not valid UTF-8; not redirected");
            None
        }
    }
}

/// [`RdpdrBackend`] that routes every IRP to the native backend of its device id.
#[derive(Debug)]
pub struct DispatchBackend {
    drives: HashMap<u32, NixRdpdrBackend>,
    printers: HashMap<u32, NixRdpdrBackend>,
    registry: Arc<Mutex<Registry>>,
    /// Set on drop so the mount watcher thread of this connection ends.
    stop: Arc<AtomicBool>,
}

impl_as_any!(DispatchBackend);

impl DispatchBackend {
    fn new(registry: Arc<Mutex<Registry>>, stop: Arc<AtomicBool>) -> Self {
        Self {
            drives: HashMap::new(),
            printers: HashMap::new(),
            registry,
            stop,
        }
    }

    /// Create the per-drive backend for `id` from the registry.
    fn activate(&mut self, id: u32) -> PduResult<()> {
        if self.drives.contains_key(&id) {
            return Ok(());
        }
        let path = lock(&self.registry).drives.get(&id).map(|d| d.path.clone());
        let backend = path
            .as_deref()
            .and_then(new_drive_backend)
            .ok_or_else(|| ironrdp_pdu::pdu_other_err!("unknown or unusable drive device id"))?;
        self.drives.insert(id, backend);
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
        Ok(msgs)
    }

    fn handle_server_device_announce_response(
        &mut self,
        pdu: ServerDeviceAnnounceResponse,
    ) -> PduResult<()> {
        let ok = pdu.result_code == NtStatus::SUCCESS;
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
            }
        }
        Ok(())
    }

    fn handle_scard_call(
        &mut self,
        _req: DeviceControlRequest<ScardIoCtlCode>,
        _call: ScardCall,
    ) -> PduResult<Vec<SvcMessage>> {
        // Smart cards are not announced by this module.
        Ok(Vec::new())
    }

    fn handle_drive_io_request(&mut self, req: ServerDriveIoRequest) -> PduResult<Vec<SvcMessage>> {
        let id = drive_io_device_id(&req);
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
        Ok(out)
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

/// Run `prog args`, returning stdout when it exits 0 within `timeout`.
fn run_capture(prog: &str, args: &[&str], timeout: Duration) -> Option<String> {
    let mut child = Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                if !st.success() {
                    return None;
                }
                let mut s = String::new();
                if let Some(mut o) = child.stdout.take() {
                    use std::io::Read as _;
                    o.read_to_string(&mut s).ok()?;
                }
                return Some(s);
            }
            Ok(None) if start.elapsed() < timeout => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Enumerate CUPS destinations. `None` when `lpstat` is missing, cupsd is not reachable
/// or fails (then nothing is redirected).
pub fn cups_printers() -> Option<CupsPrinters> {
    let names = parse_lpstat_e(&run_capture("lpstat", &["-e"], LPSTAT_TIMEOUT)?);
    let default = run_capture("lpstat", &["-d"], LPSTAT_TIMEOUT)
        .as_deref()
        .and_then(parse_lpstat_d);
    Some(CupsPrinters { names, default })
}

// ---------------------------------------------------------------------------------
// Channel construction
// ---------------------------------------------------------------------------------

/// Everything the hot-plug watcher needs.
struct Watcher {
    registry: Arc<Mutex<Registry>>,
    stop: Arc<AtomicBool>,
    tx: tokio::sync::mpsc::UnboundedSender<SessionInput>,
    home: Option<PathBuf>,
    /// Mount points already known (announced: `Some(id)`, ignored: `None`).
    known: HashMap<PathBuf, Option<u32>>,
}

fn stage_cmd(
    f: impl FnOnce(&mut Rdpdr) -> PduResult<Vec<SvcMessage>> + Send + 'static,
) -> SessionInput {
    SessionInput::Internal(InternalCommand::WithStage(Box::new(move |stage| {
        let Some(rdpdr) = stage.get_svc_processor_mut::<Rdpdr>() else {
            return Ok(Vec::new());
        };
        let msgs =
            f(rdpdr).map_err(|e| ironrdp_session::SessionError::reason("rdpdr", format!("{e}")))?;
        if msgs.is_empty() {
            return Ok(Vec::new());
        }
        stage.process_svc_processor_messages(SvcProcessorMessages::<Rdpdr>::from(msgs))
    })))
}

impl Watcher {
    fn removable_now(&self) -> Vec<MountEntry> {
        let mut v: Vec<MountEntry> = real_mounts(&read_mounts())
            .into_iter()
            .filter(|m| is_removable_location(&m.mount_point))
            .collect();
        v.retain(|m| m.mount_point.is_dir());
        v
    }

    /// One scan; `false` when the session is gone.
    fn scan(&mut self) -> bool {
        let now = self.removable_now();
        let present: HashSet<&PathBuf> = now.iter().map(|m| &m.mount_point).collect();
        let gone: Vec<PathBuf> = self
            .known
            .keys()
            .filter(|p| is_removable_location(p) && !present.contains(p))
            .cloned()
            .collect();
        for p in gone {
            if let Some(Some(id)) = self.known.remove(&p) {
                debug!(path = %p.display(), id, "drive unmounted; removing");
                let reg = Arc::clone(&self.registry);
                let sent = self.tx.send(stage_cmd(move |r| {
                    let m = r.remove_drive(id);
                    lock(&reg).drives.remove(&id);
                    m
                }));
                if sent.is_err() {
                    return false;
                }
            } else {
                self.known.remove(&p);
            }
        }
        for m in &now {
            if self.known.contains_key(&m.mount_point) {
                continue;
            }
            let name = drive_name_for(&m.mount_point, self.home.as_deref());
            let alloc = lock(&self.registry).alloc(m.mount_point.clone(), &name);
            let Some((id, name)) = alloc else {
                warn!("out of RDPDR device ids; drive not redirected");
                self.known.insert(m.mount_point.clone(), None);
                continue;
            };
            info!(path = %m.mount_point.display(), id, %name, "new drive; announcing");
            self.known.insert(m.mount_point.clone(), Some(id));
            let reg = Arc::clone(&self.registry);
            let sent = self.tx.send(stage_cmd(move |r| {
                let res = r.add_dynamic_drive(id, name);
                if res.is_err() {
                    lock(&reg).drives.remove(&id);
                }
                res
            }));
            if sent.is_err() {
                return false;
            }
        }
        true
    }

    fn run(mut self) {
        let mounts = std::fs::File::open("/proc/self/mounts").ok();
        while !self.stop.load(Ordering::Relaxed) {
            if let Some(f) = &mounts {
                wait_mounts_changed(f, WATCH_PERIOD);
            } else {
                std::thread::sleep(WATCH_PERIOD);
            }
            if self.stop.load(Ordering::Relaxed) || !self.scan() {
                break;
            }
        }
        debug!("rdpdr mount watcher stopped");
    }
}

/// Block until the mount table changes or `timeout` elapses.
fn wait_mounts_changed(f: &std::fs::File, timeout: Duration) {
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
    } else if r < 0 {
        std::thread::sleep(timeout);
    }
}

/// Build the RDPDR channel for the session, or `None` when neither drives nor printers
/// are configured (or found). Starts the hot-plug watcher when requested.
pub fn build_rdpdr(ctx: &EngineContext) -> Option<Rdpdr> {
    let s = &ctx.settings;
    let plan = resolve_drives(&s.drives_to_redirect);
    let printers = if s.redirect_printers {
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
    if plan.initial.is_empty() && !plan.hotplug && printers.is_none() {
        return None;
    }

    let registry = Arc::new(Mutex::new(Registry::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let mut backend = DispatchBackend::new(Arc::clone(&registry), Arc::clone(&stop));

    let mut drives = Vec::new();
    for (path, name) in &plan.initial {
        let Some((id, name)) = lock(&registry).alloc(path.clone(), name) else {
            break;
        };
        if backend.activate(id).is_err() {
            lock(&registry).drives.remove(&id);
            continue;
        }
        info!(path = %path.display(), id, %name, "redirecting drive");
        drives.push((id, name));
    }

    let mut rdpdr_printers = Vec::new();
    if let Some(p) = &printers {
        for (id, name) in (PRINTER_ID_BASE..).zip(&p.names) {
            backend.printers.insert(
                id,
                NixRdpdrBackend::new(String::new())
                    .with_printer(id, PrintTarget::Printer(name.clone())),
            );
            let is_default = p.default.as_deref() == Some(name.as_str());
            info!(%name, id, is_default, "redirecting printer");
            rdpdr_printers.push(
                RdpdrPrinter::new(id, name.clone(), DEFAULT_PRINTER_DRIVER_NAME.to_owned())
                    .with_default(is_default),
            );
        }
    }

    let mut rdpdr = Rdpdr::new(Box::new(backend), client_name());
    if !drives.is_empty() || plan.hotplug {
        rdpdr = rdpdr.with_drives(Some(drives.clone()));
    }
    for pr in rdpdr_printers {
        rdpdr = rdpdr.with_redirected_printer(pr);
    }

    if plan.hotplug {
        let home = home_dir();
        let mut known: HashMap<PathBuf, Option<u32>> = plan
            .initial
            .iter()
            .zip(&drives)
            .map(|((p, _), (id, _))| (p.clone(), Some(*id)))
            .collect();
        // `DynamicDrives` alone means "drives connected later": what is mounted now stays
        // local.
        for m in real_mounts(&read_mounts()) {
            known.entry(m.mount_point).or_insert(None);
        }
        let w = Watcher {
            registry,
            stop,
            tx: ctx.session_tx.clone(),
            home,
            known,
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
            [
                "/",
                "/home",
                "/media/tmpusb",
                "/mnt/nas",
                "/run/media/me/My Stick"
            ]
        );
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
        let long = "b".repeat(MAX_DRIVE_NAME);
        taken.insert(long.to_lowercase());
        assert_eq!(unique_name(&long, &taken).chars().count(), MAX_DRIVE_NAME);
    }

    #[test]
    fn plan_all_list_dynamic() {
        let all = parse_mountinfo(SAMPLE);
        let home = Path::new("/home/me");
        let p = plan_drives(&RedirectDrives::All, &all, Some(home));
        assert!(p.hotplug);
        let names: Vec<&str> = p.initial.iter().map(|d| d.1.as_str()).collect();
        assert_eq!(
            names,
            ["home", "root", "home_2", "tmpusb", "nas", "My Stick"]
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
    fn lpstat_parsing() {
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
}
