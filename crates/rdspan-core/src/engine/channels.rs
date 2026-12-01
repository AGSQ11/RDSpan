//! Virtual channel wiring and the shared [`EngineContext`].
//!
//! Every channel is attached from two functions, called in this order by
//! [`attach_all`]:
//!
//! * [`attach_dynamic_channels`] - dynamic channels carried by drdynvc: display
//!   control, EGFX, the audio DVCs (playback, lossy playback, input), then USB
//!   redirection (`usb` feature).
//! * [`attach_static_channels`] - static virtual channels, in this order: rdpsnd,
//!   rdpdr (only when something is redirected), cliprdr, RAIL (RemoteApp mode only).
//!
//! Channel backends talk back to the session loop through
//! [`EngineContext::session_tx`] using [`InternalCommand`].

use std::sync::Arc;

use ironrdp_connector::ClientConnector;
use ironrdp_displaycontrol::client::DisplayControlClient;
use ironrdp_dvc::DrdynvcClient;
use ironrdp_egfx::client::{GraphicsPipelineClient, GraphicsPipelineHandler};
use ironrdp_session::{ActiveStage, SessionResult};
use ironrdp_svc::SvcMessage;
use tokio::sync::mpsc;

use super::{EngineCommand, EngineEvent};
use crate::settings::{ColorDepth, ConnectionSettings};

/// Work item for the session loop that does not come from the UI.
pub enum SessionInput {
    /// A command from the UI (already routed; trust/credential replies never appear here).
    Command(EngineCommand),
    /// A request from a channel backend.
    Internal(InternalCommand),
}

impl std::fmt::Debug for SessionInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Command(c) => write!(f, "Command({c:?})"),
            Self::Internal(_) => f.write_str("Internal(..)"),
        }
    }
}

/// Closure run against the active stage; returns bytes to write (may be empty).
pub type StageFn = Box<dyn FnOnce(&mut ActiveStage) -> SessionResult<Vec<u8>> + Send>;

/// Requests a channel backend (running on any thread) can make of the session loop.
pub enum InternalCommand {
    /// Send DVC messages on an open dynamic channel.
    SendDvcMessages {
        /// Dynamic channel id.
        channel_id: u32,
        /// Messages to encode and send.
        messages: Vec<SvcMessage>,
    },
    /// Run a closure against the [`ActiveStage`] (e.g. `get_svc_processor_mut::<Cliprdr>()`
    /// then `process_svc_processor_messages`). The returned bytes, when non-empty, are
    /// written to the server.
    WithStage(StageFn),
}

/// Everything channel setup code may need. Cheap to clone.
#[derive(Clone)]
pub struct EngineContext {
    /// Connection settings of this session.
    pub settings: Arc<ConnectionSettings>,
    /// Engine -> UI events (bounded). Use `send().await` for everything except pixel
    /// frames; frames use `try_send` (see `session.rs`).
    pub events: mpsc::Sender<EngineEvent>,
    /// Queue into the session loop (see [`InternalCommand`]).
    pub session_tx: mpsc::UnboundedSender<SessionInput>,
    /// Whether the EGFX graphics pipeline is offered to the server.
    pub egfx: bool,
    /// Devices to redirect over RDPDR, discovered by `rdpdr::prepare` before connecting.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) rdpdr: Arc<super::rdpdr::RdpdrPlan>,
    /// Local monitors for the initial multi monitor layout (empty: single monitor).
    pub monitors: Arc<Vec<crate::settings::MonitorSpec>>,
}

impl EngineContext {
    /// Whether EGFX is offered for `settings`: 32 bpp sessions only (the RemoteFX/EGFX
    /// codecs are 32 bpp), and not when `RDSPAN_EGFX=0` is set in the environment.
    pub fn egfx_allowed(settings: &ConnectionSettings) -> bool {
        settings.session_bpp == ColorDepth::Bpp32
            && std::env::var("RDSPAN_EGFX").as_deref() != Ok("0")
    }
}

/// EGFX handler that accepts everything; `ActiveStage` composites frames itself.
#[derive(Debug, Default)]
struct NullGfxHandler;

impl GraphicsPipelineHandler for NullGfxHandler {}

/// Hook point: add dynamic virtual channels to `drdynvc`.
///
/// Registered here: Display Control (dynamic resolution) and, when
/// [`EngineContext::egfx`] is set, the graphics pipeline with the H.264 decoder
/// from [`super::h264::load_decoder`] (AVC capability sets are advertised only when one
/// exists).
pub fn attach_dynamic_channels(drdynvc: &mut DrdynvcClient, ctx: &EngineContext) {
    drdynvc.attach_dynamic_channel(DisplayControlClient::new(|_caps| Ok(Vec::new())));
    if ctx.egfx {
        drdynvc.attach_dynamic_channel(GraphicsPipelineClient::new(
            Box::new(NullGfxHandler),
            super::h264::load_decoder(),
        ));
    }
    super::audio::attach_dynamic(drdynvc, ctx); // AUDIO_PLAYBACK_DVC(+lossy), AUDIO_INPUT
    #[cfg(feature = "usb")]
    super::usb::attach(drdynvc, ctx); // URBDRC (USB redirection)
}

/// Add the static virtual channels (rdpsnd, rdpdr, cliprdr, RAIL) to `connector`.
///
/// Called after drdynvc has been attached.
pub fn attach_static_channels(connector: &mut ClientConnector, ctx: &EngineContext) {
    super::audio::attach_static(connector, ctx); // rdpsnd
    // rdpdr: drives and CUPS printers (only attached when something is to be redirected).
    if let Some(rdpdr) = super::rdpdr::build_rdpdr(ctx) {
        connector.attach_static_channel(rdpdr);
    }
    super::clipboard::attach(connector, ctx);
    super::rail::attach(connector, ctx); // RAIL (RemoteApp), only in remote_application_mode
}

/// Build the drdynvc channel with all dynamic channels and attach it plus the static
/// channels to `connector`.
pub fn attach_all(connector: &mut ClientConnector, ctx: &EngineContext) {
    let mut drdynvc = DrdynvcClient::new();
    attach_dynamic_channels(&mut drdynvc, ctx);
    connector.attach_static_channel(drdynvc);
    attach_static_channels(connector, ctx);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn egfx_policy() {
        let mut s = ConnectionSettings::default();
        assert!(
            EngineContext::egfx_allowed(&s) || std::env::var("RDSPAN_EGFX").as_deref() == Ok("0")
        );
        s.session_bpp = ColorDepth::Bpp16;
        assert!(!EngineContext::egfx_allowed(&s));
    }
}
