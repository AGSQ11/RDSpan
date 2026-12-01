//! The active stage loop: PDUs from the server, commands from the UI, resize debounce.

use std::time::Duration;

use ironrdp_connector::Sequence as _;
use ironrdp_connector::connection_activation::ConnectionActivationState;
use ironrdp_core::WriteBuf;
use ironrdp_displaycontrol::pdu::{DisplayControlMonitorLayout, MonitorLayoutEntry};
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_pdu::Action;
use ironrdp_pdu::geometry::InclusiveRectangle;
use ironrdp_pdu::rdp::capability_sets::InputFlags;
use ironrdp_pdu::rdp::headers::ShareDataPdu;
use ironrdp_pdu::rdp::server_redirection::ServerRedirectionPdu;
use ironrdp_pdu::rdp::session_info::{
    LogonErrorNotificationType, LogonErrorsInfo, ServerAutoReconnect,
};
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{
    ActiveStage, ActiveStageBuilder, ActiveStageOutput, GracefulDisconnectReason,
};
use ironrdp_tokio::{FramedWrite, split_tokio_framed};
use tokio::io::{ReadHalf, WriteHalf};
use tokio::sync::mpsc::{self, UnboundedReceiver};
use tokio::time::Instant;
use tracing::{debug, info, trace, warn};

use super::channels::{EngineContext, InternalCommand, SessionInput};
use super::connect::Established;
use super::input::{self, InputState};
use super::{DisconnectReason, EngineCommand, EngineEvent, FrameUpdate, PointerEvent};
use crate::settings::MonitorSpec;

type Tls = ironrdp_tls::TlsStream<super::gateway::Transport>;
type Reader = ironrdp_tokio::TokioFramed<ReadHalf<Tls>>;
type Writer = ironrdp_tokio::TokioFramed<WriteHalf<Tls>>;

/// Resize requests are coalesced for this long before being sent.
pub const RESIZE_DEBOUNCE: Duration = Duration::from_millis(150);
/// How long to wait for the server after a graceful shutdown request.
const SHUTDOWN_WAIT: Duration = Duration::from_millis(1500);
/// Above this many damage regions a single bounding box is sent instead.
const MAX_REGIONS: usize = 24;
/// Row band height used to merge many damage regions.
const BAND_HEIGHT: u16 = 64;
/// Retry interval for the owed full-desktop frame.
const REFRESH_RETRY: Duration = Duration::from_millis(50);
/// Limit for the Deactivation-Reactivation Sequence.
const REACTIVATION_TIMEOUT: Duration = Duration::from_secs(15);
/// Limit for each write in graceful shutdown.
const SHUTDOWN_WRITE: Duration = Duration::from_secs(2);

/// A display change asked for by the UI.
#[derive(Debug, Clone, PartialEq)]
pub enum DisplayRequest {
    /// Single monitor resize.
    Resize {
        /// New width.
        width: u16,
        /// New height.
        height: u16,
        /// Desktop scale factor in percent.
        scale_percent: u32,
        /// Physical size in millimetres.
        physical_mm: Option<(u32, u32)>,
    },
    /// Multi monitor layout.
    Layout(Vec<MonitorSpec>),
}

/// State that survives reconnects.
#[derive(Debug, Default)]
pub struct SessionState {
    /// Latest auto-reconnect cookie from the server.
    pub cookie: Option<ServerAutoReconnect>,
    /// Server session id once known.
    pub session_id: Option<u32>,
    /// Last display request from the UI (re-applied after a reconnect).
    pub wanted_display: Option<DisplayRequest>,
}

/// How a session ended.
#[derive(Debug)]
pub enum SessionEnd {
    /// The user disconnected.
    User,
    /// The server ended the session (message already sent to the UI when useful).
    Server(DisconnectReason),
    /// Transport failure: eligible for auto-reconnect.
    Lost(String),
    /// The server redirected the client.
    Redirect(Box<ServerRedirectionPdu>),
}

/// Map the session crate's disconnect reason to the UI's, plus optional text to show.
pub fn map_terminate(reason: &GracefulDisconnectReason) -> (DisconnectReason, Option<String>) {
    match reason {
        GracefulDisconnectReason::UserInitiated => (DisconnectReason::UserInitiated, None),
        GracefulDisconnectReason::ServerInitiated => (DisconnectReason::ServerInitiated, None),
        GracefulDisconnectReason::Other(text) => {
            let l = text.to_ascii_lowercase();
            if [
                "logon",
                "password",
                "credential",
                "authentication",
                "access is denied",
            ]
            .iter()
            .any(|k| l.contains(k))
            {
                (DisconnectReason::AuthenticationFailed(text.clone()), None)
            } else {
                (DisconnectReason::ServerInitiated, Some(text.clone()))
            }
        }
    }
}

/// Human readable text for a server logon error notification.
pub fn logon_message(info: &LogonErrorsInfo) -> String {
    match info.error_type {
        LogonErrorNotificationType::SessionBusyOptions => "The session is busy.".into(),
        LogonErrorNotificationType::DisconnectRefused => {
            "The server refused to disconnect the session.".into()
        }
        LogonErrorNotificationType::NoPermission => {
            "You do not have permission to log on to this session.".into()
        }
        LogonErrorNotificationType::BumpOptions => {
            "Another user is connected to this session.".into()
        }
        LogonErrorNotificationType::ReconnectOptions => {
            "Reconnection to the previous session is possible.".into()
        }
        LogonErrorNotificationType::SessionTerminate => "The session was terminated.".into(),
        LogonErrorNotificationType::SessionContinue => "The session continues.".into(),
        LogonErrorNotificationType::AccessDenied => "Access denied.".into(),
        LogonErrorNotificationType::NtStatus(code) => {
            format!("Logon failed (status 0x{code:08X}).")
        }
    }
}

/// Copy a damage rectangle out of a BGRX image into a tightly packed [`FrameUpdate`].
/// The rectangle is inclusive and clipped to the image; `None` if nothing remains.
pub fn copy_region(
    data: &[u8],
    img_w: u16,
    img_h: u16,
    r: &InclusiveRectangle,
) -> Option<FrameUpdate> {
    if img_w == 0 || img_h == 0 {
        return None;
    }
    let left = r.left.min(img_w - 1);
    let top = r.top.min(img_h - 1);
    let right = r.right.min(img_w - 1);
    let bottom = r.bottom.min(img_h - 1);
    if right < left || bottom < top {
        return None;
    }
    let w = usize::from(right - left) + 1;
    let h = usize::from(bottom - top) + 1;
    let src_stride = usize::from(img_w) * 4;
    let stride = w * 4;
    let mut pixels = Vec::with_capacity(stride * h);
    for row in 0..h {
        let start = (usize::from(top) + row) * src_stride + usize::from(left) * 4;
        pixels.extend_from_slice(data.get(start..start + stride)?);
    }
    Some(FrameUpdate {
        x: left,
        y: top,
        width: u16::try_from(w).ok()?,
        height: u16::try_from(h).ok()?,
        stride,
        pixels,
    })
}

/// Bounding box of several rectangles.
fn bounding(rects: &[InclusiveRectangle]) -> Option<InclusiveRectangle> {
    let first = rects.first()?;
    Some(rects.iter().fold(first.clone(), |a, r| InclusiveRectangle {
        left: a.left.min(r.left),
        top: a.top.min(r.top),
        right: a.right.max(r.right),
        bottom: a.bottom.max(r.bottom),
    }))
}

/// Merge many damage regions into row bands of [`BAND_HEIGHT`] rows: rectangles are
/// bucketed by their top row and each band is the bounding box of its members (bands
/// may overlap, which only repaints identical pixels). Falls back to one bounding box
/// when there are still more than [`MAX_REGIONS`] bands.
fn merge_bands(rects: &[InclusiveRectangle]) -> Vec<InclusiveRectangle> {
    let mut bands: std::collections::BTreeMap<u16, InclusiveRectangle> =
        std::collections::BTreeMap::new();
    for r in rects {
        bands
            .entry(r.top / BAND_HEIGHT)
            .and_modify(|b| {
                b.left = b.left.min(r.left);
                b.top = b.top.min(r.top);
                b.right = b.right.max(r.right);
                b.bottom = b.bottom.max(r.bottom);
            })
            .or_insert_with(|| r.clone());
    }
    let out: Vec<_> = bands.into_values().collect();
    if out.len() > MAX_REGIONS {
        bounding(&out).into_iter().collect()
    } else {
        out
    }
}

/// Build a Display Control layout from UI monitor specs: the primary monitor (or the
/// first one) moves to the origin and the others keep their relative positions.
pub fn build_layout(specs: &[MonitorSpec]) -> Option<DisplayControlMonitorLayout> {
    let primary_idx = specs.iter().position(|m| m.is_primary).unwrap_or(0);
    let primary = specs.get(primary_idx)?;
    let (ox, oy) = (primary.x, primary.y);
    let mut entries = Vec::with_capacity(specs.len());
    for (i, m) in specs.iter().enumerate() {
        let (w, h) = MonitorLayoutEntry::adjust_display_size(m.width, m.height);
        let mut e = if i == primary_idx {
            MonitorLayoutEntry::new_primary(w, h).ok()?
        } else {
            MonitorLayoutEntry::new_secondary(w, h)
                .ok()?
                .with_position(m.x.saturating_sub(ox), m.y.saturating_sub(oy))
                .ok()?
        };
        if (100..=500).contains(&m.scale_percent) {
            e = e.with_desktop_scale_factor(m.scale_percent).ok()?;
        }
        if i == primary_idx {
            entries.insert(0, e);
        } else {
            entries.push(e);
        }
    }
    DisplayControlMonitorLayout::new(&entries).ok()
}

/// Coalesce runs of consecutive mouse moves (only the last of a run matters).
fn coalesce(batch: Vec<SessionInput>) -> Vec<SessionInput> {
    let mut out: Vec<SessionInput> = Vec::with_capacity(batch.len());
    for item in batch {
        if let (
            Some(SessionInput::Command(EngineCommand::MouseMove { .. })),
            SessionInput::Command(EngineCommand::MouseMove { .. }),
        ) = (out.last(), &item)
        {
            out.pop();
        }
        out.push(item);
    }
    out
}

/// Frames the UI may have queued but not yet taken, bounded by bytes (not just count).
const MAX_INFLIGHT_BYTES: usize = 64 * 1024 * 1024;

/// Sizes of the most recently queued frames. The channel is FIFO and its in-flight
/// count is observable (`max_capacity - capacity`), so the sizes of the newest
/// `inflight` entries are exactly the bytes still queued; older entries are dropped.
#[derive(Default)]
struct Backlog {
    sizes: std::collections::VecDeque<usize>,
}

impl Backlog {
    fn push(&mut self, bytes: usize) {
        self.sizes.push_back(bytes);
    }

    /// Bytes still queued given the number of events currently in the channel.
    fn bytes(&mut self, inflight: usize) -> usize {
        while self.sizes.len() > inflight {
            self.sizes.pop_front();
        }
        self.sizes.iter().sum()
    }
}

struct Active<'a> {
    ctx: &'a EngineContext,
    state: &'a mut SessionState,
    writer: Writer,
    stage: ActiveStage,
    image: DecodedImage,
    factory: ironrdp_connector::connection_activation::ConnectionActivationFactory,
    input: InputState,
    fastpath: bool,
    refresh_rect: bool,
    suppress_output: bool,
    announced: (u16, u16),
    pending_display: Option<DisplayRequest>,
    display_deadline: Option<Instant>,
    /// A frame was dropped because the UI channel was full; one full frame is owed.
    pending_full_refresh: bool,
    refresh_deadline: Option<Instant>,
    backlog: Backlog,
}

/// Run the session until it ends. `reconnected` requests a full redraw at start.
pub async fn run_session(
    est: Established,
    ctx: &EngineContext,
    rx: &mut UnboundedReceiver<SessionInput>,
    state: &mut SessionState,
    reconnected: bool,
) -> SessionEnd {
    let r = est.result;
    let (mut reader, writer) = split_tokio_framed(est.framed);
    let size = r.desktop_size;
    let image = DecodedImage::new(PixelFormat::BgrX32, size.width, size.height);
    let mut stage = ActiveStageBuilder {
        static_channels: r.static_channels,
        user_channel_id: r.user_channel_id,
        io_channel_id: r.io_channel_id,
        message_channel_id: r.message_channel_id,
        share_id: r.share_id,
        compression_type: r.compression_type,
        enable_server_pointer: r.enable_server_pointer,
        pointer_software_rendering: r.pointer_software_rendering,
    }
    .build();
    // RemoteApp: without this the stage drops windowing orders.
    stage.set_window_support_level(r.window_support_level);
    let fastpath = r
        .input_flags
        .intersects(InputFlags::FASTPATH_INPUT | InputFlags::FASTPATH_INPUT_2);
    info!(
        width = size.width,
        height = size.height,
        fastpath,
        "session active"
    );
    let mut a = Active {
        ctx,
        state,
        writer,
        stage,
        image,
        factory: r.activation_factory,
        input: InputState::new(),
        fastpath,
        refresh_rect: r.refresh_rect_support,
        suppress_output: r.suppress_output_support,
        announced: (size.width, size.height),
        pending_display: None,
        display_deadline: None,
        pending_full_refresh: false,
        refresh_deadline: None,
        backlog: Backlog::default(),
    };
    // Re-apply the last requested display geometry when it differs from what we got.
    if let Some(req) = a.state.wanted_display.clone() {
        let differs = match &req {
            DisplayRequest::Resize { width, height, .. } => {
                (*width, *height) != (size.width, size.height)
            }
            DisplayRequest::Layout(_) => true,
        };
        if differs {
            a.pending_display = Some(req);
        }
    }
    match a.run(&mut reader, rx, reconnected).await {
        Ok(end) => end,
        Err(msg) => SessionEnd::Lost(msg),
    }
}

async fn sleep_until_opt(d: Option<Instant>) {
    match d {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

impl Active<'_> {
    /// Send a non-frame event, waiting for room (the UI is expected to keep draining).
    ///
    /// Returns a future that owns a clone of the sender, so `Active` (whose stage is
    /// not `Sync`) is not borrowed across the await.
    fn emit(&self, ev: EngineEvent) -> impl std::future::Future<Output = ()> + Send + 'static {
        let tx = self.ctx.events.clone();
        async move {
            let _ = tx.send(ev).await;
        }
    }

    /// Send a frame without waiting. When the UI channel is full the frame is dropped
    /// and a full-desktop frame is scheduled for when there is room again.
    fn try_frame(&mut self, f: FrameUpdate) -> bool {
        let size = f.pixels.len();
        let inflight = self.ctx.events.max_capacity() - self.ctx.events.capacity();
        let over_budget = self.backlog.bytes(inflight).saturating_add(size) > MAX_INFLIGHT_BYTES;
        if over_budget {
            self.pending_full_refresh = true;
            self.refresh_deadline = Some(Instant::now() + REFRESH_RETRY);
            return false;
        }
        match self.ctx.events.try_send(EngineEvent::Frame(f)) {
            Ok(()) => {
                self.backlog.push(size);
                true
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                if !self.pending_full_refresh {
                    debug!("event channel full; dropping frames until it drains");
                }
                self.pending_full_refresh = true;
                self.refresh_deadline = Some(Instant::now() + REFRESH_RETRY);
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    /// If frames were dropped, try to send one full-desktop frame from the current image.
    fn catch_up(&mut self) {
        if !self.pending_full_refresh {
            return;
        }
        // No room (by count or by bytes): do not even copy the image, retry later.
        let inflight = self.ctx.events.max_capacity() - self.ctx.events.capacity();
        if self.ctx.events.capacity() == 0 || self.backlog.bytes(inflight) >= MAX_INFLIGHT_BYTES {
            self.refresh_deadline = Some(Instant::now() + REFRESH_RETRY);
            return;
        }
        let (w, h) = (self.image.width(), self.image.height());
        let full = InclusiveRectangle {
            left: 0,
            top: 0,
            right: w.saturating_sub(1),
            bottom: h.saturating_sub(1),
        };
        if let Some(f) = copy_region(self.image.data(), w, h, &full)
            && self.try_frame(f)
        {
            self.pending_full_refresh = false;
            self.refresh_deadline = None;
        }
    }

    async fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.writer
            .write_all(bytes)
            .await
            .map_err(|e| format!("write failed: {e}"))
    }

    async fn run(
        &mut self,
        reader: &mut Reader,
        rx: &mut UnboundedReceiver<SessionInput>,
        reconnected: bool,
    ) -> Result<SessionEnd, String> {
        // Always ask for a full redraw: servers that re-attach an existing session (xrdp)
        // send only deltas, so a fresh client would otherwise show a blank desktop until
        // something changes. Harmless on a new session.
        debug!(reconnected, "requesting initial full redraw");
        self.request_redraw().await?;
        loop {
            tokio::select! {
                pdu = reader.read_pdu() => {
                    let (action, payload) = pdu.map_err(|e| format!("connection closed: {e}"))?;
                    trace!(?action, len = payload.len(), "PDU");
                    let outputs = self
                        .stage
                        .process(&mut self.image, action, &payload, reader.last_read_at())
                        .map_err(|e| format!("session error: {}", e.report()))?;
                    if let Some(end) = self.handle_outputs(reader, rx, outputs).await? {
                        return Ok(end);
                    }
                    if self.stage.take_bitmap_recovery_request() {
                        self.request_redraw().await?;
                    }
                    if self.pending_display.is_some() && self.display_deadline.is_none() {
                        self.try_send_display().await?;
                    }
                }
                first = rx.recv() => {
                    let Some(first) = first else { return Ok(SessionEnd::User) };
                    let mut batch = vec![first];
                    while batch.len() < 128 {
                        match rx.try_recv() {
                            Ok(i) => batch.push(i),
                            Err(_) => break,
                        }
                    }
                    if let Some(end) = self.handle_inputs(reader, coalesce(batch)).await? {
                        return Ok(end);
                    }
                }
                () = sleep_until_opt(self.display_deadline) => {
                    self.display_deadline = None;
                    self.try_send_display().await?;
                }
                () = sleep_until_opt(self.refresh_deadline) => {
                    self.refresh_deadline = None;
                    self.catch_up();
                }
            }
        }
    }

    async fn handle_inputs(
        &mut self,
        reader: &mut Reader,
        batch: Vec<SessionInput>,
    ) -> Result<Option<SessionEnd>, String> {
        let mut events = Vec::new();
        for item in batch {
            match item {
                SessionInput::Command(cmd) if input::is_input(&cmd) => {
                    events.extend(self.input.translate(&cmd))
                }
                SessionInput::Command(cmd) => {
                    self.send_input(std::mem::take(&mut events)).await?;
                    match cmd {
                        EngineCommand::Disconnect => {
                            self.graceful_shutdown(reader).await;
                            return Ok(Some(SessionEnd::User));
                        }
                        EngineCommand::Resize {
                            width,
                            height,
                            scale_percent,
                            physical_mm,
                        } => {
                            self.want_display(DisplayRequest::Resize {
                                width,
                                height,
                                scale_percent,
                                physical_mm,
                            });
                        }
                        EngineCommand::MonitorLayout(specs) => {
                            self.want_display(DisplayRequest::Layout(specs))
                        }
                        EngineCommand::RefreshScreen => self.request_redraw().await?,
                        EngineCommand::Clipboard(c) => {
                            let bytes = super::clipboard::handle_command(&mut self.stage, c);
                            self.write(&bytes).await?;
                        }
                        EngineCommand::Rail(c) => {
                            let bytes = super::rail::handle_command(&mut self.stage, c);
                            self.write(&bytes).await?;
                        }
                        other => debug!(?other, "command ignored in session"),
                    }
                }
                SessionInput::Internal(i) => {
                    self.send_input(std::mem::take(&mut events)).await?;
                    self.handle_internal(i).await?;
                }
            }
        }
        self.send_input(events).await?;
        Ok(None)
    }

    async fn handle_internal(&mut self, cmd: InternalCommand) -> Result<(), String> {
        let bytes = match cmd {
            InternalCommand::SendDvcMessages {
                channel_id,
                messages,
            } => {
                trace!(channel_id, "send DVC messages");
                self.stage
                    .encode_dvc_messages(messages)
                    .map_err(|e| format!("DVC encode: {}", e.report()))?
            }
            InternalCommand::WithStage(f) => {
                f(&mut self.stage).map_err(|e| format!("channel: {}", e.report()))?
            }
        };
        self.write(&bytes).await
    }

    fn want_display(&mut self, req: DisplayRequest) {
        self.state.wanted_display = Some(req.clone());
        self.pending_display = Some(req);
        self.display_deadline = Some(Instant::now() + RESIZE_DEBOUNCE);
    }

    /// Send the pending display change if Display Control is ready; keep it queued when
    /// the channel is still opening; drop it when the channel does not exist.
    async fn try_send_display(&mut self) -> Result<(), String> {
        let Some(req) = self.pending_display.clone() else {
            return Ok(());
        };
        match self.stage.display_control_ready() {
            None => {
                debug!("display control unavailable; dropping display request");
                self.pending_display = None;
                Ok(())
            }
            Some(false) => {
                trace!("display control not ready yet; display request stays queued");
                Ok(())
            }
            Some(true) => {
                self.pending_display = None;
                let frame = match req {
                    DisplayRequest::Resize {
                        width,
                        height,
                        scale_percent,
                        physical_mm,
                    } => {
                        let (w, h) = MonitorLayoutEntry::adjust_display_size(
                            u32::from(width),
                            u32::from(height),
                        );
                        debug!(w, h, scale_percent, "sending resize");
                        self.stage
                            .encode_resize(w, h, Some(scale_percent), physical_mm)
                    }
                    DisplayRequest::Layout(specs) => match build_layout(&specs) {
                        Some(layout) => {
                            debug!(monitors = specs.len(), "sending monitor layout");
                            self.stage.encode_monitor_layout(&layout)
                        }
                        None => {
                            warn!("invalid monitor layout ignored");
                            None
                        }
                    },
                };
                match frame {
                    Some(Ok(bytes)) => self.write(&bytes).await,
                    Some(Err(e)) => {
                        warn!("display control encode failed: {}", e.report());
                        Ok(())
                    }
                    None => Ok(()),
                }
            }
        }
    }

    async fn send_input(
        &mut self,
        events: Vec<ironrdp_pdu::input::fast_path::FastPathInputEvent>,
    ) -> Result<(), String> {
        if events.is_empty() {
            return Ok(());
        }
        if self.fastpath {
            let outputs = self
                .stage
                .process_fastpath_input(&mut self.image, &events)
                .map_err(|e| format!("input encode: {}", e.report()))?;
            for out in outputs {
                match out {
                    ActiveStageOutput::ResponseFrame(f) => self.write(&f).await?,
                    ActiveStageOutput::GraphicsUpdate(_) => {}
                    _ => {}
                }
            }
            self.flush_damage(&[]).await;
            Ok(())
        } else {
            let mut buf = WriteBuf::new();
            self.stage
                .encode_static(&mut buf, ShareDataPdu::Input(input::to_slow_path(&events)))
                .map_err(|e| format!("slow-path input encode: {}", e.report()))?;
            let bytes = buf.filled().to_vec();
            self.write(&bytes).await
        }
    }

    async fn request_redraw(&mut self) -> Result<(), String> {
        let frames = self
            .stage
            .request_full_redraw(
                self.image.width(),
                self.image.height(),
                self.refresh_rect,
                self.suppress_output,
            )
            .map_err(|e| format!("redraw request: {}", e.report()))?;
        for f in frames {
            self.write(&f).await?;
        }
        Ok(())
    }

    /// Announce size changes and send frames for the damage of the last processing step.
    async fn flush_damage(&mut self, fallback: &[InclusiveRectangle]) {
        let (w, h) = (self.image.width(), self.image.height());
        if (w, h) != self.announced {
            debug!(w, h, "desktop size changed");
            self.announced = (w, h);
            // RemoteApp: new work area / display size for the server (no-op otherwise).
            let rail_bytes = super::rail::on_desktop_resized(&mut self.stage, w, h);
            if !rail_bytes.is_empty() {
                let _ = self.write(&rail_bytes).await;
            }
            self.emit(EngineEvent::DesktopResized {
                width: w,
                height: h,
            })
            .await;
            // The old surface content is meaningless; owe a full frame.
            self.pending_full_refresh = true;
        }
        let mut regions = self.stage.take_damage_regions();
        if regions.is_empty() {
            regions = fallback.to_vec();
        }
        if regions.len() > MAX_REGIONS {
            regions = merge_bands(&regions);
        }
        if self.pending_full_refresh {
            // A full frame supersedes everything else.
            self.catch_up();
            if !self.pending_full_refresh {
                return;
            }
        }
        for r in &regions {
            if let Some(f) = copy_region(self.image.data(), w, h, r)
                && !self.try_frame(f)
            {
                break;
            }
        }
    }

    /// Map a graceful-disconnect `Terminate` to the [`SessionEnd`] the session finishes with.
    async fn terminate_end(&mut self, reason: &GracefulDisconnectReason) -> SessionEnd {
        let (reason, text) = map_terminate(reason);
        if let Some(t) = text {
            self.emit(EngineEvent::Error(t)).await;
        }
        // A bare "user requested" MCS disconnect that we did not ask for carries
        // no error info. Windows servers always hand out an auto-reconnect
        // cookie, so with a cookie this is a dropped session and auto-reconnect
        // applies; without one the server ended the session on purpose.
        // Real network loss (EOF / read error) always reconnects, see `run`.
        match reason {
            DisconnectReason::UserInitiated if self.state.cookie.is_some() => {
                SessionEnd::Lost("the server closed the connection".into())
            }
            DisconnectReason::UserInitiated => {
                SessionEnd::Server(DisconnectReason::ServerInitiated)
            }
            other => SessionEnd::Server(other),
        }
    }

    /// Outputs that need no graphics bookkeeping; shared by the main loop and the
    /// reactivation sequence. Returns the session end for outputs that end the session.
    async fn handle_passive_output(&mut self, out: ActiveStageOutput) -> Option<SessionEnd> {
        match out {
            ActiveStageOutput::ResponseFrame(_)
            | ActiveStageOutput::GraphicsUpdate(_)
            | ActiveStageOutput::Terminate(_)
            | ActiveStageOutput::DeactivateAll => {
                warn!("output not routed through handle_passive_output");
            }
            ActiveStageOutput::PointerDefault => {
                self.emit(EngineEvent::Pointer(PointerEvent::Default)).await
            }
            ActiveStageOutput::PointerHidden => {
                self.emit(EngineEvent::Pointer(PointerEvent::Hidden)).await
            }
            ActiveStageOutput::PointerPosition { x, y } => {
                self.emit(EngineEvent::Pointer(PointerEvent::Position { x, y }))
                    .await;
            }
            ActiveStageOutput::PointerBitmap(p) => {
                self.emit(EngineEvent::Pointer(PointerEvent::Bitmap {
                    width: p.width,
                    height: p.height,
                    hotspot_x: p.hotspot_x,
                    hotspot_y: p.hotspot_y,
                    rgba: p.bitmap_data.clone(),
                }))
                .await
            }
            ActiveStageOutput::SessionId(id) => {
                debug!(id, "session id");
                self.state.session_id = Some(id);
            }
            ActiveStageOutput::SaveSessionInfo { logon_complete } => {
                debug!(logon_complete, "save session info");
            }
            ActiveStageOutput::LogonErrors(info) => {
                let msg = logon_message(&info);
                info!(%msg, "logon notification");
                self.emit(EngineEvent::LogonMessage(msg)).await;
            }
            ActiveStageOutput::AutoReconnectCookie(c) => {
                debug!("auto-reconnect cookie updated");
                self.state.cookie = Some(c);
            }
            ActiveStageOutput::AutoReconnectFailed => {
                warn!("server rejected the auto-reconnect cookie");
                self.state.cookie = None;
            }
            ActiveStageOutput::ServerRedirection(pdu) => {
                return Some(SessionEnd::Redirect(pdu));
            }
            ActiveStageOutput::MonitorLayout(m) => {
                debug!(monitors = m.len(), "server monitor layout (ignored)")
            }
            ActiveStageOutput::WindowingOrders(o) => {
                super::rail::forward_windowing_orders(&mut self.stage, o)
            }
            ActiveStageOutput::WindowSurfaceUpdates(u) => {
                super::rail::forward_window_surfaces(&mut self.stage, u)
            }
            ActiveStageOutput::MultitransportRequest(p) => {
                debug!(
                    request_id = p.request_id,
                    "multitransport request (UDP not implemented)"
                );
            }
            ActiveStageOutput::AutoDetect(r) => debug!(?r, "auto-detect"),
        }
        None
    }

    async fn handle_outputs(
        &mut self,
        reader: &mut Reader,
        rx: &mut UnboundedReceiver<SessionInput>,
        outputs: Vec<ActiveStageOutput>,
    ) -> Result<Option<SessionEnd>, String> {
        let mut rects: Vec<InclusiveRectangle> = Vec::new();
        for out in outputs {
            match out {
                ActiveStageOutput::ResponseFrame(f) => self.write(&f).await?,
                ActiveStageOutput::GraphicsUpdate(r) => rects.push(r),
                ActiveStageOutput::Terminate(reason) => {
                    self.flush_damage(&std::mem::take(&mut rects)).await;
                    return Ok(Some(self.terminate_end(&reason).await));
                }
                ActiveStageOutput::DeactivateAll => {
                    self.flush_damage(&std::mem::take(&mut rects)).await;
                    if let Some(end) = self.reactivate(reader, rx).await? {
                        return Ok(Some(end));
                    }
                }
                other => {
                    if let Some(end) = self.handle_passive_output(other).await {
                        return Ok(Some(end));
                    }
                }
            }
        }
        self.flush_damage(&rects).await;
        // RemoteApp events queued by the RAIL channel and the window orders above.
        for ev in super::rail::drain_events(&mut self.stage) {
            self.emit(ev).await;
        }
        Ok(None)
    }

    /// Deactivation-Reactivation Sequence ([MS-RDPBCGR] 1.3.1.3), then a full redraw.
    /// Bounded by [`REACTIVATION_TIMEOUT`]; other queued input arriving meanwhile is
    /// re-queued. Returns `Ok(None)` when reactivated and the session continues;
    /// `Ok(Some(SessionEnd::User))` when a UI `Disconnect` interrupted it;
    /// `Ok(Some(end))` when the stage ended the session (Terminate, redirection);
    /// `Err` on a protocol error or the 15 s timeout.
    async fn reactivate(
        &mut self,
        reader: &mut Reader,
        rx: &mut UnboundedReceiver<SessionInput>,
    ) -> Result<Option<SessionEnd>, String> {
        debug!("deactivation-reactivation");
        let tx = self.ctx.session_tx.clone();
        let mut requeue = Vec::new();
        let ended = {
            let work = tokio::time::timeout(REACTIVATION_TIMEOUT, self.reactivate_steps(reader));
            tokio::pin!(work);
            loop {
                tokio::select! {
                    r = &mut work => break r.unwrap_or_else(|_| Err("reactivation timed out".into())),
                    item = rx.recv() => match item {
                        Some(SessionInput::Command(EngineCommand::Disconnect)) | None => {
                            return Ok(Some(SessionEnd::User));
                        }
                        Some(other) => requeue.push(other),
                    },
                }
            }
        };
        for i in requeue {
            let _ = tx.send(i);
        }
        if let Some(end) = ended? {
            return Ok(Some(end));
        }
        let (w, h) = (self.image.width(), self.image.height());
        if (w, h) != self.announced {
            self.announced = (w, h);
            let rail_bytes = super::rail::on_desktop_resized(&mut self.stage, w, h);
            if !rail_bytes.is_empty() {
                self.write(&rail_bytes).await?;
            }
            self.emit(EngineEvent::DesktopResized {
                width: w,
                height: h,
            })
            .await;
            self.pending_full_refresh = true;
        }
        self.request_redraw().await?;
        self.catch_up();
        Ok(None)
    }

    async fn reactivate_steps(
        &mut self,
        reader: &mut Reader,
    ) -> Result<Option<SessionEnd>, String> {
        let mut seq = self.factory.create();
        let mut buf = WriteBuf::new();
        loop {
            buf.clear();
            let written = if let Some(hint) = seq.next_pdu_hint() {
                let pdu = reader
                    .read_by_hint(hint)
                    .await
                    .map_err(|e| format!("reactivation: read frame: {e}"))?;
                // Servers (FreeRDP shadow) open dynamic channels right after the first
                // activation, so drdynvc/static channel data can arrive between the
                // Demand Active and the finalization PDUs. The connector only understands
                // the I/O channel; give everything else to the active stage.
                if is_other_channel_pdu(&pdu, seq.io_channel_id()) {
                    trace!(len = pdu.len(), "channel data during reactivation");
                    let outs = self
                        .stage
                        .process(&mut self.image, Action::X224, &pdu, reader.last_read_at())
                        .map_err(|e| format!("reactivation: {}", e.report()))?;
                    for o in outs {
                        match o {
                            ActiveStageOutput::ResponseFrame(f) => self.write(&f).await?,
                            // Pixels are already composited into `self.image`, which is kept
                            // when the size matches; the full refresh after reactivation (or
                            // the next damage) repaints, so per-rect updates are dropped here.
                            ActiveStageOutput::GraphicsUpdate(_) => {}
                            ActiveStageOutput::Terminate(reason) => {
                                return Ok(Some(self.terminate_end(&reason).await));
                            }
                            ActiveStageOutput::DeactivateAll => {
                                warn!("DeactivateAll during reactivation ignored");
                            }
                            other => {
                                if let Some(end) = self.handle_passive_output(other).await {
                                    return Ok(Some(end));
                                }
                            }
                        }
                    }
                    for ev in super::rail::drain_events(&mut self.stage) {
                        self.emit(ev).await;
                    }
                    continue;
                }
                seq.step(&pdu, reader.last_read_at(), &mut buf)
            } else {
                seq.step_no_input(&mut buf)
            }
            .map_err(|e| format!("reactivation: {}", e.report()))?;
            if written.size().is_some() {
                let bytes = buf.filled().to_vec();
                self.write(&bytes).await?;
            }
            match seq.connection_activation_state() {
                ConnectionActivationState::Finalized {
                    desktop_size,
                    share_id,
                    input_flags,
                    static_channel_chunk_size,
                    enable_server_pointer,
                    pointer_software_rendering,
                    refresh_rect_support,
                    suppress_output_support,
                    window_support_level,
                    ..
                } => {
                    self.stage.set_window_support_level(window_support_level);
                    if !self.stage.reactivate(
                        seq.io_channel_id(),
                        seq.user_channel_id(),
                        share_id,
                        enable_server_pointer,
                        pointer_software_rendering,
                        static_channel_chunk_size,
                    ) {
                        return Err("reactivation: invalid static channel chunk size".into());
                    }
                    // Frames composited during reactivation (e.g. the first EGFX frame after
                    // ResetGraphics) already live in `self.image`; keep it when it has the
                    // new size and only allocate a blank one otherwise.
                    if !reuse_image(
                        (self.image.width(), self.image.height()),
                        (desktop_size.width, desktop_size.height),
                    ) {
                        self.image = DecodedImage::new(
                            PixelFormat::BgrX32,
                            desktop_size.width,
                            desktop_size.height,
                        );
                    }
                    self.fastpath = input_flags
                        .intersects(InputFlags::FASTPATH_INPUT | InputFlags::FASTPATH_INPUT_2);
                    self.refresh_rect = refresh_rect_support;
                    self.suppress_output = suppress_output_support;
                    info!(
                        w = desktop_size.width,
                        h = desktop_size.height,
                        "reactivated"
                    );
                    return Ok(None);
                }
                ConnectionActivationState::Redirected { .. } => {
                    return Err("server redirected during reactivation".into());
                }
                _ => {}
            }
        }
    }

    /// Send a shutdown request and wait briefly for the server to acknowledge.
    async fn graceful_shutdown(&mut self, reader: &mut Reader) {
        let Ok(outputs) = self.stage.graceful_shutdown() else {
            return;
        };
        for o in outputs {
            if let ActiveStageOutput::ResponseFrame(f) = o
                && !matches!(
                    tokio::time::timeout(SHUTDOWN_WRITE, self.write(&f)).await,
                    Ok(Ok(()))
                )
            {
                return;
            }
        }
        let wait = async {
            loop {
                let Ok((action, payload)) = reader.read_pdu().await else {
                    return;
                };
                let Ok(outs) =
                    self.stage
                        .process(&mut self.image, action, &payload, reader.last_read_at())
                else {
                    return;
                };
                for o in outs {
                    match o {
                        ActiveStageOutput::Terminate(_) => return,
                        ActiveStageOutput::ResponseFrame(f)
                            if !matches!(
                                tokio::time::timeout(SHUTDOWN_WRITE, self.write(&f)).await,
                                Ok(Ok(()))
                            ) =>
                        {
                            return;
                        }
                        _ => {}
                    }
                }
            }
        };
        let _ = tokio::time::timeout(SHUTDOWN_WAIT, wait).await;
        // Then close the MCS domain like mstsc does (best effort).
        let ult =
            ironrdp_pdu::x224::X224(ironrdp_pdu::mcs::DisconnectProviderUltimatum::from_reason(
                ironrdp_pdu::mcs::DisconnectReason::UserRequested,
            ));
        if let Ok(bytes) = ironrdp_core::encode_vec(&ult) {
            let _ = tokio::time::timeout(SHUTDOWN_WRITE, self.write(&bytes)).await;
        }
    }
}

/// True when the existing image can be kept across reactivation (same desktop size).
fn reuse_image(old: (u16, u16), new: (u16, u16)) -> bool {
    old == new
}

/// True when `pdu` is an MCS Send Data Indication on a channel other than the I/O
/// channel (a static or dynamic virtual channel), or a Disconnect Provider Ultimatum;
/// the connector cannot consume either, the active stage turns them into data / `Terminate`.
fn is_other_channel_pdu(pdu: &[u8], io_channel_id: u16) -> bool {
    use ironrdp_pdu::mcs::McsMessage;
    use ironrdp_pdu::x224::X224;
    matches!(
        ironrdp_core::decode::<X224<McsMessage<'_>>>(pdu),
        Ok(X224(McsMessage::SendDataIndication(m))) if m.channel_id != io_channel_id
    ) || matches!(
        ironrdp_core::decode::<X224<McsMessage<'_>>>(pdu),
        Ok(X224(McsMessage::DisconnectProviderUltimatum(_)))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(l: u16, t: u16, r: u16, b: u16) -> InclusiveRectangle {
        InclusiveRectangle {
            left: l,
            top: t,
            right: r,
            bottom: b,
        }
    }

    #[test]
    fn image_reuse_only_on_equal_size() {
        assert!(reuse_image((1920, 1080), (1920, 1080)));
        assert!(!reuse_image((1920, 1080), (1280, 720)));
        assert!(!reuse_image((1280, 1080), (1920, 1080)));
    }

    #[test]
    fn dpu_is_routed_to_the_active_stage() {
        use ironrdp_pdu::mcs::{DisconnectProviderUltimatum, DisconnectReason};
        let b = ironrdp_core::encode_vec(&ironrdp_pdu::x224::X224(
            DisconnectProviderUltimatum::from_reason(DisconnectReason::ProviderInitiated),
        ))
        .unwrap();
        assert!(is_other_channel_pdu(&b, 1003));
    }

    #[test]
    fn other_channel_pdus_are_recognised() {
        use ironrdp_pdu::mcs::SendDataIndication;
        use ironrdp_pdu::x224::X224;
        let enc = |channel_id| {
            ironrdp_core::encode_vec(&X224(SendDataIndication {
                initiator_id: 1002,
                channel_id,
                user_data: std::borrow::Cow::Borrowed(&[1, 2, 3][..]),
            }))
            .unwrap()
        };
        // I/O channel 1003 is the connector's; static/dynamic channels are not.
        assert!(!is_other_channel_pdu(&enc(1003), 1003));
        assert!(is_other_channel_pdu(&enc(1004), 1003));
        // garbage and fast-path frames are left to the connector
        assert!(!is_other_channel_pdu(&[0x00, 0x05, 0x00], 1003));
        assert!(!is_other_channel_pdu(&[], 1003));
    }

    #[test]
    fn copy_region_is_tight_and_clipped() {
        // 4x3 image, pixel value = index
        let data: Vec<u8> = (0..4 * 3 * 4)
            .map(|i| u8::try_from(i % 251).unwrap())
            .collect();
        let f = copy_region(&data, 4, 3, &rect(1, 1, 2, 2)).unwrap();
        assert_eq!((f.x, f.y, f.width, f.height, f.stride), (1, 1, 2, 2, 8));
        assert_eq!(f.pixels.len(), 16);
        assert_eq!(&f.pixels[0..8], &data[(4 + 1) * 4..(4 + 3) * 4]);
        assert_eq!(&f.pixels[8..16], &data[(8 + 1) * 4..(8 + 3) * 4]);
        // clipped to image
        let f = copy_region(&data, 4, 3, &rect(2, 1, 100, 100)).unwrap();
        assert_eq!((f.width, f.height), (2, 2));
        // degenerate
        assert!(copy_region(&data, 4, 3, &rect(3, 3, 1, 1)).is_none());
        assert!(copy_region(&data, 0, 0, &rect(0, 0, 1, 1)).is_none());
        assert!(copy_region(&data[..8], 4, 3, &rect(0, 0, 3, 2)).is_none());
    }

    #[test]
    fn bounding_box() {
        let b = bounding(&[rect(5, 5, 6, 6), rect(1, 8, 3, 9)]).unwrap();
        assert_eq!((b.left, b.top, b.right, b.bottom), (1, 5, 6, 9));
        assert!(bounding(&[]).is_none());
    }

    #[test]
    fn backlog_tracks_queued_bytes() {
        let mut b = Backlog::default();
        for sz in [10, 20, 30] {
            b.push(sz);
        }
        assert_eq!(b.bytes(3), 60);
        assert_eq!(b.bytes(2), 50, "oldest frame was consumed");
        assert_eq!(b.bytes(0), 0);
        let (w, h) = (3840usize, 2160usize);
        assert!(
            w * h * 4 * 3 > MAX_INFLIGHT_BYTES,
            "three 4K frames exceed the byte budget"
        );
    }

    #[test]
    fn bands_merge_many_regions() {
        let rects: Vec<_> = (0..40)
            .map(|i| rect(i, i * 10, i + 5, i * 10 + 3))
            .collect();
        let merged = merge_bands(&rects);
        assert!(
            merged.len() <= MAX_REGIONS && merged.len() > 1,
            "{}",
            merged.len()
        );
        for r in &rects {
            assert!(
                merged.iter().any(|m| m.left <= r.left
                    && m.top <= r.top
                    && m.right >= r.right
                    && m.bottom >= r.bottom),
                "every rect is covered"
            );
        }
        // widely spread rows collapse to one box
        let spread: Vec<_> = (0..40).map(|i| rect(0, i * 200, 1, i * 200 + 1)).collect();
        assert_eq!(merge_bands(&spread).len(), 1);
    }

    #[test]
    fn terminate_mapping() {
        assert_eq!(
            map_terminate(&GracefulDisconnectReason::UserInitiated).0,
            DisconnectReason::UserInitiated
        );
        assert_eq!(
            map_terminate(&GracefulDisconnectReason::ServerInitiated).0,
            DisconnectReason::ServerInitiated
        );
        let (r, t) = map_terminate(&GracefulDisconnectReason::Other(
            "Logon failed: bad password".into(),
        ));
        assert!(matches!(r, DisconnectReason::AuthenticationFailed(_)) && t.is_none());
        let (r, t) = map_terminate(&GracefulDisconnectReason::Other(
            "The session was idle too long".into(),
        ));
        assert_eq!(r, DisconnectReason::ServerInitiated);
        assert_eq!(t.as_deref(), Some("The session was idle too long"));
    }

    #[test]
    fn layout_normalises_to_primary() {
        let m = |x, y, w, h, p| MonitorSpec {
            x,
            y,
            width: w,
            height: h,
            scale_percent: 100,
            is_primary: p,
        };
        let layout =
            build_layout(&[m(1920, 0, 1920, 1080, false), m(0, 0, 1920, 1080, true)]).unwrap();
        assert_eq!(layout.desktop_size(), (3840, 1080));
        assert!(build_layout(&[]).is_none());
        // primary not at origin: shifted
        let layout = build_layout(&[m(100, 50, 800, 600, true)]).unwrap();
        assert_eq!(layout.desktop_size(), (800, 600));
    }

    #[test]
    fn mouse_moves_coalesce() {
        let mv = |x| SessionInput::Command(EngineCommand::MouseMove { x, y: 0 });
        let key = SessionInput::Command(EngineCommand::Key {
            scancode: 1,
            extended: false,
            pressed: true,
        });
        let out = coalesce(vec![mv(1), mv(2), mv(3), key, mv(4)]);
        assert_eq!(out.len(), 3);
        assert!(matches!(
            out[0],
            SessionInput::Command(EngineCommand::MouseMove { x: 3, .. })
        ));
    }
}
