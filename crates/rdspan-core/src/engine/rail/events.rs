//! Contract types of the RemoteApp (RAIL) feature: [`RailEvent`] (engine to UI) and
//! [`RailCommand`] (UI to engine), plus the window model they carry.
//!
//! All coordinates are remote desktop (virtual screen) pixels. The engine merges the
//! partial window orders of the server, so every [`RailEvent::WindowCreated`] /
//! [`RailEvent::WindowUpdated`] carries a complete [`RailWindow`] snapshot.

use std::fmt;

/// `WS_*` window style bits that matter for local window decisions.
pub mod style {
    /// `WS_POPUP`.
    pub const POPUP: u32 = 0x8000_0000;
    /// `WS_CAPTION` (`WS_BORDER | WS_DLGFRAME`).
    pub const CAPTION: u32 = 0x00C0_0000;
    /// `WS_SYSMENU`.
    pub const SYSMENU: u32 = 0x0008_0000;
    /// `WS_THICKFRAME`.
    pub const THICKFRAME: u32 = 0x0004_0000;
    /// `WS_MINIMIZEBOX`.
    pub const MINIMIZEBOX: u32 = 0x0002_0000;
    /// `WS_MAXIMIZEBOX`.
    pub const MAXIMIZEBOX: u32 = 0x0001_0000;
    /// `WS_EX_TOPMOST`.
    pub const EX_TOPMOST: u32 = 0x0000_0008;
    /// `WS_EX_TOOLWINDOW`.
    pub const EX_TOOLWINDOW: u32 = 0x0000_0080;
    /// `WS_EX_APPWINDOW`.
    pub const EX_APPWINDOW: u32 = 0x0004_0000;
    /// `WS_EX_NOACTIVATE`.
    pub const EX_NOACTIVATE: u32 = 0x0800_0000;
}

/// Axis-aligned rectangle, right and bottom exclusive.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RailRect {
    /// Left edge.
    pub left: i32,
    /// Top edge.
    pub top: i32,
    /// Right edge (exclusive).
    pub right: i32,
    /// Bottom edge (exclusive).
    pub bottom: i32,
}

impl RailRect {
    /// Rectangle from origin and size (sizes saturate at `i32::MAX`).
    pub fn from_origin_size(x: i32, y: i32, width: u32, height: u32) -> Self {
        let w = i32::try_from(width).unwrap_or(i32::MAX);
        let h = i32::try_from(height).unwrap_or(i32::MAX);
        Self {
            left: x,
            top: y,
            right: x.saturating_add(w),
            bottom: y.saturating_add(h),
        }
    }

    /// Width, never negative.
    pub fn width(&self) -> i32 {
        self.right.saturating_sub(self.left).max(0)
    }

    /// Height, never negative.
    pub fn height(&self) -> i32 {
        self.bottom.saturating_sub(self.top).max(0)
    }

    /// Whether the rectangle encloses no pixel.
    pub fn is_empty(&self) -> bool {
        self.width() == 0 || self.height() == 0
    }

    /// The same rectangle moved by `(dx, dy)`.
    pub fn translated(&self, dx: i32, dy: i32) -> Self {
        Self {
            left: self.left.saturating_add(dx),
            top: self.top.saturating_add(dy),
            right: self.right.saturating_add(dx),
            bottom: self.bottom.saturating_add(dy),
        }
    }

    /// Whether `(x, y)` lies inside.
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }
}

/// Show state of a remote window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RailShowState {
    /// Hidden (`SW_HIDE`).
    Hidden,
    /// Minimized (`SW_SHOWMINIMIZED`).
    Minimized,
    /// Maximized (`SW_SHOWMAXIMIZED`).
    Maximized,
    /// Normal (`SW_SHOWNORMAL`).
    #[default]
    Normal,
}

/// Complete state of one remote window.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RailWindow {
    /// Server window id.
    pub id: u32,
    /// Owner window id, `0` for none.
    pub owner: u32,
    /// `WS_*` style.
    pub style: u32,
    /// `WS_EX_*` extended style.
    pub ex_style: u32,
    /// Show state.
    pub show_state: RailShowState,
    /// Window text.
    pub title: String,
    /// Window rectangle (frame included) in desktop coordinates.
    pub rect: RailRect,
    /// Client area in desktop coordinates.
    pub client_rect: RailRect,
    /// Origin of [`Self::visible_region`] in desktop coordinates.
    pub visible_offset: (i32, i32),
    /// Visible region, relative to [`Self::visible_offset`]. Empty means "all of `rect`".
    pub visible_region: Vec<RailRect>,
    /// Window shape, relative to the window origin (may be empty).
    pub shape: Vec<RailRect>,
    /// Resize margins `(left, right, top, bottom)`.
    pub resize_margins: (u32, u32, u32, u32),
    /// The server asks for no taskbar button.
    pub taskbar_hidden: bool,
    /// The window is the active window.
    pub active: bool,
    /// The window is cloaked (should not be shown).
    pub cloaked: bool,
}

impl RailWindow {
    /// Visible region in desktop coordinates; the window rectangle when no region is known.
    pub fn visible_rects(&self) -> Vec<RailRect> {
        if self.visible_region.is_empty() {
            return vec![self.rect];
        }
        let (dx, dy) = self.visible_offset;
        self.visible_region
            .iter()
            .map(|r| r.translated(dx, dy))
            .collect()
    }

    /// Whether the server draws a frame around the client area.
    pub fn has_server_frame(&self) -> bool {
        self.rect != self.client_rect && !self.client_rect.is_empty()
    }

    /// `WS_EX_TOOLWINDOW`: no taskbar entry, small frame.
    pub fn is_tool_window(&self) -> bool {
        self.ex_style & style::EX_TOOLWINDOW != 0 && self.ex_style & style::EX_APPWINDOW == 0
    }

    /// Popup style without a caption (menus, tooltips, drop-downs).
    pub fn is_popup_without_caption(&self) -> bool {
        self.style & style::POPUP != 0 && self.style & style::CAPTION != style::CAPTION
    }

    /// `WS_EX_NOACTIVATE`.
    pub fn is_no_activate(&self) -> bool {
        self.ex_style & style::EX_NOACTIVATE != 0
    }

    /// `WS_EX_TOPMOST`.
    pub fn is_topmost(&self) -> bool {
        self.ex_style & style::EX_TOPMOST != 0
    }

    /// `WS_THICKFRAME`.
    pub fn is_resizable(&self) -> bool {
        self.style & style::THICKFRAME != 0
    }

    /// Whether the window should have a taskbar/dock entry.
    pub fn wants_taskbar_entry(&self) -> bool {
        !self.taskbar_hidden && self.owner == 0 && !self.is_tool_window()
    }
}

/// An icon of a remote window, converted to RGBA.
#[derive(Clone, PartialEq, Eq)]
pub struct RailIcon {
    /// Window the icon belongs to.
    pub window_id: u32,
    /// Large (taskbar/Alt+Tab) icon rather than the small one.
    pub big: bool,
    /// Taskbar overlay icon.
    pub overlay: bool,
    /// Width in pixels.
    pub width: u16,
    /// Height in pixels.
    pub height: u16,
    /// Non-premultiplied RGBA, row-major, top-down, `width * height * 4` bytes.
    pub rgba: Vec<u8>,
}

impl fmt::Debug for RailIcon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "RailIcon(window {}, {}x{}, big {}, overlay {})",
            self.window_id, self.width, self.height, self.big, self.overlay
        )
    }
}

/// Pixels of a window delivered by the graphics pipeline (surface mapped to a window).
#[derive(Clone, PartialEq, Eq)]
pub struct RailSurfaceUpdate {
    /// Window the pixels belong to.
    pub window_id: u32,
    /// Window content width the surface is presented at.
    pub width: u16,
    /// Window content height.
    pub height: u16,
    /// Changed region in window coordinates (right/bottom exclusive).
    pub region: RailRect,
    /// RGBA pixels of `region`, row-major.
    pub rgba: Vec<u8>,
}

impl fmt::Debug for RailSurfaceUpdate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "RailSurfaceUpdate(window {}, {}x{}, region {:?}, {} bytes)",
            self.window_id,
            self.width,
            self.height,
            self.region,
            self.rgba.len()
        )
    }
}

/// What happened to a notification (tray) icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RailNotifyKind {
    /// Created.
    Created,
    /// Properties changed.
    Updated,
    /// Removed.
    Deleted,
}

/// A notification icon order (logged by the UI for now).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RailNotifyIcon {
    /// Owning window.
    pub window_id: u32,
    /// Notification icon id within the window.
    pub notify_icon_id: u32,
    /// Create, update or delete.
    pub kind: RailNotifyKind,
    /// Tooltip text when present.
    pub tooltip: Option<String>,
}

/// Local move/size kinds of [MS-RDPERP] 2.2.2.7.2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RailMoveType {
    /// Resize from the left edge.
    Left,
    /// Resize from the right edge.
    Right,
    /// Resize from the top edge.
    Top,
    /// Resize from the top-left corner.
    TopLeft,
    /// Resize from the top-right corner.
    TopRight,
    /// Resize from the bottom edge.
    Bottom,
    /// Resize from the bottom-left corner.
    BottomLeft,
    /// Resize from the bottom-right corner.
    BottomRight,
    /// Move by mouse.
    Move,
    /// Move by keyboard.
    KeyMove,
    /// Resize by keyboard.
    KeySize,
}

/// Window size limits from a MinMaxInfo PDU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RailMinMax {
    /// Maximized size.
    pub max_size: (i16, i16),
    /// Maximized position.
    pub max_pos: (i16, i16),
    /// Minimum tracking size.
    pub min_track: (i16, i16),
    /// Maximum tracking size.
    pub max_track: (i16, i16),
}

/// Result of the server-side program start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RailExecResult {
    /// Started.
    Ok,
    /// The RAIL hook is not loaded on the server.
    HookNotLoaded,
    /// The request could not be decoded.
    DecodeFailed,
    /// The program is not in the server's RemoteApp allow list.
    NotInAllowlist,
    /// The file or program was not found.
    FileNotFound,
    /// Generic failure.
    Fail,
    /// The session is locked.
    SessionLocked,
    /// A code this client does not know.
    Unknown(u16),
}

impl RailExecResult {
    /// Whether the program was started.
    pub fn is_ok(self) -> bool {
        self == Self::Ok
    }

    /// Text for the user, in the manner of mstsc's RemoteApp error dialog.
    pub fn describe(self, program: &str) -> String {
        let why = match self {
            Self::Ok => return format!("The remote computer started {program}"),
            Self::HookNotLoaded => "the RemoteApp component is not loaded on the remote computer",
            Self::DecodeFailed => "the remote computer could not read the request",
            Self::NotInAllowlist => "the program is not in the list of allowed RemoteApp programs",
            Self::FileNotFound => "the program or file was not found",
            Self::Fail => "the program failed to start",
            Self::SessionLocked => "the remote session is locked",
            Self::Unknown(_) => "the remote computer reported an unknown error",
        };
        format!("The remote computer could not start the program {program}: {why}")
    }
}

/// RemoteApp events from the engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RailEvent {
    /// The RAIL handshake with the server completed and the program start was requested.
    Handshake {
        /// Server build number.
        build_number: u32,
        /// The server used the extended handshake.
        extended: bool,
    },
    /// The server answered the program start request.
    ExecResult {
        /// Result code.
        result: RailExecResult,
        /// Program as the server reports it.
        executable: String,
    },
    /// A new remote window.
    WindowCreated(RailWindow),
    /// An existing window changed (complete snapshot).
    WindowUpdated(RailWindow),
    /// An icon for a window.
    WindowIcon(RailIcon),
    /// A window was destroyed.
    WindowDeleted(u32),
    /// Window pixels from the graphics pipeline.
    WindowSurface(RailSurfaceUpdate),
    /// Notification icon activity (not shown yet).
    NotifyIcon(RailNotifyIcon),
    /// The server wants the client to run a local move/size loop (start) or reports its end.
    LocalMoveSize {
        /// Window id.
        window_id: u32,
        /// `true` at the start, `false` at the end.
        started: bool,
        /// Kind of operation.
        move_type: RailMoveType,
        /// Start: pointer position; end: final top-left corner.
        pos: (i16, i16),
    },
    /// Size limits of a window.
    MinMaxInfo {
        /// Window id.
        window_id: u32,
        /// The limits.
        info: RailMinMax,
    },
    /// Window order, topmost first.
    ZOrder(Vec<u32>),
    /// Active window (`None`: no RemoteApp window is active).
    ActiveWindow(Option<u32>),
    /// Cloak state change.
    Cloak {
        /// Window id.
        window_id: u32,
        /// New state.
        cloaked: bool,
    },
    /// Application id of a window (answer to [`RailCommand::GetAppId`]).
    AppId {
        /// Window id.
        window_id: u32,
        /// Application user model id.
        app_id: String,
    },
    /// The server stopped monitoring the desktop or resent its state: every window is gone.
    Reset,
}

/// System commands a local window can request ([MS-RDPERP] 2.2.2.6.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RailSysCommand {
    /// `SC_SIZE`.
    Size,
    /// `SC_MOVE`.
    Move,
    /// `SC_MINIMIZE`.
    Minimize,
    /// `SC_MAXIMIZE`.
    Maximize,
    /// `SC_CLOSE`.
    Close,
    /// `SC_KEYMENU`.
    KeyMenu,
    /// `SC_RESTORE`.
    Restore,
    /// `SC_DEFAULT`.
    Default,
}

/// RemoteApp commands from the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RailCommand {
    /// A local window gained or lost focus.
    Activate {
        /// Window id.
        window_id: u32,
        /// Gained (`true`) or lost.
        enabled: bool,
    },
    /// Minimize, maximize, restore, close.
    SysCommand {
        /// Window id.
        window_id: u32,
        /// Command.
        command: RailSysCommand,
    },
    /// Show the remote system menu at a position (desktop coordinates).
    SystemMenu {
        /// Window id.
        window_id: u32,
        /// X.
        x: i16,
        /// Y.
        y: i16,
    },
    /// Mouse event on a notification icon.
    NotifyEvent {
        /// Window id.
        window_id: u32,
        /// Notification icon id.
        notify_icon_id: u32,
        /// Windows message (`WM_LBUTTONDOWN` ...).
        message: u32,
    },
    /// The window was moved or resized locally (desktop coordinates, right/bottom exclusive).
    WindowMove {
        /// Window id.
        window_id: u32,
        /// New rectangle.
        rect: RailRect,
    },
    /// The window was snapped (same payload as a move).
    SnapArrange {
        /// Window id.
        window_id: u32,
        /// New rectangle.
        rect: RailRect,
    },
    /// Replace the client status flags.
    ClientStatus {
        /// `TS_RAIL_CLIENTSTATUS_*` flags.
        flags: u32,
    },
    /// Tell the server a local window is cloaked.
    Cloak {
        /// Window id.
        window_id: u32,
        /// Cloaked or not.
        cloaked: bool,
    },
    /// Ask for the application id of a window.
    GetAppId {
        /// Window id.
        window_id: u32,
    },
}
