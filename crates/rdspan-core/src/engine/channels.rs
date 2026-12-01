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
use ironrdp_egfx::pdu::Codec1Type;
use ironrdp_session::{ActiveStage, SessionResult};
use ironrdp_svc::SvcMessage;
use tokio::sync::mpsc;
use tracing::info;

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

/// EGFX handler: `ActiveStage` composites frames itself, this only keeps statistics and
/// logs which codec carries the pixels (first use of each codec at info level, so a
/// session log answers "RemoteFX, planar, progressive or AVC?").
#[derive(Debug, Default)]
struct GfxLogHandler {
    codecs: std::collections::BTreeMap<&'static str, u64>,
    frames: u64,
    summarized: bool,
}

impl GfxLogHandler {
    /// Log the codec summary once, whether the channel was closed by the server or dropped.
    fn log_summary(&mut self) {
        if !self.summarized {
            self.summarized = true;
            info!(frames = self.frames, codecs = ?self.codecs, "EGFX channel closed");
        }
    }

    /// Count one update decoded with `codec`; logs the first one.
    fn note_codec(&mut self, codec: &'static str) {
        let n = self.codecs.entry(codec).or_insert(0);
        *n += 1;
        if *n == 1 {
            info!(codec, "EGFX first update with this codec");
        }
    }
}

impl GraphicsPipelineHandler for GfxLogHandler {
    fn on_bitmap_updated(&mut self, update: &ironrdp_egfx::client::BitmapUpdate) {
        // ironrdp-egfx reports decoded RFX Progressive tiles as `Uncompressed` (it hands
        // over RGBA), indistinguishable here from a genuine WireToSurface1 uncompressed
        // update. `on_wire_to_surface2` counts Progressive, so skipping `Uncompressed`
        // avoids double counting; genuine uncompressed updates go uncounted.
        if !matches!(update.codec_id, Codec1Type::Uncompressed) {
            self.note_codec(codec_name(update.codec_id));
        }
    }

    fn on_wire_to_surface2(&mut self, _pdu: &ironrdp_egfx::pdu::WireToSurface2Pdu) {
        self.note_codec("Progressive");
    }

    fn on_frame_complete(&mut self, _frame_id: u32) {
        self.frames += 1;
    }

    fn on_close(&mut self) {
        self.log_summary();
    }
}

impl Drop for GfxLogHandler {
    fn drop(&mut self) {
        self.log_summary();
    }
}

fn codec_name(c: Codec1Type) -> &'static str {
    match c {
        Codec1Type::Uncompressed => "Uncompressed",
        Codec1Type::RemoteFx => "RemoteFX",
        Codec1Type::ClearCodec => "ClearCodec",
        Codec1Type::Planar => "Planar",
        Codec1Type::Avc420 => "AVC420",
        Codec1Type::Alpha => "Alpha",
        Codec1Type::Avc444 => "AVC444",
        Codec1Type::Avc444v2 => "AVC444v2",
    }
}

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
            Box::new(GfxLogHandler::default()),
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

    #[test]
    fn gfx_handler_counts_codecs() {
        let mut h = GfxLogHandler::default();
        h.note_codec("Planar");
        h.note_codec("Planar");
        h.note_codec("Progressive");
        h.on_frame_complete(1);
        assert_eq!(h.codecs["Planar"], 2);
        assert_eq!(h.codecs["Progressive"], 1);
        assert_eq!(h.frames, 1);
        h.on_close();
        assert!(h.summarized);
        assert_eq!(codec_name(Codec1Type::RemoteFx), "RemoteFX");
        assert_eq!(codec_name(Codec1Type::Avc420), "AVC420");
    }
}
