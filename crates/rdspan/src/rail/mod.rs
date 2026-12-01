//! RemoteApp window manager: shows every window of a remote program (RAIL,
//! MS-RDPERP) as its own local GTK window, as mstsc does for `remoteapplicationmode:i:1`.
//!
//! # How it works
//!
//! The server draws all windows of the program into one desktop-sized bitmap and describes
//! each window (rectangle, title, style, visible region, z-order) with window orders that
//! the engine turns into [`RailEvent`]s. [`RailManager`] owns that bitmap ([`Framebuffer`])
//! and one [`window::RailWin`] per remote window; a local window paints its rectangle of
//! the bitmap clipped to the visible region, and forwards input in desktop coordinates.
//! Local move, resize, minimize, maximize and close go back as [`RailCommand`]s.
//!
//! # Integration (session code)
//!
//! In RemoteApp mode (`settings.remote_application_mode`) the session does not open the
//! normal canvas window. Instead:
//!
//! ```ignore
//! let fb = rail::Framebuffer::new(desktop_w, desktop_h);
//! let rail = rail::attach(&app, &settings, handle.commands.clone(), fb);
//! rail.set_on_all_closed(Box::new(move || { /* disconnect and exit the session */ }));
//! // in the engine event pump:
//! match ev {
//!     EngineEvent::Connected { width, height, .. }
//!     | EngineEvent::DesktopResized { width, height } => rail.handle_desktop_resized(width, height),
//!     EngineEvent::Frame(f) => rail.handle_frame(&f),
//!     EngineEvent::Pointer(p) => rail.handle_pointer(&p),
//!     EngineEvent::Rail(e) => rail.handle_event(e),
//!     _ => {}
//! }
//! ```
//!
//! # Limits
//!
//! * Positioning and z-order need X11 ([`x11`]); on Wayland windows are placed by the
//!   compositor and local moves cannot be reported.
//! * GTK4 offers no per-window icon or skip-taskbar API: icons appear only in local title
//!   bars; transient (owned) windows are the only ones hinted as secondary.
//! * Notification icons, the language bar and taskbar tabs are logged and ignored.

pub mod fb;
pub mod geom;
pub mod window;
pub mod x11;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use gtk4 as gtk;
use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use rdspan_core::engine::rail::{RailCommand, RailEvent, RailWindow};
use rdspan_core::engine::{EngineCommand, FrameUpdate, PointerEvent};
use rdspan_core::settings::ConnectionSettings;
use tokio::sync::mpsc::UnboundedSender;

pub use fb::Framebuffer;
pub use geom::Decorations;
use window::RailWin;

/// How long the window set must stay empty before the session is considered finished.
const EMPTY_GRACE: Duration = Duration::from_millis(1500);

struct Inner {
    app: gtk::Application,
    commands: UnboundedSender<EngineCommand>,
    fb: Framebuffer,
    windows: RefCell<HashMap<u32, Rc<RailWin>>>,
    decorations: Cell<Decorations>,
    cursor: RefCell<Option<gdk::Cursor>>,
    had_windows: Cell<bool>,
    empty_gen: Cell<u32>,
    on_all_closed: RefCell<Option<Rc<dyn Fn()>>>,
    /// Keeps the application alive while no window exists yet.
    _hold: gtk::gio::ApplicationHoldGuard,
}

/// Controller of all local windows of one RemoteApp session.
#[derive(Clone)]
pub struct RailManager {
    inner: Rc<Inner>,
}

const CSS: &str = "
window.rail-bare, window.rail-bare decoration { margin: 0; padding: 0; border: none; border-radius: 0; box-shadow: none; }
";

fn install_css() {
    let Some(display) = gdk::Display::default() else {
        return;
    };
    let provider = gtk::CssProvider::new();
    provider.load_from_string(CSS);
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

/// Create the manager for a RemoteApp session.
///
/// `commands` is the engine command sender (input and [`RailCommand`]s go through it) and
/// `framebuffer` the desktop bitmap the manager paints windows from; feed it with
/// [`RailManager::handle_frame`].
pub fn attach(
    app: &gtk::Application,
    settings: &ConnectionSettings,
    commands: UnboundedSender<EngineCommand>,
    framebuffer: Framebuffer,
) -> RailManager {
    install_css();
    tracing::info!(
        program = %settings.remote_application_program,
        name = %settings.remote_application_name,
        "RemoteApp window manager attached"
    );
    RailManager {
        inner: Rc::new(Inner {
            app: app.clone(),
            commands,
            fb: framebuffer,
            windows: RefCell::default(),
            decorations: Cell::new(Decorations::Auto),
            cursor: RefCell::new(None),
            had_windows: Cell::new(false),
            empty_gen: Cell::new(0),
            on_all_closed: RefCell::new(None),
            _hold: app.hold(),
        }),
    }
}

impl RailManager {
    /// The shared desktop bitmap.
    pub fn framebuffer(&self) -> &Framebuffer {
        &self.inner.fb
    }

    /// Choose when windows get local title bars (applies to windows created afterwards).
    pub fn set_decorations(&self, d: Decorations) {
        self.inner.decorations.set(d);
    }

    /// Run `f` once the last remote window is gone (after a short grace period).
    pub fn set_on_all_closed(&self, f: Box<dyn Fn()>) {
        *self.inner.on_all_closed.borrow_mut() = Some(Rc::from(f));
    }

    /// Number of open local windows.
    pub fn window_count(&self) -> usize {
        self.inner.windows.borrow().len()
    }

    /// Ids of the open windows.
    pub fn window_ids(&self) -> Vec<u32> {
        let mut v: Vec<u32> = self.inner.windows.borrow().keys().copied().collect();
        v.sort_unstable();
        v
    }

    /// The local GTK window of remote window `id`.
    pub fn gtk_window(&self, id: u32) -> Option<gtk::Window> {
        self.inner
            .windows
            .borrow()
            .get(&id)
            .map(|w| w.gtk().clone())
    }

    /// Apply a frame update to the desktop bitmap and redraw the windows it touches.
    pub fn handle_frame(&self, f: &FrameUpdate) {
        if !self.inner.fb.apply(f) {
            return;
        }
        let (x, y, w, h) = (
            i32::from(f.x),
            i32::from(f.y),
            i32::from(f.width),
            i32::from(f.height),
        );
        for win in self.inner.windows.borrow().values() {
            win.damage(x, y, w, h);
        }
    }

    /// The desktop was (re)allocated.
    pub fn handle_desktop_resized(&self, width: u16, height: u16) {
        self.inner.fb.resize(u32::from(width), u32::from(height));
        for win in self.inner.windows.borrow().values() {
            win.queue_draw();
        }
    }

    /// Remote pointer shape changes apply to every window.
    pub fn handle_pointer(&self, ev: &PointerEvent) {
        let cursor = match ev {
            PointerEvent::Default => None,
            PointerEvent::Hidden => gdk::Cursor::from_name("none", None),
            PointerEvent::Position { .. } => return,
            PointerEvent::Bitmap {
                width,
                height,
                hotspot_x,
                hotspot_y,
                rgba,
            } => {
                let (w, h) = (usize::from(*width), usize::from(*height));
                if w == 0 || h == 0 || rgba.len() < w * h * 4 {
                    tracing::warn!(w, h, len = rgba.len(), "invalid pointer bitmap");
                    return;
                }
                let bytes = glib::Bytes::from(&rgba[..w * h * 4]);
                let tex = gdk::MemoryTexture::new(
                    i32::from(*width),
                    i32::from(*height),
                    gdk::MemoryFormat::R8g8b8a8,
                    &bytes,
                    w * 4,
                );
                gdk::Cursor::from_texture(
                    &tex,
                    i32::from(*hotspot_x).min(i32::from(*width) - 1),
                    i32::from(*hotspot_y).min(i32::from(*height) - 1),
                    gdk::Cursor::from_name("default", None).as_ref(),
                )
                .into()
            }
        };
        for win in self.inner.windows.borrow().values() {
            win.set_cursor(cursor.as_ref());
        }
        *self.inner.cursor.borrow_mut() = cursor;
    }

    /// Close every local window (session over).
    pub fn close_all(&self) {
        let wins: Vec<Rc<RailWin>> = self
            .inner
            .windows
            .borrow_mut()
            .drain()
            .map(|(_, w)| w)
            .collect();
        for w in wins {
            w.destroy();
        }
    }

    /// Handle one RemoteApp event from the engine.
    pub fn handle_event(&self, ev: RailEvent) {
        match ev {
            RailEvent::Handshake {
                build_number,
                extended,
            } => tracing::info!(build_number, extended, "RemoteApp handshake complete"),
            RailEvent::ExecResult { result, executable } => {
                if result.is_ok() {
                    tracing::info!(%executable, "remote program started");
                } else {
                    tracing::error!("{}", result.describe(&executable));
                }
            }
            RailEvent::WindowCreated(w) | RailEvent::WindowUpdated(w) => self.upsert(&w),
            RailEvent::WindowIcon(i) => {
                if let Some(win) = self.get(i.window_id) {
                    win.set_icon(&i);
                }
            }
            RailEvent::WindowDeleted(id) => self.remove(id),
            RailEvent::WindowSurface(u) => {
                if let Some(win) = self.get(u.window_id) {
                    win.set_window_pixels(&u);
                }
            }
            RailEvent::NotifyIcon(n) => {
                tracing::info!(?n, "notification icon (not shown)");
            }
            RailEvent::LocalMoveSize {
                window_id,
                started,
                move_type,
                pos,
            } => {
                if started && let Some(win) = self.get(window_id) {
                    tracing::debug!(
                        window_id,
                        ?move_type,
                        ?pos,
                        "server asks for a local move/size"
                    );
                    win.begin_local_move(move_type);
                }
            }
            RailEvent::MinMaxInfo { window_id, info } => {
                tracing::debug!(window_id, ?info, "window size limits (informational)");
            }
            RailEvent::ZOrder(top_first) => {
                // Raise from the bottom up so the first id ends on top.
                for id in top_first.iter().rev() {
                    if let Some(win) = self.get(*id) {
                        win.raise();
                    }
                }
            }
            RailEvent::ActiveWindow(Some(id)) => {
                if let Some(win) = self.get(id) {
                    win.present();
                }
            }
            RailEvent::ActiveWindow(None) => {}
            RailEvent::Cloak { window_id, cloaked } => {
                if let Some(win) = self.get(window_id) {
                    win.set_cloaked(cloaked);
                }
            }
            RailEvent::AppId { window_id, app_id } => {
                tracing::info!(window_id, %app_id, "application id");
            }
            RailEvent::Reset => self.close_all(),
        }
    }

    fn get(&self, id: u32) -> Option<Rc<RailWin>> {
        self.inner.windows.borrow().get(&id).cloned()
    }

    fn owner_window(&self, owner: u32) -> Option<gtk::Window> {
        (owner != 0)
            .then(|| self.get(owner).map(|w| w.gtk().clone()))
            .flatten()
    }

    fn upsert(&self, w: &RailWindow) {
        if let Some(win) = self.get(w.id) {
            win.update(w, self.owner_window(w.owner).as_ref());
            return;
        }
        // Hidden or empty windows (IME helpers, message windows) get no local window until
        // the server shows them.
        if w.show_state == rdspan_core::engine::rail::RailShowState::Hidden
            || w.rect.is_empty()
            || w.cloaked
        {
            tracing::trace!(win = %geom::describe(w), "not creating a local window yet");
            return;
        }
        let win = RailWin::new(
            &self.inner.app,
            w,
            &self.inner.fb,
            &self.inner.commands,
            self.inner.decorations.get(),
            self.owner_window(w.owner).as_ref(),
        );
        if let Some(c) = self.inner.cursor.borrow().as_ref() {
            win.set_cursor(Some(c));
        }
        self.inner.windows.borrow_mut().insert(w.id, win);
        self.inner.had_windows.set(true);
        self.inner
            .empty_gen
            .set(self.inner.empty_gen.get().wrapping_add(1));
        if w.active {
            let _ = self
                .inner
                .commands
                .send(EngineCommand::Rail(RailCommand::Activate {
                    window_id: w.id,
                    enabled: true,
                }));
        }
    }

    fn remove(&self, id: u32) {
        let Some(win) = self.inner.windows.borrow_mut().remove(&id) else {
            return;
        };
        win.destroy();
        if self.inner.windows.borrow().is_empty() && self.inner.had_windows.get() {
            self.schedule_all_closed();
        }
    }

    fn schedule_all_closed(&self) {
        let token = self.inner.empty_gen.get().wrapping_add(1);
        self.inner.empty_gen.set(token);
        let me = self.clone();
        glib::timeout_add_local_once(EMPTY_GRACE, move || {
            if me.inner.empty_gen.get() == token && me.inner.windows.borrow().is_empty() {
                let cb = me.inner.on_all_closed.borrow().clone();
                if let Some(cb) = cb {
                    cb();
                }
            }
        });
    }
}
