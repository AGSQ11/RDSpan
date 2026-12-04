//! UI <-> engine contract. The GUI sends [`EngineCommand`]s and receives
//! [`EngineEvent`]s over tokio channels; it never touches protocol state.
//!
//! # Engine layout
//!
//! | module | role |
//! |---|---|
//! | `config` | [`ConnectionSettings`] to `ironrdp_connector::Config` |
//! | `connect` | TCP, X.224, TLS + trust callback, CredSSP, redirection, strict NLA mode |
//! | `session` | active stage loop, frames, pointer, reactivation, resize debounce |
//! | `input` | [`EngineCommand`] to fast-path/slow-path input events |
//! | `channels` | [`channels::EngineContext`] and the channel hook points |
//! | `router` | trust/credential prompt routing and cancellation |
//! | `reconnect` | auto-reconnect backoff schedule |
//! | `runner` | orchestration (credentials, connect, reconnect) |
//!
//! # Settings to connector config
//!
//! See [`config::build_config`]; each mapped field is documented in `config.rs` and
//! covered by tests.

use std::fmt;
use std::thread;

use tokio::sync::mpsc;

pub mod audio;
pub mod channels;
pub mod clipboard;
pub mod config;
pub mod connect;
pub mod devices;
pub mod gateway;
pub mod h264;
pub mod input;
pub mod rail;
#[cfg(not(any(unix, windows)))]
compile_error!("rdspan-core supports Unix and Windows targets only");
#[cfg(unix)]
mod rdpdr;
// Windows: drives only, through the native backend of `ironrdp-rdpdr-native`.
#[cfg(windows)]
#[path = "rdpdr_windows.rs"]
mod rdpdr;
pub mod reconnect;
pub mod router;
pub mod runner;
#[cfg(feature = "smartcard")]
pub mod scard;
#[cfg(unix)]
mod serial;
pub mod session;
#[cfg(feature = "usb")]
pub mod usb;

use crate::settings::{ConnectionSettings, Credentials, MonitorSpec};

/// Pointer buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    /// Left button.
    Left,
    /// Middle button (wheel click).
    Middle,
    /// Right button.
    Right,
    /// Extra button 1 (back).
    X1,
    /// Extra button 2 (forward).
    X2,
}

/// Commands from the UI to the engine.
#[derive(Debug, Clone)]
pub enum EngineCommand {
    /// Keyboard scancode (RDP set 1).
    Key {
        scancode: u16,
        extended: bool,
        pressed: bool,
    },
    /// Unicode character input (for keys with no scancode).
    Unicode { ch: char, pressed: bool },
    /// Pointer position in remote desktop pixels.
    MouseMove { x: u16, y: u16 },
    /// Pointer button press/release.
    MouseButton { button: MouseButton, pressed: bool },
    /// Wheel rotation; `units` in 1/120 notches (WHEEL_DELTA), signed.
    Wheel { vertical: bool, units: i16 },
    /// Release every key and button currently considered pressed (focus loss).
    ReleaseAllKeys,
    /// Synchronise lock key state.
    SyncLocks {
        scroll: bool,
        num: bool,
        caps: bool,
        kana: bool,
    },
    /// Request a new desktop size (dynamic resolution).
    Resize {
        width: u16,
        height: u16,
        scale_percent: u32,
        physical_mm: Option<(u32, u32)>,
    },
    /// Request a multi-monitor layout.
    MonitorLayout(Vec<MonitorSpec>),
    /// Ask the server to resend the full screen.
    RefreshScreen,
    /// Answer to [`EngineEvent::TrustRequest`].
    TrustDecision {
        request_id: u64,
        accept: bool,
        remember: bool,
    },
    /// Answer to [`EngineEvent::CredentialsRequest`]; `None` means cancelled.
    CredentialsReply {
        request_id: u64,
        credentials: Option<Credentials>,
    },
    /// Close the session.
    Disconnect,
    /// Clipboard redirection command (see [`clipboard`]).
    Clipboard(clipboard::ClipboardCommand),
    /// Answer to [`EngineEvent::GatewayCredentialsRequest`]; `None` means cancelled.
    GatewayCredentialsReply {
        request_id: u64,
        credentials: Option<Credentials>,
    },
    /// RemoteApp command (see [`rail`]); ignored unless the session is in RemoteApp mode.
    Rail(rail::RailCommand),
}

/// A rectangle of changed pixels.
#[derive(Clone)]
pub struct FrameUpdate {
    /// Left edge in desktop pixels.
    pub x: u16,
    /// Top edge in desktop pixels.
    pub y: u16,
    /// Width in pixels.
    pub width: u16,
    /// Height in pixels.
    pub height: u16,
    /// Bytes per row of `pixels`.
    pub stride: usize,
    /// BGRX little endian, i.e. cairo `Format::Rgb24`.
    pub pixels: Vec<u8>,
}

impl fmt::Debug for FrameUpdate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrameUpdate")
            .field("x", &self.x)
            .field("y", &self.y)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("stride", &self.stride)
            .field("pixels_len", &self.pixels.len())
            .finish()
    }
}

/// Remote pointer changes.
#[derive(Clone)]
pub enum PointerEvent {
    /// Use the default (arrow) cursor.
    Default,
    /// Hide the cursor.
    Hidden,
    /// Server-side pointer position (for relative/hidden cursor cases).
    Position { x: u16, y: u16 },
    /// Cursor image, non-premultiplied RGBA.
    Bitmap {
        width: u16,
        height: u16,
        hotspot_x: u16,
        hotspot_y: u16,
        rgba: Vec<u8>,
    },
}

impl fmt::Debug for PointerEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Default => f.write_str("Default"),
            Self::Hidden => f.write_str("Hidden"),
            Self::Position { x, y } => write!(f, "Position({x}, {y})"),
            Self::Bitmap {
                width,
                height,
                hotspot_x,
                hotspot_y,
                rgba,
            } => write!(
                f,
                "Bitmap({width}x{height}, hotspot {hotspot_x},{hotspot_y}, {} bytes)",
                rgba.len()
            ),
        }
    }
}

/// Why a session ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisconnectReason {
    /// The user closed the session.
    UserInitiated,
    /// The server logged off or disconnected the session.
    ServerInitiated,
    /// Network failure or timeout.
    ConnectionLost(String),
    /// Logon failed.
    AuthenticationFailed(String),
    /// The user rejected the server certificate.
    CertificateRejected,
    /// Any other error.
    Error(String),
}

impl fmt::Display for DisconnectReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UserInitiated => f.write_str("Disconnected by user"),
            Self::ServerInitiated => f.write_str("Disconnected by the remote computer"),
            Self::ConnectionLost(m) => write!(f, "Connection lost: {m}"),
            Self::AuthenticationFailed(m) => write!(f, "Authentication failed: {m}"),
            Self::CertificateRejected => f.write_str("The server certificate was rejected"),
            Self::Error(m) => write!(f, "Error: {m}"),
        }
    }
}

/// Events from the engine to the UI.
#[derive(Debug, Clone)]
pub enum EngineEvent {
    /// Human readable progress ("Connecting...", "Securing remote connection...").
    Status(String),
    /// Session established.
    Connected {
        width: u16,
        height: u16,
        session_id: Option<u32>,
        server_name: String,
    },
    /// Pixels to paint.
    Frame(FrameUpdate),
    /// Desktop size changed; the UI must reallocate its surface.
    DesktopResized { width: u16, height: u16 },
    /// Pointer shape/position change.
    Pointer(PointerEvent),
    /// Ask the user whether to trust a server certificate.
    TrustRequest {
        request_id: u64,
        host: String,
        der: Vec<u8>,
        fingerprint_sha256: String,
        reason: String,
    },
    /// Ask the user for credentials.
    CredentialsRequest { request_id: u64, reason: String },
    /// Message shown by the server during logon.
    LogonMessage(String),
    /// Security warning about this connection (for example Network Level
    /// Authentication not in use). The UI shows a transient banner.
    Warning(String),
    /// Automatic reconnection in progress.
    Reconnecting { attempt: u32, max: u32 },
    /// Session ended; no further events follow.
    Disconnected(DisconnectReason),
    /// Non-fatal or startup error text.
    Error(String),
    /// Clipboard redirection event (see [`clipboard`]).
    Clipboard(clipboard::ClipboardEvent),
    /// Ask the user for the RD Gateway credentials (answer with
    /// [`EngineCommand::GatewayCredentialsReply`]). `gateway` is `host:port`.
    GatewayCredentialsRequest {
        request_id: u64,
        gateway: String,
        reason: String,
    },
    /// RemoteApp event (see [`rail`]).
    Rail(rail::RailEvent),
}

/// Capacity of the engine -> UI event channel.
pub const EVENT_CHANNEL_CAPACITY: usize = 256;

/// Channel pair for one session.
#[derive(Debug)]
pub struct EngineHandle {
    /// UI -> engine commands.
    pub commands: mpsc::UnboundedSender<EngineCommand>,
    /// Engine -> UI events.
    ///
    /// Bounded (capacity [`EVENT_CHANNEL_CAPACITY`]). The engine waits for the UI for
    /// every event except `Frame`s, which are dropped when the channel is full and
    /// replaced by one full-desktop frame as soon as there is room again.
    pub events: mpsc::Receiver<EngineEvent>,
}

/// Start a session on its own thread (tokio multi-thread runtime, 2 workers) and
/// return its channels immediately.
///
/// Two workers are required: the synchronous TLS trust callback blocks one worker
/// (`block_in_place`) while the router task, which delivers the UI's answer, runs on the other.
/// The engine emits exactly one final [`EngineEvent::Disconnected`].
pub fn spawn(settings: ConnectionSettings, credentials: Option<Credentials>) -> EngineHandle {
    spawn_with_monitors(settings, credentials, Vec::new())
}

/// Like [`spawn`], with the local monitors used for the initial multi monitor layout
/// (GCC Client Monitor Data; only when `use_multimon` or `span_monitors` is set). The
/// primary monitor is moved to 0,0 by the engine; other positions stay relative.
pub fn spawn_with_monitors(
    settings: ConnectionSettings,
    credentials: Option<Credentials>,
    monitors: Vec<MonitorSpec>,
) -> EngineHandle {
    // rustls cannot pick a provider when both ring and aws-lc-rs are linked (sspi pulls
    // aws-lc-rs); select ring once for the whole process. Fails harmlessly if already set.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (commands, cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, events) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
    let tx = event_tx.clone();
    let started = thread::Builder::new()
        .name("rdspan-engine".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("rdspan-engine-rt")
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = tx.try_send(EngineEvent::Disconnected(DisconnectReason::Error(
                        format!("runtime: {e}"),
                    )));
                    return;
                }
            };
            let panic_tx = tx.clone();
            rt.block_on(async move {
                let task = tokio::spawn(runner::run(settings, credentials, tx, cmd_rx, monitors));
                if let Err(e) = task.await {
                    let _ = panic_tx
                        .send(EngineEvent::Disconnected(DisconnectReason::Error(format!(
                            "engine task failed: {e}"
                        ))))
                        .await;
                }
            });
            // Do not wait for blocking tasks (getaddrinfo, device probes) that may hang.
            rt.shutdown_background();
        });
    if let Err(e) = started {
        let _ = event_tx.try_send(EngineEvent::Disconnected(DisconnectReason::Error(format!(
            "cannot start engine thread: {e}"
        ))));
    }
    EngineHandle { commands, events }
}
