//! Drive redirection on Windows over the RDPDR static channel ("Local devices and
//! resources" in mstsc), through the native backend of `ironrdp-rdpdr-native`
//! (`WindowsRdpdrBackendFactory`). Only drives are redirected here; printers, serial ports
//! and smart cards are not (see [`super::devices`], which also supplies the notice the UI
//! shows for them).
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
//!   owns the watcher so it stops with the connection.
//!
//! # Path confinement (upstream behaviour, read from `ironrdp-rdpdr-native` 0.9.0)
//!
//! Server paths are validated before use (no `..`, `.`, rooted or UNC forms, DOS device
//! names, stream syntax limited to the last component) and opened one component at a time
//! relative to the share's root handle, never joined into a host path. Reparse points
//! (symbolic links and junctions) are not traversed, so, like the Linux code, links inside
//! a share are not followed. A share root that is itself a reparse point is refused when
//! it is opened, which is why [`prepare`] skips such folders. UNC roots are not supported.
//!
//! This module is compile-checked only; it has not run on a Windows host.

use std::path::Path;
use std::sync::Arc;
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
    FIRST_NAMED_DRIVE_DEVICE_ID, LogicalDriveChange, LogicalDriveSelection, LogicalDriveWatcher,
    RedirectedDrive, WindowsRdpdrBackendFactory,
};
use ironrdp_svc::{SvcMessage, SvcProcessorMessages};
use tracing::{debug, info, warn};

use super::channels::{EngineContext, InternalCommand, SessionInput};
use super::config::client_name;
use super::devices::{WindowsDrivePlan, plan_windows_drives, platform_unsupported_notice};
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
    /// Letters selected for redirection. Shared by every connection of this session so a
    /// drive that arrived earlier is announced again after an automatic reconnect.
    selection: LogicalDriveSelection,
}

/// Keep the folders that exist and can be served: a directory, not a reparse point (the
/// upstream backend refuses to open those as a share root).
fn usable_folders(plan: &mut WindowsDrivePlan) {
    use std::os::windows::fs::MetadataExt;
    plan.folders.retain(|f| {
        match std::fs::symlink_metadata(Path::new(&f.path)) {
            Ok(m) if m.file_type().is_dir() && m.file_attributes() & REPARSE_POINT == 0 => true,
            Ok(m) if m.file_attributes() & REPARSE_POINT != 0 => {
                warn!(entry = %f.path, "drive entry is a symbolic link or junction; not redirected");
                false
            }
            Ok(_) => {
                warn!(entry = %f.path, "drive entry is not a directory; not redirected");
                false
            }
            Err(err) => {
                warn!(entry = %f.path, error = %err, "drive entry not usable; not redirected");
                false
            }
        }
    });
}

/// Read `drivestoredirect`, check the folders (blocking, off the async threads, 5 s
/// deadline: on expiry nothing is redirected) and warn once about devices this platform
/// cannot redirect. The runner calls this right before building the connector.
pub async fn prepare(settings: &ConnectionSettings) -> RdpdrPlan {
    if let Some(notice) = platform_unsupported_notice(settings) {
        warn!("{notice}");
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
    if !drives.folders.is_empty() {
        let job = tokio::task::spawn_blocking(move || {
            usable_folders(&mut drives);
            drives
        });
        drives = match tokio::time::timeout(PREPARE_DEADLINE, job).await {
            Ok(Ok(d)) => d,
            Ok(Err(e)) => {
                warn!(error = %e, "drive discovery failed; no drives redirected");
                return RdpdrPlan::default();
            }
            Err(_) => {
                warn!("drive discovery timed out; no drives redirected");
                return RdpdrPlan::default();
            }
        };
    }
    let selection = LogicalDriveSelection::from_letters(drives.all, drives.letters.iter().copied());
    RdpdrPlan { drives, selection }
}

// ---------------------------------------------------------------------------------
// Session commands
// ---------------------------------------------------------------------------------

/// Marks the backend of one connection, so a hot-plug command queued for an earlier
/// connection is dropped instead of being applied to the next one.
type ConnectionToken = Arc<()>;

/// Command for the session loop that runs `f` on the channel when `token` belongs to the
/// live backend. A failure is logged, never propagated: a failed hot-plug must not end the
/// session.
fn stage_cmd_for(
    token: &ConnectionToken,
    f: impl FnOnce(&mut Rdpdr) -> PduResult<Vec<SvcMessage>> + Send + 'static,
) -> SessionInput {
    let token = Arc::clone(token);
    SessionInput::Internal(InternalCommand::WithStage(Box::new(move |stage| {
        let Some(rdpdr) = stage.get_svc_processor_mut::<Rdpdr>() else {
            return Ok(Vec::new());
        };
        let live = rdpdr
            .downcast_backend::<WatchedBackend>()
            .is_some_and(|b| Arc::ptr_eq(&b.token, &token));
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
    _watcher: Option<LogicalDriveWatcher>,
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

    let mut folders = Vec::new();
    for (id, f) in (FIRST_NAMED_DRIVE_DEVICE_ID..).zip(&plan.drives.folders) {
        match RedirectedDrive::new(id, f.name.clone(), &f.path, false) {
            Ok(d) => {
                info!(path = %f.path, id, name = %f.name, "redirecting drive");
                folders.push(d);
            }
            Err(e) => warn!(path = %f.path, error = %e, "drive entry refused; not redirected"),
        }
    }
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
        let t = Arc::clone(&token);
        LogicalDriveWatcher::spawn(plan.selection.clone(), move |change| {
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
    let backend = WatchedBackend {
        inner: backend,
        token,
        _watcher: watcher.flatten(),
    };
    Some(Rdpdr::new(Box::new(backend), client_name()).with_drives(Some(initial)))
}
