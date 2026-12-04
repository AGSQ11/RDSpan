//! Drive redirection on Windows over the RDPDR static channel ("Local devices and
//! resources" in mstsc), through the native backend of `ironrdp-rdpdr-native`
//! (`WindowsRdpdrBackendFactory`). Only drives are redirected here; printers, serial ports
//! and smart cards are not wired up in RDSpan on Windows yet (upstream supports them; see
//! [`super::devices`], which tells the settings dialog to disable those controls).
//!
//! # Design
//!
//! * [`super::devices::plan_windows_drives`] reads `drivestoredirect` (pure, unit tested on
//!   every host): drive letters (`C:\`), folders (`C:\Users\me\Docs`), `*` and
//!   `DynamicDrives`.
//! * Letters are registered with `WindowsRdpdrBackendFactory::with_logical_drives` (device
//!   ids 1 to 26, announced name `C:`); folders are `RedirectedDrive`s from id
//!   `FIRST_NAMED_DRIVE_DEVICE_ID`. All file I/O is done by the upstream crate.
//! * Hot plug (`*`, `DynamicDrives`): a `LogicalDriveWatcher` (hidden window receiving
//!   `WM_DEVICECHANGE`, plus a 2 s `GetLogicalDrives` poll for network drives) reports
//!   arrivals and removals, which are announced with [`Rdpdr::add_dynamic_drive`] and
//!   [`Rdpdr::remove_drive`] through [`InternalCommand::WithStage`]. [`WatchedBackend`]
//!   owns the watcher so it stops with the connection, and drops it on a plain thread
//!   (the upstream `Drop` joins the watcher thread, which may sit in a call on a dead
//!   network drive).
//! * Deferred requests (directory change notifications, waiting locks) finish on upstream
//!   worker threads and are only collected by `Rdpdr::poll_deferred_messages`, which has no
//!   wake-up callback. A small thread per connection ([`spawn_deferred_poller`]) queues that
//!   call every [`DEFERRED_POLL_INTERVAL`] until the connection is gone.
//! * The session loop drops internal commands queued while the connection is being made,
//!   so a drive plugged in during the handshake is not announced by the watcher's command.
//!   On the first logon the backend therefore queues a catch-up ([`resync_command`]) that
//!   announces the selected, mapped drives it was not built with and removes the built ones that are gone.
//!
//! # Path confinement (upstream behaviour, read from `ironrdp-rdpdr-native` 0.9.0)
//!
//! Server paths are validated before use (no `..`, `.`, rooted or UNC forms, DOS device
//! names, stream syntax limited to the last component) and opened one component at a time
//! relative to the share's root, never joined into a host path. Reparse points (symbolic
//! links and junctions) are not traversed, so, like the Linux code, links inside a share
//! are not followed. Upstream only parses the folder into an NT path when the share is
//! created (`RedirectedDrive::new` makes no file system call); each access then opens the
//! whole root path with `OBJ_DONT_REPARSE`, so a reparse point in ANY component of the
//! path (for example the `OneDrive` folder of Windows 11, a junction, a volume mount
//! folder) makes every access fail. [`prepare`] therefore validates each folder up front,
//! on a blocking thread: it must be an existing directory, neither it nor any parent below
//! the drive root may be a reparse point, and the folder limit applies. Other folders are
//! skipped with a warning and kept in [`RdpdrPlan::skipped`]. The server-side confinement
//! itself is done by upstream on every access. UNC roots are not supported.
//!
//! This module is compile-checked only; it has not run on a Windows host.

use std::path::Path;
use std::sync::{Arc, Weak};
use std::time::Duration;

use ironrdp_core::impl_as_any;
use ironrdp_pdu::PduResult;
use ironrdp_rdpdr::pdu::efs::{
    AnyIoCtlCode, DecodedDeviceControlRequest, DeviceControlRequest, DeviceIoRequest, NtStatus,
    PrinterIoRequest, ServerDeviceAnnounceResponse, ServerDriveIoRequest,
};
use ironrdp_rdpdr::pdu::esc::{ScardCall, ScardIoCtlCode};
use ironrdp_rdpdr::pdu::esp::PortIoRequest;
use ironrdp_rdpdr::{Rdpdr, RdpdrBackend, RdpdrBackendFactory};
use ironrdp_rdpdr_native::{
    FIRST_NAMED_DRIVE_DEVICE_ID, LogicalDrive, LogicalDriveChange, LogicalDriveSelection,
    LogicalDriveWatcher, RedirectedDrive, WindowsRdpdrBackendFactory,
};
use ironrdp_svc::{SvcMessage, SvcProcessorMessages};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use super::channels::{EngineContext, InternalCommand, SessionInput};
use super::config::client_name;
use super::devices::{
    DEFERRED_POLL_INTERVAL, DeviceSupport, PollTicker, SkippedFolder, WinFolder, WindowsDrivePlan,
    apply_folder_check, explicitly_requested_unsupported, merge_drive_results, plan_windows_drives,
    reparse_ancestor, unannounced_drive_ids, vanished_drive_ids,
};
use crate::settings::ConnectionSettings;

/// Overall deadline of the folder checks in [`prepare`] (a hung network share must not
/// stall the connection).
const PREPARE_DEADLINE: Duration = Duration::from_secs(5);

/// `FILE_ATTRIBUTE_REPARSE_POINT`.
const REPARSE_POINT: u32 = 0x400;

/// Result of [`prepare`]; [`build_rdpdr`] only consumes it.
#[derive(Debug, Clone, Default)]
pub struct RdpdrPlan {
    drives: WindowsDrivePlan,
    /// Letters selected for redirection. `LogicalDriveSelection` is a handle on shared
    /// state (an `Arc` of an atomic mask), so the clones given to the backend factory and
    /// to the watcher see each other's changes. `prepare` runs once per session and the
    /// plan is reused by every connection, so a drive that arrived earlier is announced
    /// again after an automatic reconnect.
    selection: LogicalDriveSelection,
    /// Folder shares that passed the up-front checks (ids from
    /// `FIRST_NAMED_DRIVE_DEVICE_ID`, in the order of `drives.folders`). Upstream opens the
    /// root again on every access.
    folder_drives: Vec<RedirectedDrive>,
    /// Folders that were not redirected and why, kept so the UI can show them later.
    #[expect(dead_code, reason = "kept for a UI that lists skipped folders")]
    pub skipped: Vec<SkippedFolder>,
}

/// Why a folder cannot be served, or its share. Runs blocking file system calls (the
/// caller applies the deadline).
fn check_folder(id: u32, f: &WinFolder) -> Result<RedirectedDrive, String> {
    use std::os::windows::fs::MetadataExt;
    let path = Path::new(&f.path);
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_attributes() & REPARSE_POINT != 0 => {
            return Err("it is a symbolic link or junction".to_owned());
        }
        Ok(m) if !m.file_type().is_dir() => return Err("it is not a directory".to_owned()),
        Ok(_) => {}
        Err(err) => return Err(format!("it cannot be read: {err}")),
    }
    // Upstream opens the whole root path without following reparse points on every
    // access, so a reparse point in any parent below the drive root (OneDrive folder,
    // junction, volume mount folder) would make every access fail. A parent that cannot
    // be read is left to upstream.
    let parents: Vec<(String, bool)> = path
        .ancestors()
        .skip(1)
        .filter(|a| a.parent().is_some())
        .filter_map(|a| {
            let m = std::fs::symlink_metadata(a).ok()?;
            Some((
                a.display().to_string(),
                m.file_attributes() & REPARSE_POINT != 0,
            ))
        })
        .collect();
    if let Some(parent) = reparse_ancestor(&parents) {
        warn!(entry = %f.path, %parent, "drive folder is below a reparse point");
        return Err(format!(
            "{parent} is a reparse point (symbolic link, junction or similar, such as the OneDrive folder) and cannot be served below"
        ));
    }
    RedirectedDrive::new(id, f.name.clone(), &f.path, false)
        .map_err(|e| format!("the path is not accepted: {e}"))
}

/// Check the folders one by one: those that can be served with their opened share, and
/// those skipped with the reason.
fn check_folders(
    folders: Vec<WinFolder>,
) -> (Vec<WinFolder>, Vec<SkippedFolder>, Vec<RedirectedDrive>) {
    let mut kept = Vec::new();
    let mut skipped = Vec::new();
    let mut drives = Vec::new();
    let mut ids = FIRST_NAMED_DRIVE_DEVICE_ID..;
    for f in folders {
        let id = ids.next().unwrap_or(FIRST_NAMED_DRIVE_DEVICE_ID);
        match check_folder(id, &f) {
            Ok(d) => {
                drives.push(d);
                kept.push(f);
            }
            Err(why) => {
                warn!(entry = %f.path, %why, "drive folder skipped; not redirected");
                skipped.push(SkippedFolder { path: f.path, why });
            }
        }
    }
    (kept, skipped, drives)
}

/// Read `drivestoredirect` and check the folders (blocking, off the async threads, 5 s
/// deadline: on expiry only the folders are dropped, drive letters stay). The runner calls
/// this right before building the connector. Logs once per connection when the settings
/// explicitly ask for a device that is not redirected on Windows yet.
pub async fn prepare(settings: &ConnectionSettings) -> RdpdrPlan {
    let asked = explicitly_requested_unsupported(settings, DeviceSupport::current());
    if asked.is_empty() {
        debug!("printers, ports and smart cards are not redirected in the Windows build yet");
    } else {
        warn!(
            devices = %asked.join(", "),
            "not redirected: not implemented in RDSpan on Windows yet"
        );
    }
    let mut drives = plan_windows_drives(&settings.drives_to_redirect);
    for (entry, why) in &drives.rejected {
        warn!(%entry, why, "drive entry not usable; not redirected");
    }
    if drives.over_limit > 0 {
        warn!(
            limit = super::devices::MAX_FOLDER_DRIVES,
            skipped = drives.over_limit,
            "folder limit reached; remaining folders not redirected"
        );
    }
    let mut folder_drives = Vec::new();
    let mut skipped = Vec::new();
    if !drives.folders.is_empty() {
        let folders = drives.folders.clone();
        let job = tokio::task::spawn_blocking(move || check_folders(folders));
        let checked = match tokio::time::timeout(PREPARE_DEADLINE, job).await {
            Ok(Ok((kept, skipped, ds))) => {
                folder_drives = ds;
                Some((kept, skipped))
            }
            Ok(Err(e)) => {
                warn!(error = %e, "folder check failed");
                None
            }
            Err(_) => {
                warn!("folder check timed out");
                None
            }
        };
        skipped = apply_folder_check(&mut drives, checked);
        if !skipped.is_empty() {
            warn!(
                skipped = skipped.len(),
                "folders not redirected; drive letters are kept"
            );
        }
    }
    let selection = LogicalDriveSelection::from_letters(drives.all, drives.letters.iter().copied());
    RdpdrPlan {
        drives,
        selection,
        folder_drives,
        skipped,
    }
}

// ---------------------------------------------------------------------------------
// Session commands
// ---------------------------------------------------------------------------------

/// Marks the backend of one connection, so a hot-plug command queued for an earlier
/// connection is dropped instead of being applied to the next one.
type ConnectionToken = Arc<()>;

/// Command for the session loop that runs `f` on the channel when `token` belongs to the
/// live backend. The queued closure holds the token only weakly (the allocation stays
/// valid while a `Weak` exists, so the pointer comparison is sound), so nothing queued or
/// stuck elsewhere keeps a dead connection alive. A failure is logged, never propagated: a
/// failed hot-plug must not end the session.
fn stage_cmd_for(
    token: &Weak<()>,
    f: impl FnOnce(&mut Rdpdr) -> PduResult<Vec<SvcMessage>> + Send + 'static,
) -> SessionInput {
    let token = Weak::clone(token);
    SessionInput::Internal(InternalCommand::WithStage(Box::new(move |stage| {
        let Some(rdpdr) = stage.get_svc_processor_mut::<Rdpdr>() else {
            debug!("rdpdr command dropped: the channel is not attached to the stage");
            return Ok(Vec::new());
        };
        let live = rdpdr
            .downcast_backend::<WatchedBackend>()
            .is_some_and(|b| Weak::ptr_eq(&Arc::downgrade(&b.token), &token));
        if !live {
            debug!("stale rdpdr command dropped");
            return Ok(Vec::new());
        }
        let msgs = match f(rdpdr) {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "rdpdr operation failed");
                Vec::new()
            }
        };
        if msgs.is_empty() {
            return Ok(Vec::new());
        }
        stage.process_svc_processor_messages(SvcProcessorMessages::<Rdpdr>::from(msgs))
    })))
}

// ---------------------------------------------------------------------------------
// Backend wrapper
// ---------------------------------------------------------------------------------

/// The upstream Windows backend plus the hot-plug watcher of this connection. Every
/// request goes to the inner backend; dropping this stops the watcher.
#[derive(Debug)]
struct WatchedBackend {
    inner: Box<dyn RdpdrBackend>,
    token: ConnectionToken,
    _watcher: Option<DropOnThread<LogicalDriveWatcher>>,
    /// Hot plug only: what to re-check once the user has logged on. Taken on first use.
    resync: Option<Resync>,
}

/// Catch-up for drives that arrived before the channel was attached to the active stage.
/// The session loop drops internal commands queued while the connection is being made, so
/// a drive plugged in during the handshake would never be announced on this connection
/// (the backend was built from the earlier snapshot, the shared selection already holds
/// the new letter, or still holds a letter that was ejected). After the logon the channel
/// is attached: [`resync_command`] announces what is selected and mapped now but was not
/// built in, and removes what was built in but is gone.
#[derive(Debug)]
struct Resync {
    tx: mpsc::UnboundedSender<SessionInput>,
    selection: LogicalDriveSelection,
    /// Device ids announced when the backend was built.
    built: Vec<u32>,
}

/// Command that brings the server in line with `selection`: announces the drives mapped now
/// that are not in `built`, and removes the drives in `built` that are not mapped now.
/// Announcing a live id is a no-op, so a drive the watcher announced meanwhile is not
/// announced twice; removing an id that is not registered is an upstream error that is only
/// logged. Each drive is handled on its own (see [`merge_drive_results`]): the upstream call
/// registers a drive before it returns its messages, so one failure must not drop the
/// messages of the others.
fn resync_command(
    token: &Weak<()>,
    selection: LogicalDriveSelection,
    built: Vec<u32>,
) -> SessionInput {
    stage_cmd_for(token, move |rdpdr| {
        let current: Vec<u32> = selection
            .mapped()
            .iter()
            .map(LogicalDrive::device_id)
            .collect();
        let mut results = Vec::new();
        for id in vanished_drive_ids(&current, &built) {
            let Some(d) = LogicalDrive::from_device_id(id) else {
                continue;
            };
            info!(drive = %d, id, "drive removed during the handshake; removing");
            results.push((id, rdpdr.remove_drive(id)));
        }
        for id in unannounced_drive_ids(&current, &built) {
            let Some(d) = LogicalDrive::from_device_id(id) else {
                continue;
            };
            info!(drive = %d, id, "drive arrived during the handshake; announcing");
            results.push((id, rdpdr.add_dynamic_drive(id, d.display_name())));
        }
        let (msgs, failed) = merge_drive_results(results);
        for (id, error) in failed {
            warn!(id, %error, "drive catch-up failed");
        }
        Ok(msgs)
    })
}

/// Drops its value on a plain thread. `LogicalDriveWatcher::drop` joins the watcher
/// thread, which may be blocked in a call on an unreachable network drive; that must not
/// stall the async thread that ends the connection.
#[derive(Debug)]
struct DropOnThread<T: Send + 'static>(Option<T>);

impl<T: Send + 'static> Drop for DropOnThread<T> {
    fn drop(&mut self) {
        if let Some(v) = self.0.take() {
            // If the thread cannot be started the closure, and with it `v`, is dropped here.
            let _ = std::thread::Builder::new()
                .name("rdspan-drive-watcher-stop".to_owned())
                .spawn(move || drop(v));
        }
    }
}

/// Queue `Rdpdr::poll_deferred_messages` for the session loop every
/// [`DEFERRED_POLL_INTERVAL`] while the connection of `token` lives. The thread holds only
/// a weak reference to the token, so it ends within one interval after the backend is
/// dropped (or at once when the session loop has gone and its receiver is dropped). It is
/// detached. Holding a sender does not keep the session loop alive: the loop ends on
/// `Disconnect` (the router sends one when the UI goes away), never on the channel
/// closing, because the engine context keeps a sender of its own for the whole run. Each tick is one queued closure that finds an empty queue in the
/// normal case.
fn spawn_deferred_poller(token: &ConnectionToken, tx: mpsc::UnboundedSender<SessionInput>) {
    let ticker = PollTicker::new(token);
    let spawned = std::thread::Builder::new()
        .name("rdspan-drive-poll".to_owned())
        .spawn(move || {
            let mut sent = true;
            loop {
                std::thread::sleep(DEFERRED_POLL_INTERVAL);
                let Some(live) = ticker.token(sent) else {
                    break;
                };
                let cmd = stage_cmd_for(&Arc::downgrade(&live), |r| r.poll_deferred_messages());
                drop(live);
                sent = tx.send(cmd).is_ok();
            }
        });
    if let Err(e) = spawned {
        warn!(error = %e, "cannot start the drive poller; change notifications will not arrive");
    }
}

impl_as_any!(WatchedBackend);

impl RdpdrBackend for WatchedBackend {
    fn supports_drive_security(&self) -> bool {
        self.inner.supports_drive_security()
    }

    fn reset(&mut self) -> PduResult<()> {
        self.inner.reset()
    }

    fn restore_drive(&mut self, device_id: u32) -> PduResult<()> {
        self.inner.restore_drive(device_id)
    }

    fn add_drive(&mut self, device_id: u32) -> PduResult<()> {
        self.inner.add_drive(device_id)
    }

    fn remove_drive(&mut self, device_id: u32) -> PduResult<Vec<SvcMessage>> {
        self.inner.remove_drive(device_id)
    }

    fn handle_server_device_announce_response(
        &mut self,
        pdu: ServerDeviceAnnounceResponse,
    ) -> PduResult<()> {
        // Only drives are announced by this module.
        if pdu.result_code == NtStatus::SUCCESS {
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
        self.inner.handle_server_device_announce_response(pdu)
    }

    fn handle_scard_call(
        &mut self,
        req: DeviceControlRequest<ScardIoCtlCode>,
        call: ScardCall,
    ) -> PduResult<Vec<SvcMessage>> {
        self.inner.handle_scard_call(req, call)
    }

    fn handle_drive_io_request(&mut self, req: ServerDriveIoRequest) -> PduResult<Vec<SvcMessage>> {
        self.inner.handle_drive_io_request(req)
    }

    fn handle_drive_device_control(
        &mut self,
        req: DecodedDeviceControlRequest<AnyIoCtlCode>,
    ) -> PduResult<Vec<SvcMessage>> {
        self.inner.handle_drive_device_control(req)
    }

    fn poll_deferred_messages(&mut self) -> PduResult<Vec<SvcMessage>> {
        self.inner.poll_deferred_messages()
    }

    fn handle_user_logged_on(&mut self, rdpdr: &mut Rdpdr) -> PduResult<Vec<SvcMessage>> {
        // `rdpdr` has no backend while this runs, so the catch-up is queued for the loop.
        if let Some(r) = self.resync.take() {
            let cmd = resync_command(&Arc::downgrade(&self.token), r.selection, r.built);
            let _ = r.tx.send(cmd);
        }
        self.inner.handle_user_logged_on(rdpdr)
    }

    fn handle_printer_io_request(&mut self, req: PrinterIoRequest) -> PduResult<Vec<SvcMessage>> {
        self.inner.handle_printer_io_request(req)
    }

    fn handle_port_io_request(&mut self, req: PortIoRequest) -> PduResult<Vec<SvcMessage>> {
        self.inner.handle_port_io_request(req)
    }

    fn reject_printer_write(&mut self, req: DeviceIoRequest) -> PduResult<Vec<SvcMessage>> {
        self.inner.reject_printer_write(req)
    }
}

// ---------------------------------------------------------------------------------
// Channel construction
// ---------------------------------------------------------------------------------

/// Build the RDPDR channel for the session from the prepared plan, or `None` when no drive
/// is to be redirected now or later. Starts the hot-plug watcher when requested.
pub fn build_rdpdr(ctx: &EngineContext) -> Option<Rdpdr> {
    let plan = &ctx.rdpdr;
    if plan.drives.is_empty() {
        return None;
    }

    for (d, f) in plan.folder_drives.iter().zip(&plan.drives.folders) {
        info!(path = %f.path, id = d.device_id(), name = %f.name, "redirecting drive");
    }
    let folders = plan.folder_drives.clone();
    let mut factory = match WindowsRdpdrBackendFactory::from_drives(folders) {
        Ok(f) => f,
        Err(e) => {
            warn!(error = %e, "cannot configure drive redirection");
            return None;
        }
    };
    if plan.drives.uses_letters() {
        factory = match factory.with_logical_drives(plan.selection.clone()) {
            Ok(f) => f,
            Err(e) => {
                warn!(error = %e, "cannot configure drive letters");
                return None;
            }
        };
    }
    factory = factory.with_dynamic_drives(plan.drives.dynamic);
    let product = match factory.build_rdpdr_backend() {
        Ok(p) => p,
        Err(e) => {
            warn!(error = %e, "cannot build the drive backend");
            return None;
        }
    };
    let (backend, initial) = product.into_parts();
    let initial: Vec<(u32, String)> = initial
        .into_iter()
        .map(ironrdp_rdpdr::RdpdrDrive::into_parts)
        .collect();
    for (id, name) in &initial {
        if *id < FIRST_NAMED_DRIVE_DEVICE_ID {
            info!(id, %name, "redirecting drive");
        }
    }
    if initial.is_empty() && !plan.drives.dynamic {
        debug!("no selected drive is mapped; drive redirection skipped");
        return None;
    }

    let token: ConnectionToken = Arc::new(());
    let watcher = plan.drives.dynamic.then(|| {
        let tx = ctx.session_tx.clone();
        // Weak: a watcher stuck on a dead network drive outlives the connection (it is
        // dropped on a detached thread) and must not keep the token, and with it the
        // poller, alive.
        let t = Arc::downgrade(&token);
        LogicalDriveWatcher::spawn(plan.selection.clone(), move |change| {
            if t.upgrade().is_none() {
                return true; // connection gone: nothing to announce
            }
            let cmd = match change {
                LogicalDriveChange::Arrived(d) => {
                    info!(drive = %d, id = d.device_id(), "new drive; announcing");
                    stage_cmd_for(&t, move |r| {
                        r.add_dynamic_drive(d.device_id(), d.display_name())
                    })
                }
                LogicalDriveChange::Removed(d) => {
                    debug!(drive = %d, id = d.device_id(), "drive removed; removing");
                    stage_cmd_for(&t, move |r| r.remove_drive(d.device_id()))
                }
            };
            tx.send(cmd).is_ok()
        })
        .map_err(|e| warn!(error = %e, "cannot start the drive watcher; drives will not hot-plug"))
        .ok()
    });
    spawn_deferred_poller(&token, ctx.session_tx.clone());
    let watcher = watcher.flatten();
    let resync = watcher.is_some().then(|| Resync {
        tx: ctx.session_tx.clone(),
        selection: plan.selection.clone(),
        built: initial.iter().map(|(id, _)| *id).collect(),
    });
    let backend = WatchedBackend {
        inner: backend,
        token,
        _watcher: watcher.map(|w| DropOnThread(Some(w))),
        resync,
    };
    Some(Rdpdr::new(Box::new(backend), client_name()).with_drives(Some(initial)))
}
