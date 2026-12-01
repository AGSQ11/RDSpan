//! RemoteApp (RAIL, [MS-RDPERP]): a single remote program whose windows appear as
//! individual local windows, as mstsc does with `remoteapplicationmode:i:1`.
//!
//! # Layout
//!
//! | module | role |
//! |---|---|
//! | `events` | UI contract: [`RailEvent`], [`RailCommand`], the window model |
//! | `processor` | the RAIL static channel state machine ([`RailProcessor`]) |
//! | `tracker` | merges window orders into complete [`RailWindow`] snapshots |
//! | `icon` | `TS_ICON_INFO` to RGBA |
//!
//! # Data flow
//!
//! * The RAIL static channel carries the handshake, program start, system commands and
//!   window move requests. [`RailProcessor`] answers the handshake by itself and queues
//!   [`RailEvent`]s.
//! * Window state (title, rectangle, style, icons, z-order) arrives as Windowing Alternate
//!   Secondary Drawing Orders on the graphics path. `session.rs` forwards them with
//!   [`forward_windowing_orders`]; pixels still arrive as ordinary desktop frames
//!   ([`super::EngineEvent::Frame`]) or, with the graphics pipeline, as window surfaces
//!   ([`forward_window_surfaces`] -> [`RailEvent::WindowSurface`]).
//! * After handling any server data, the session loop calls [`drain_events`] and emits the
//!   result. UI commands go through [`handle_command`].

use std::sync::{Arc, Mutex, Weak};

use ironrdp_connector::ClientConnector;
use ironrdp_session::ActiveStage;
use ironrdp_svc::SvcProcessorMessages;
use tracing::{debug, info};

mod events;
mod icon;
mod processor;
mod tracker;

pub use events::{
    RailCommand, RailEvent, RailExecResult, RailIcon, RailMinMax, RailMoveType, RailNotifyIcon,
    RailNotifyKind, RailRect, RailShowState, RailSurfaceUpdate, RailSysCommand, RailWindow, style,
};
pub use icon::{IconPixels, decode_icon};
pub use processor::{
    CLIENT_BUILD_NUMBER, CLIENT_STATUS_FLAGS, ExecRequest, RailConfig, RailProcessor,
};
pub use tracker::WindowTracker;

use super::EngineEvent;
use super::channels::EngineContext;
use crate::settings::ConnectionSettings;

/// Sessions (by settings allocation) whose RemoteApp program the server confirmed started.
static STARTED: Mutex<Vec<Weak<ConnectionSettings>>> = Mutex::new(Vec::new());

/// Whether the program of this session was already started. The settings `Arc` is shared by
/// all connection attempts of one session (including auto-reconnects), so a later attempt
/// for the same `Arc` is a reconnection: the program is already running there. A session
/// whose earlier attempt failed before the server confirmed Client Execute is not started.
fn already_started(settings: &Arc<ConnectionSettings>) -> bool {
    let Ok(mut started) = STARTED.lock() else {
        return false;
    };
    started.retain(|w| w.strong_count() > 0);
    started.iter().any(|w| w.as_ptr() == Arc::as_ptr(settings))
}

/// Record that the server answered Client Execute with OK for this session.
fn mark_started(session: &Weak<ConnectionSettings>) {
    let Ok(mut started) = STARTED.lock() else {
        return;
    };
    started.retain(|w| w.strong_count() > 0);
    if session.strong_count() > 0 && !started.iter().any(|w| w.as_ptr() == session.as_ptr()) {
        started.push(session.clone());
    }
}

/// Register the RAIL channel on `connector` (only in RemoteApp mode).
///
/// Client Execute is sent until the server confirmed it (`ExecResult` OK) once per session;
/// after an auto-reconnect of a started session the program is still running and the UI receives [`RailEvent::Reset`].
pub fn attach(connector: &mut ClientConnector, ctx: &EngineContext) {
    if !ctx.settings.remote_application_mode {
        return;
    }
    let size = connector.config.desktop_size;
    let reconnect = already_started(&ctx.settings);
    let mut cfg = RailConfig::new(&ctx.settings, (size.width, size.height), reconnect);
    cfg.session = Some(Arc::downgrade(&ctx.settings));
    if ctx.settings.disable_remote_app_caps_check {
        info!(
            "disableremoteappcapscheck is set; the RemoteApp capability check cannot be skipped by this client"
        );
    }
    connector.attach_static_channel(RailProcessor::new(cfg));
}

/// The desktop size changed: re-send work area and display size; returns the bytes to write.
pub fn on_desktop_resized(stage: &mut ActiveStage, width: u16, height: u16) -> Vec<u8> {
    let Some(p) = stage.get_svc_processor_mut::<RailProcessor>() else {
        return Vec::new();
    };
    let msgs = p.desktop_resized(width, height);
    if msgs.is_empty() {
        return Vec::new();
    }
    stage
        .process_svc_processor_messages(SvcProcessorMessages::<RailProcessor>::new(msgs))
        .unwrap_or_else(|e| {
            tracing::warn!("RAIL: cannot encode display change: {}", e.report());
            Vec::new()
        })
}

/// Apply a UI command; returns the bytes to write to the server (possibly empty).
pub fn handle_command(stage: &mut ActiveStage, cmd: RailCommand) -> Vec<u8> {
    let Some(p) = stage.get_svc_processor_mut::<RailProcessor>() else {
        debug!(?cmd, "RAIL command without RAIL channel ignored");
        return Vec::new();
    };
    let msgs = p.command(cmd);
    if msgs.is_empty() {
        return Vec::new();
    }
    stage
        .process_svc_processor_messages(SvcProcessorMessages::<RailProcessor>::new(msgs))
        .unwrap_or_else(|e| {
            tracing::warn!("RAIL: cannot encode command: {}", e.report());
            Vec::new()
        })
}

/// Feed windowing orders from `ActiveStageOutput::WindowingOrders`.
pub fn forward_windowing_orders(
    stage: &mut ActiveStage,
    orders: Vec<ironrdp_pdu::window::WindowingOrder>,
) {
    match stage.get_svc_processor_mut::<RailProcessor>() {
        Some(p) => p.windowing_orders(orders),
        None => debug!(
            n = orders.len(),
            "windowing orders without RAIL channel ignored"
        ),
    }
}

/// Feed window pixels from `ActiveStageOutput::WindowSurfaceUpdates`.
pub fn forward_window_surfaces(
    stage: &mut ActiveStage,
    updates: Vec<ironrdp_egfx::compositor::WindowUpdate>,
) {
    match stage.get_svc_processor_mut::<RailProcessor>() {
        Some(p) => p.window_surfaces(updates),
        None => debug!(
            n = updates.len(),
            "window surfaces without RAIL channel ignored"
        ),
    }
}

/// Take the events queued by the RAIL channel as [`EngineEvent`]s, in order. A failed
/// program start also yields an [`EngineEvent::Error`] with the text for the user.
pub fn drain_events(stage: &mut ActiveStage) -> Vec<EngineEvent> {
    let Some(p) = stage.get_svc_processor_mut::<RailProcessor>() else {
        return Vec::new();
    };
    events_to_engine(p.take_events())
}

/// Map RAIL events to engine events (adds the error text for failed program starts).
pub fn events_to_engine(events: Vec<RailEvent>) -> Vec<EngineEvent> {
    let mut out = Vec::with_capacity(events.len());
    for e in events {
        if let RailEvent::ExecResult { result, executable } = &e
            && !result.is_ok()
        {
            out.push(EngineEvent::Error(result.describe(executable)));
        }
        out.push(EngineEvent::Rail(e));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_exec_adds_error_event() {
        let evs = events_to_engine(vec![
            RailEvent::ExecResult {
                result: RailExecResult::Ok,
                executable: "a".into(),
            },
            RailEvent::ExecResult {
                result: RailExecResult::NotInAllowlist,
                executable: "||b".into(),
            },
        ]);
        assert_eq!(evs.len(), 3);
        assert!(matches!(&evs[0], EngineEvent::Rail(_)));
        assert!(matches!(&evs[1], EngineEvent::Error(t) if t.contains("||b")));
        assert!(matches!(&evs[2], EngineEvent::Rail(_)));
    }
}
