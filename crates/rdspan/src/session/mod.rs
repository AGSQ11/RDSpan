//! The remote session window: canvas, input, connection bar, status and dialogs.
//!
//! Entry point: [`open_session_with_monitors`]. The window owns the [`EngineHandle`]: it pumps
//! engine events on the GLib main loop and sends input commands back.

pub mod canvas;
pub mod connection_bar;
pub mod dialogs;
pub mod input;
pub mod monitors;
pub mod remoteapp;
pub mod screenshot;
pub mod winpos;

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use gtk4 as gtk;
use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use rdspan_core::engine::{DisconnectReason, EngineCommand, EngineEvent, EngineHandle};
use rdspan_core::settings::{ConnectionSettings, Credentials, ScreenMode};
use tokio::sync::mpsc::UnboundedSender;

use canvas::{Canvas, ViewMode, ZOOM_LEVELS};
use connection_bar::{BarActions, BarConfig, ConnectionBar};
use monitors::{Plan, Slot};
use rdspan_core::app_state::PersistencePolicy;
use winpos::WinPos;

/// Debounce for dynamic resolution requests.
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(400);
/// Maximum wait for the engine to confirm a disconnect on close.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a logon message banner stays visible.
const BANNER_TIME: Duration = Duration::from_secs(6);
/// How long the "Screenshot copied" banner stays visible.
const SHOT_BANNER_TIME: Duration = Duration::from_secs(2);
/// mstsc's window title suffix.
const TITLE_SUFFIX: &str = "Remote Desktop Connection";

const CSS: &str = "
.rdspan-status { background: rgba(0,0,0,0.72); color: white; border-radius: 10px; padding: 14px 24px; font-size: 14pt; }
.rdspan-banner { background: rgba(32,32,32,0.85); color: white; border-radius: 8px; padding: 8px 16px; }
.rdspan-bar { background: rgba(20,40,80,0.92); color: white; border-radius: 0 0 10px 10px; padding: 4px 10px; }
.rdspan-bar button { color: white; }
.rdspan-bar-title { font-weight: bold; }
window.fullscreen, window.fullscreen.solid-csd, window.fullscreen.csd { margin: 0; border: none; border-radius: 0; box-shadow: none; padding: 0; }
.rdspan-warn { color: #c01c28; font-weight: bold; }
";

#[derive(Clone, Copy, PartialEq, Eq)]
enum CloseState {
    Open,
    Closing,
    Disconnected,
    Closed,
}

/// How a multi monitor session is opened.
pub struct MultiOptions {
    /// What to send to the server and which windows to open.
    pub plan: Plan,
    /// Fullscreen each window on its monitor (false in the demo).
    pub fullscreen: bool,
}

/// A per monitor window besides the primary one.
struct Secondary {
    /// Position in `plan.slots`.
    pos: usize,
    slot: Slot,
    window: gtk::ApplicationWindow,
    canvas: Canvas,
    status: gtk::Label,
}

/// State of a session with one window per monitor.
struct Multi {
    plan: Plan,
    primary_slot: Slot,
    others: Vec<Secondary>,
    /// Per monitor windows are shown (false after Ctrl+Alt+Break: one desktop window).
    active: Cell<bool>,
    fullscreen: bool,
}

struct Inner {
    window: gtk::ApplicationWindow,
    canvas: Canvas,
    multi: Option<Multi>,
    need_refresh: Cell<bool>,
    layout_sent: Cell<bool>,
    commands: UnboundedSender<EngineCommand>,
    initial_credentials: Credentials,
    settings: ConnectionSettings,
    dynamic: bool,
    physical_mm: Option<(u32, u32)>,
    state: Cell<CloseState>,
    on_close: Box<dyn Fn()>,
    reconnect: RefCell<Option<Rc<dyn Fn()>>>,
    pending_trust: RefCell<HashSet<u64>>,
    pending_creds: RefCell<HashSet<u64>>,
    trust_windows: RefCell<Vec<glib::WeakRef<gtk::Window>>>,
    status: gtk::Label,
    banner: gtk::Label,
    banner_gen: Cell<u32>,
    bar: Rc<ConnectionBar>,
    header: gtk::HeaderBar,
    got_frame: Cell<bool>,
    connected: Cell<bool>,
    frames_applied: Cell<u64>,
    resize_gen: Cell<u32>,
    last_resize: Cell<Option<(u16, u16)>>,
    keepalive: RefCell<Option<Rc<Inner>>>,
    clipboard: Option<crate::clipboard::ClipboardBridge>,
    /// `winposstr` captured when the session closed (windowed single window sessions).
    last_winpos: RefCell<Option<String>>,
}

/// A remote session window.
#[derive(Clone)]
pub struct SessionWindow {
    inner: Rc<Inner>,
}

fn install_css() {
    let Some(display) = gtk::gdk::Display::default() else {
        return;
    };
    let provider = gtk::CssProvider::new();
    provider.load_from_data(CSS);
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

fn first_monitor_size(display: &gtk::gdk::Display) -> Option<(i32, i32)> {
    let m = display
        .monitors()
        .item(0)?
        .downcast::<gtk::gdk::Monitor>()
        .ok()?;
    let g = m.geometry();
    Some((g.width(), g.height()))
}

fn monitor_mm(window: &gtk::ApplicationWindow) -> Option<(u32, u32)> {
    let display = WidgetExt::display(window);
    let surface = window.surface()?;
    let m = display
        .monitor_at_surface(&surface)
        .or_else(|| display.monitors().item(0)?.downcast().ok())?;
    let (w, h) = (m.width_mm(), m.height_mm());
    (w > 0 && h > 0).then_some((w as u32, h as u32))
}

/// mstsc window title: `<host> - Remote Desktop Connection`.
fn window_title(host: &str) -> String {
    format!("{host} - {TITLE_SUFFIX}")
}

fn status_label(css: &str, valign: gtk::Align) -> gtk::Label {
    let l = gtk::Label::new(None);
    l.add_css_class(css);
    l.set_halign(gtk::Align::Center);
    l.set_valign(valign);
    l.set_visible(false);
    l.set_can_target(false);
    l
}

/// Apply a saved placement: size (clamped to the first monitor), maximized state and, on
/// X11 once the window is mapped, the position (GTK4 cannot place windows on Wayland).
fn apply_winpos(window: &gtk::ApplicationWindow, p: &WinPos) {
    let Some((mut w, mut h)) = p.size() else {
        return;
    };
    let mon = first_monitor_size(&WidgetExt::display(window));
    if let Some((mw, mh)) = mon {
        w = w.min(mw);
        h = h.min(mh);
    }
    window.set_default_size(w, h);
    if p.maximized() {
        window.maximize();
        return;
    }
    // The saved rectangle must keep 64x64 px on some monitor.
    let monitors: Vec<(i32, i32, i32, i32)> = WidgetExt::display(window)
        .monitors()
        .iter::<gtk::gdk::Monitor>()
        .filter_map(Result::ok)
        .map(|m| {
            let g = m.geometry();
            (g.x(), g.y(), g.width(), g.height())
        })
        .collect();
    if (WinPos {
        right: p.left + w,
        bottom: p.top + h,
        ..*p
    })
    .visible_on(&monitors)
    {
        let (x, y) = (p.left, p.top);
        let once = Cell::new(true);
        window.connect_map(move |win| {
            if once.replace(false) {
                crate::rail::x11::move_resize(win.upcast_ref(), x, y, None);
            }
        });
    }
}

/// Fullscreen `window` on the monitor of `slot`: its stored object while valid, else the
/// monitor with the same connector name, else the current monitor.
fn fullscreen_on(window: &gtk::ApplicationWindow, slot: &Slot) {
    match monitors::resolve_monitor(&WidgetExt::display(window), slot) {
        Some(m) => window.fullscreen_on_monitor(&m),
        None => {
            if slot.monitor.is_some() {
                tracing::warn!(connector = ?slot.connector, "monitor is gone: fullscreen on the current monitor");
            }
            window.fullscreen()
        }
    }
}

/// Create and show the session window for `handle`, with an explicit multi monitor plan (`None`: one window, the
/// behaviour of a single monitor session).
pub fn open_session_with_monitors(
    app: &gtk::Application,
    settings: &ConnectionSettings,
    handle: EngineHandle,
    on_close: Box<dyn Fn()>,
    multi_opts: Option<MultiOptions>,
) -> SessionWindow {
    install_css();
    let EngineHandle {
        commands,
        mut events,
    } = handle;
    // One monitor selected: the single window path, but fullscreen at the monitor size.
    let single_monitor = multi_opts.as_ref().is_some_and(|o| o.plan.slots.len() == 1);
    let is_multi = multi_opts.as_ref().is_some_and(|o| o.plan.slots.len() > 1);
    let smart = settings.smart_sizing && multi_opts.is_none();
    let dynamic = settings.dynamic_resolution && !smart && multi_opts.is_none();
    let (dw, dh) = match &multi_opts {
        Some(o) => o.plan.desktop,
        None => (
            settings.desktop_width.unwrap_or(1024),
            settings.desktop_height.unwrap_or(768),
        ),
    };
    let canvas = Canvas::new(dw, dh, smart);
    let single_slot = multi_opts
        .as_ref()
        .filter(|_| single_monitor)
        .map(|o| o.plan.slots[0].clone());
    let primary_slot = multi_opts
        .as_ref()
        .filter(|_| is_multi)
        .map(|o| o.plan.primary().clone());
    if let Some(slot) = &primary_slot {
        canvas.set_view(Some(slot.view));
    }

    let title = if settings.full_address.is_empty() {
        "Remote Desktop".to_string()
    } else {
        settings.full_address.clone()
    };
    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title(window_title(&title))
        .build();

    // Header bar with the zoom menu (hidden in full screen).
    let header = gtk::HeaderBar::new();
    window.set_titlebar(Some(&header));
    if !smart {
        let menu = gio::Menu::new();
        for z in ZOOM_LEVELS {
            let item = gio::MenuItem::new(Some(&format!("{z}%")), None);
            item.set_action_and_target_value(Some("win.zoom"), Some(&z.to_variant()));
            menu.append_item(&item);
        }
        let button = gtk::MenuButton::builder()
            .label("Zoom")
            .menu_model(&menu)
            .build();
        header.pack_end(&button);
        let action = gio::SimpleAction::new_stateful(
            "zoom",
            Some(glib::VariantTy::UINT32),
            &100u32.to_variant(),
        );
        window.add_action(&action);
        let canvas = canvas.clone();
        action.connect_activate(move |a, param| {
            if let Some(p) = param
                && let Some(z) = p.get::<u32>()
            {
                canvas.set_zoom(z);
                a.set_state(p);
            }
        });
    }

    // Window size: fit the desktop when it fits the monitor, else scroll.
    let sf = window.scale_factor().max(1);
    let (ww, wh) = (dw as i32 / sf, dh as i32 / sf);
    if let Some(slot) = &primary_slot {
        let s = slot.scale.max(1);
        window.set_default_size(
            (slot.view.w as i32 / s).max(1),
            (slot.view.h as i32 / s).max(1),
        );
    } else {
        match first_monitor_size(&WidgetExt::display(&window)) {
            Some((mw, mh)) if !smart && (ww > mw - 40 || wh > mh - 140) => {
                window.set_default_size((ww).min(mw - 40), (wh).min(mh - 140));
            }
            _ if smart => window.set_default_size(ww.min(1280), wh.min(800)),
            _ => {
                canvas.widget().set_propagate_natural_width(true);
                canvas.widget().set_propagate_natural_height(true);
            }
        }
    }

    // winposstr: restore the saved size (and maximized state, and the position on X11).
    if multi_opts.is_none()
        && settings.screen_mode != ScreenMode::FullScreen
        && let Some(p) = WinPos::parse(&settings.winposstr)
    {
        apply_winpos(&window, &p);
    }

    // Content: overlay with canvas, status label, banner and connection bar.
    let overlay = gtk::Overlay::new();
    overlay.set_child(Some(canvas.widget()));
    let status = status_label("rdspan-status", gtk::Align::Center);
    status.set_label("Initiating remote connection...");
    status.set_visible(true);
    let banner = status_label("rdspan-banner", gtk::Align::End);
    banner.set_margin_bottom(24);
    overlay.add_overlay(&status);
    overlay.add_overlay(&banner);
    window.set_child(Some(&overlay));

    let weak_slot: Rc<RefCell<Option<std::rc::Weak<Inner>>>> = Rc::default();
    let bar = {
        let (w1, slot, slot2, slot3) = (
            window.clone(),
            weak_slot.clone(),
            weak_slot.clone(),
            weak_slot.clone(),
        );
        ConnectionBar::new(
            BarConfig {
                title: title.clone(),
                pinned: settings.pin_connection_bar,
                enabled: settings.display_connection_bar,
            },
            BarActions {
                minimize: Box::new(move || {
                    if let Some(i) = slot3.borrow().as_ref().and_then(std::rc::Weak::upgrade) {
                        i.minimize_all();
                    } else {
                        w1.minimize();
                    }
                }),
                restore: Box::new(move || {
                    if let Some(i) = slot2.borrow().as_ref().and_then(std::rc::Weak::upgrade) {
                        i.restore_window();
                    }
                }),
                close: Box::new(move || {
                    if let Some(i) = slot.borrow().as_ref().and_then(std::rc::Weak::upgrade) {
                        i.begin_close();
                    }
                }),
            },
        )
    };
    bar.attach(&overlay, &window);

    let multi = match (&multi_opts, primary_slot.clone()) {
        (Some(o), Some(primary_slot)) => {
            let others = o
                .plan
                .slots
                .iter()
                .enumerate()
                .filter(|(_, sl)| !sl.is_primary)
                .map(|(pos, sl)| {
                    let c = canvas.new_sibling(sl.view);
                    let w = gtk::ApplicationWindow::builder()
                        .application(app)
                        .title(window_title(&format!("{title} (monitor {})", pos + 1)))
                        .build();
                    let ov = gtk::Overlay::new();
                    ov.set_child(Some(c.widget()));
                    let st = status_label("rdspan-status", gtk::Align::Center);
                    st.set_label("Initiating remote connection...");
                    st.set_visible(true);
                    ov.add_overlay(&st);
                    w.set_child(Some(&ov));
                    let s = sl.scale.max(1);
                    w.set_default_size(
                        (sl.view.w as i32 / s).max(1),
                        (sl.view.h as i32 / s).max(1),
                    );
                    w.connect_fullscreened_notify(|w| w.set_decorated(!w.is_fullscreen()));
                    Secondary {
                        pos,
                        slot: sl.clone(),
                        window: w,
                        canvas: c,
                        status: st,
                    }
                })
                .collect();
            Some(Multi {
                plan: o.plan.clone(),
                primary_slot,
                others,
                active: Cell::new(true),
                fullscreen: o.fullscreen,
            })
        }
        _ => None,
    };

    if multi.is_some() {
        // Monitor hot-plug while a multi monitor session runs: the layout is not changed
        // (the server layout is fixed), only reported.
        WidgetExt::display(&window)
            .monitors()
            .connect_items_changed(|_, _, removed, added| {
                tracing::warn!(
                    removed,
                    added,
                    "monitors changed during a multi monitor session; the layout is not updated"
                );
            });
    }

    let inner = Rc::new(Inner {
        window: window.clone(),
        canvas: canvas.clone(),
        multi,
        need_refresh: Cell::new(false),
        layout_sent: Cell::new(false),
        commands: commands.clone(),
        initial_credentials: Credentials {
            username: settings.username.clone(),
            domain: settings.domain.clone(),
            ..Default::default()
        },
        settings: settings.clone(),
        dynamic,
        physical_mm: None,
        state: Cell::new(CloseState::Open),
        on_close,
        reconnect: RefCell::new(None),
        pending_trust: RefCell::default(),
        pending_creds: RefCell::default(),
        trust_windows: RefCell::default(),
        status,
        banner,
        banner_gen: Cell::new(0),
        bar,
        header,
        got_frame: Cell::new(false),
        connected: Cell::new(false),
        frames_applied: Cell::new(0),
        resize_gen: Cell::new(0),
        last_resize: Cell::new(None),
        keepalive: RefCell::new(None),
        last_winpos: RefCell::new(None),
        clipboard: settings
            .redirect_clipboard
            .then(|| crate::clipboard::attach(window.upcast_ref(), commands.clone())),
    });
    *weak_slot.borrow_mut() = Some(Rc::downgrade(&inner));
    *inner.keepalive.borrow_mut() = Some(inner.clone());

    // Input.
    let toggle: Rc<dyn Fn()> = {
        let w = window.clone();
        let weak = Rc::downgrade(&inner);
        Rc::new(move || {
            if let Some(i) = weak.upgrade()
                && i.multi.is_some()
            {
                // Multi monitor: leave per monitor full screen for one windowed desktop
                // view with scrollbars, and back (mstsc).
                i.toggle_multi();
            } else if w.is_fullscreen() {
                w.unfullscreen();
            } else {
                w.fullscreen();
            }
        })
    };
    let screenshot: Rc<dyn Fn(screenshot::Kind)> = {
        let weak = Rc::downgrade(&inner);
        Rc::new(move |kind| {
            if let Some(i) = weak.upgrade() {
                i.take_screenshot(kind);
            }
        })
    };
    let input = input::Input::new(
        commands,
        input::InputConfig {
            keyboard_hook: settings.keyboard_hook,
            toggle_fullscreen: toggle,
            screenshot,
        },
    );
    input.install_window(&window, &canvas);
    if let Some(m) = &inner.multi {
        for o in &m.others {
            input.install_window(&o.window, &o.canvas);
        }
    }

    // Full screen handling.
    {
        let weak = Rc::downgrade(&inner);
        window.connect_fullscreened_notify(move |w| {
            if let Some(i) = weak.upgrade() {
                let fs = w.is_fullscreen();
                i.header.set_visible(!fs);
                // No client side frame in full screen: its 5 px border would shrink the
                // client area below the screen size (dynamic resolution asks for exact size).
                w.set_decorated(!fs);
                i.bar.set_fullscreen(fs);
            }
        });
    }
    if let Some(m) = &inner.multi {
        if m.fullscreen {
            fullscreen_on(&window, &m.primary_slot);
            for o in &m.others {
                fullscreen_on(&o.window, &o.slot);
            }
        }
    } else if let Some(slot) = &single_slot {
        fullscreen_on(&window, slot);
    } else if settings.screen_mode == ScreenMode::FullScreen {
        if settings.span_monitors || settings.use_multimon {
            tracing::warn!("no monitors found: using full screen on the current monitor");
        }
        window.fullscreen();
    }

    // Dynamic resolution.
    if dynamic {
        let weak = Rc::downgrade(&inner);
        canvas.connect_viewport_changed(move || {
            if let Some(i) = weak.upgrade() {
                i.schedule_resize();
            }
        });
    }

    // Close handling (every window of the session closes the whole session).
    let all_windows = std::iter::once(window.clone()).chain(
        inner
            .multi
            .iter()
            .flat_map(|m| m.others.iter().map(|o| o.window.clone())),
    );
    for w in all_windows {
        let inner2 = inner.clone();
        w.connect_close_request(move |_| {
            if matches!(
                inner2.state.get(),
                CloseState::Disconnected | CloseState::Closed
            ) {
                inner2.finish_close();
                return glib::Propagation::Proceed;
            }
            inner2.begin_close();
            glib::Propagation::Stop
        });
        // Safety net: a destroy that bypasses close-request still disconnects and calls on_close.
        let weak = Rc::downgrade(&inner);
        w.connect_destroy(move |_| {
            if let Some(i) = weak.upgrade() {
                i.finish_close();
            }
        });
    }

    // Event pump.
    {
        let weak = Rc::downgrade(&inner);
        glib::MainContext::default().spawn_local(async move {
            while let Some(ev) = events.recv().await {
                let Some(inner) = weak.upgrade() else { return };
                inner.handle_event(ev);
            }
            if let Some(inner) = weak.upgrade()
                && inner.state.get() != CloseState::Closed
            {
                inner.handle_disconnected(DisconnectReason::Error(
                    "the engine stopped unexpectedly".into(),
                ));
            }
        });
    }

    SessionWindow { inner }
}

impl SessionWindow {
    /// Show the window and focus the canvas.
    pub fn present(&self) {
        if let Some(m) = &self.inner.multi {
            for o in &m.others {
                o.window.unminimize();
                o.window.present();
            }
        }
        self.inner.window.unminimize();
        self.inner.window.present();
        self.inner.canvas.area().grab_focus();
    }

    /// The `winposstr` for the window as it was when the session closed, if it was a
    /// windowed single window session.
    pub fn winposstr(&self) -> Option<String> {
        self.inner.last_winpos.borrow().clone()
    }

    /// Install the handler run when the user picks Reconnect in the disconnect dialog.
    pub fn set_reconnect_handler(&self, handler: Box<dyn Fn()>) {
        *self.inner.reconnect.borrow_mut() = Some(Rc::from(handler));
    }

    /// Whether the connection bar is pinned right now.
    pub fn bar_pinned(&self) -> bool {
        self.inner.bar.is_pinned()
    }

    // Used by rdspan-session-demo.
    #[allow(dead_code)]
    /// Number of frame updates applied to the framebuffer so far.
    pub fn frames_applied(&self) -> u64 {
        self.inner.frames_applied.get()
    }

    // Used by rdspan-session-demo.
    #[allow(dead_code)]
    /// Number of canvas draw callbacks so far.
    pub fn frames_drawn(&self) -> u64 {
        self.inner.canvas.frames_drawn()
    }
}

impl Inner {
    fn send(&self, cmd: EngineCommand) {
        if self.commands.send(cmd).is_err() {
            tracing::debug!("engine command channel closed");
        }
    }

    fn show_status(&self, text: &str) {
        self.status.set_label(text);
        self.status.set_visible(true);
        if let Some(m) = &self.multi {
            for o in &m.others {
                o.status.set_label(text);
                o.status.set_visible(true);
            }
        }
    }

    fn show_banner(self: &Rc<Self>, text: &str) {
        self.show_banner_for(text, BANNER_TIME);
    }

    fn show_banner_for(self: &Rc<Self>, text: &str, time: Duration) {
        self.banner.set_label(text);
        self.banner.set_visible(true);
        let token = self.banner_gen.get().wrapping_add(1);
        self.banner_gen.set(token);
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(time, move || {
            if let Some(i) = weak.upgrade()
                && i.banner_gen.get() == token
            {
                i.banner.set_visible(false);
            }
        });
    }

    /// Ctrl+Alt+Plus / Minus: copy the remote picture to the clipboard and save a copy.
    fn take_screenshot(self: &Rc<Self>, kind: screenshot::Kind) {
        if self.state.get() != CloseState::Open || !self.got_frame.get() {
            return;
        }
        let Some((w, h, rgba)) = self.canvas.snapshot(kind) else {
            tracing::warn!("screenshot: nothing to copy");
            return;
        };
        let display = WidgetExt::display(&self.window);
        let save = PersistencePolicy::new(self.settings.public_mode).save_screenshot_copy();
        if screenshot::copy(&display, self.settings.host(), w, h, rgba, save) {
            self.show_banner_for("Screenshot copied", SHOT_BANNER_TIME);
        }
    }

    /// Remember the window placement for `winposstr` (windowed single window sessions).
    fn capture_winpos(&self) {
        if self.multi.is_some() || self.window.is_fullscreen() {
            return;
        }
        let size = (self.window.width(), self.window.height());
        let pos = crate::rail::x11::position(self.window.upcast_ref());
        let prev = WinPos::parse(&self.settings.winposstr);
        if let Some(p) = WinPos::for_close(prev, size, pos, self.window.is_maximized()) {
            *self.last_winpos.borrow_mut() = Some(p.format());
        }
    }

    fn handle_event(self: &Rc<Self>, ev: EngineEvent) {
        match ev {
            EngineEvent::Status(s) => {
                if !self.got_frame.get() {
                    self.show_status(&s);
                }
            }
            EngineEvent::Connected {
                width,
                height,
                server_name,
                ..
            } => {
                tracing::info!(width, height, server_name, "session connected");
                self.canvas
                    .resize_desktop(u32::from(width), u32::from(height));
                self.relayout_views();
                self.connected.set(true);
                self.last_resize.set(Some((width, height)));
                if self.dynamic {
                    self.schedule_resize();
                }
                // Display Control is up soon after connecting: the engine queues the
                // layout until then.
                if let Some(m) = &self.multi
                    && !self.layout_sent.replace(true)
                {
                    self.send(EngineCommand::MonitorLayout(m.plan.specs.clone()));
                }
                // After a reconnect the canvas was cleared: ask for the whole screen.
                if self.need_refresh.replace(false) {
                    self.send(EngineCommand::RefreshScreen);
                }
            }
            EngineEvent::Frame(f) => {
                if !self.got_frame.replace(true) {
                    self.status.set_visible(false);
                    if let Some(m) = &self.multi {
                        for o in &m.others {
                            o.status.set_visible(false);
                        }
                    }
                }
                if let Some(r) = self.canvas.apply_frame(&f)
                    && let Some(m) = &self.multi
                {
                    for o in &m.others {
                        if o.canvas.shows(r) {
                            o.canvas.invalidate();
                        }
                    }
                }
                self.frames_applied.set(self.frames_applied.get() + 1);
            }
            EngineEvent::DesktopResized { width, height } => {
                self.canvas
                    .resize_desktop(u32::from(width), u32::from(height));
                self.relayout_views();
                self.last_resize.set(Some((width, height)));
            }
            EngineEvent::Pointer(p) => {
                self.canvas.set_pointer(&p);
                if let Some(m) = &self.multi {
                    for o in &m.others {
                        o.canvas.set_pointer(&p);
                    }
                }
            }
            EngineEvent::TrustRequest {
                request_id,
                host,
                der,
                fingerprint_sha256,
                reason,
            } => {
                self.pending_trust.borrow_mut().insert(request_id);
                let me = Rc::downgrade(self);
                let win = dialogs::show_trust_dialog_for(
                    self.window.upcast_ref(),
                    dialogs::TrustPrompt {
                        host,
                        der,
                        fingerprint: fingerprint_sha256,
                        reason,
                    },
                    self.settings.public_mode,
                    move |accept, remember| {
                        // The engine persists the pin when `remember` is set.
                        if let Some(i) = me.upgrade()
                            && i.pending_trust.borrow_mut().remove(&request_id)
                        {
                            i.send(EngineCommand::TrustDecision {
                                request_id,
                                accept,
                                remember,
                            });
                        }
                    },
                );
                self.trust_windows.borrow_mut().push(win.downgrade());
            }
            EngineEvent::CredentialsRequest { request_id, .. } => {
                self.pending_creds.borrow_mut().insert(request_id);
                let me = Rc::downgrade(self);
                dialogs::show_credentials_dialog(
                    self.window.upcast_ref(),
                    &self.settings,
                    None,
                    &self.initial_credentials,
                    move |credentials| {
                        if let Some(i) = me.upgrade()
                            && i.pending_creds.borrow_mut().remove(&request_id)
                        {
                            i.send(EngineCommand::CredentialsReply {
                                request_id,
                                credentials,
                            });
                        }
                    },
                );
            }
            // RD Gateway logon: same dialog as the remote logon (prefilled from the
            // initial credentials); the id lives in `pending_creds` so cancelling the
            // session answers it with `None`.
            EngineEvent::GatewayCredentialsRequest {
                request_id,
                gateway,
                ..
            } => {
                self.pending_creds.borrow_mut().insert(request_id);
                let me = Rc::downgrade(self);
                dialogs::show_credentials_dialog(
                    self.window.upcast_ref(),
                    &self.settings,
                    Some(&gateway),
                    &self.initial_credentials,
                    move |credentials| {
                        if let Some(i) = me.upgrade()
                            && i.pending_creds.borrow_mut().remove(&request_id)
                        {
                            i.send(EngineCommand::GatewayCredentialsReply {
                                request_id,
                                credentials,
                            });
                        }
                    },
                );
            }
            EngineEvent::Clipboard(ev) => {
                if let Some(c) = &self.clipboard {
                    c.handle_event(ev);
                }
            }
            // RemoteApp windows are not shown by the session window yet.
            EngineEvent::Rail(_) => {}
            EngineEvent::LogonMessage(m) => self.show_banner(&m),
            EngineEvent::Warning(m) => {
                tracing::warn!(warning = %m, "engine warning");
                self.show_banner(&m);
            }
            EngineEvent::Reconnecting { attempt, max } => {
                // Blank canvas under the status overlay; the next Connected asks for a
                // full redraw.
                self.canvas.clear();
                if let Some(m) = &self.multi {
                    for o in &m.others {
                        o.canvas.invalidate();
                    }
                }
                self.need_refresh.set(true);
                self.got_frame.set(false);
                self.show_status(&format!("Attempting to reconnect ({attempt} of {max})"));
            }
            EngineEvent::Disconnected(reason) => self.handle_disconnected(reason),
            EngineEvent::Error(e) => {
                tracing::warn!(error = %e, "engine error");
                self.show_banner(&e);
            }
        }
    }

    fn handle_disconnected(self: &Rc<Self>, reason: DisconnectReason) {
        match self.state.get() {
            CloseState::Closing => self.finish_close(),
            CloseState::Open => {
                self.state.set(CloseState::Disconnected);
                if reason == DisconnectReason::UserInitiated {
                    self.finish_close();
                    return;
                }
                let me = self.clone();
                dialogs::show_disconnected_dialog(
                    self.window.upcast_ref(),
                    &reason.to_string(),
                    move |reconnect| {
                        // Order: the window closes first (on_close runs), then the
                        // reconnect handler. The handler is cloned out of the cell so it
                        // may call `set_reconnect_handler` itself.
                        let handler = me.reconnect.borrow().clone();
                        me.finish_close();
                        if reconnect && let Some(h) = handler {
                            h();
                        }
                    },
                );
            }
            CloseState::Disconnected | CloseState::Closed => {}
        }
    }

    /// Send Disconnect and close once the engine confirms, or after two seconds.
    fn begin_close(self: &Rc<Self>) {
        if self.state.get() != CloseState::Open {
            if self.state.get() == CloseState::Disconnected {
                self.finish_close();
            }
            return;
        }
        self.state.set(CloseState::Closing);
        self.send(EngineCommand::Disconnect);
        let me = self.clone();
        glib::timeout_add_local_once(CLOSE_TIMEOUT, move || me.finish_close());
    }

    /// Answer prompts still open so the engine is never left waiting.
    fn answer_pending(&self) {
        let wins: Vec<_> = self.trust_windows.borrow_mut().drain(..).collect();
        for w in wins.iter().filter_map(|w| w.upgrade()) {
            w.close(); // close-request answers "No" through the pending set
        }
        let trust: Vec<u64> = self.pending_trust.borrow_mut().drain().collect();
        for request_id in trust {
            self.send(EngineCommand::TrustDecision {
                request_id,
                accept: false,
                remember: false,
            });
        }
        let creds: Vec<u64> = self.pending_creds.borrow_mut().drain().collect();
        for request_id in creds {
            self.send(EngineCommand::CredentialsReply {
                request_id,
                credentials: None,
            });
        }
    }

    fn finish_close(&self) {
        let previous = self.state.replace(CloseState::Closed);
        if previous == CloseState::Closed {
            return;
        }
        self.answer_pending();
        self.capture_winpos();
        if previous == CloseState::Open {
            self.send(EngineCommand::Disconnect);
        }
        if let Some(c) = &self.clipboard {
            c.detach();
        }
        if let Some(m) = &self.multi {
            for o in &m.others {
                o.window.destroy();
            }
        }
        self.window.destroy();
        (self.on_close)();
        // Break the self reference; everything is freed once GTK drops the window.
        let keep = self.keepalive.borrow_mut().take();
        drop(keep);
    }

    /// Restore button: leave full screen and size the window to the desktop plus header.
    fn restore_window(&self) {
        self.set_multi_active(false);
        self.window.unfullscreen();
        self.header.set_visible(true);
        let (_, header_h, _, _) = self.header.measure(gtk::Orientation::Vertical, -1);
        let header_h = if header_h > 0 { header_h } else { 47 };
        let sf = self.window.scale_factor().max(1);
        let (dw, dh) = self.canvas.desktop_size();
        let (mut w, mut h) = (dw as i32 / sf, dh as i32 / sf + header_h);
        if let Some((mw, mh)) = first_monitor_size(&WidgetExt::display(&self.window)) {
            w = w.min(mw - 40);
            h = h.min(mh - 100);
        }
        self.window.set_default_size(w, h);
    }

    /// Minimize every window of the session (the bar belongs to the primary one).
    fn minimize_all(&self) {
        if let Some(m) = &self.multi {
            for o in &m.others {
                o.window.minimize();
            }
        }
        self.window.minimize();
    }

    /// Re-derive the viewport of every window after the desktop size changed and
    /// redraw the sibling windows.
    fn relayout_views(&self) {
        let Some(m) = &self.multi else { return };
        if !m.active.get() {
            return;
        }
        let views = m.plan.views_for(self.canvas.desktop_size());
        self.canvas.set_view(Some(views[m.plan.primary_pos()]));
        for o in &m.others {
            o.canvas.set_view(Some(views[o.pos]));
        }
    }

    /// Show or hide the per monitor windows. Off: one windowed desktop view (the caller
    /// resizes the primary window).
    fn set_multi_active(&self, on: bool) {
        let Some(m) = &self.multi else { return };
        if m.active.replace(on) == on {
            return;
        }
        if on {
            self.canvas.set_view(Some(m.primary_slot.view));
            for o in &m.others {
                o.canvas.set_view(Some(o.slot.view));
                o.window.set_visible(true);
                if m.fullscreen {
                    fullscreen_on(&o.window, &o.slot);
                }
                o.window.present();
            }
            if m.fullscreen {
                fullscreen_on(&self.window, &m.primary_slot);
            }
            self.relayout_views();
        } else {
            for o in &m.others {
                o.window.unfullscreen();
                o.window.set_visible(false);
            }
            self.canvas.set_view(None);
        }
    }

    fn toggle_multi(&self) {
        let Some(m) = &self.multi else { return };
        if m.active.get() {
            self.restore_window();
        } else {
            self.set_multi_active(true);
        }
    }

    fn schedule_resize(self: &Rc<Self>) {
        if !self.dynamic || !self.connected.get() || self.state.get() != CloseState::Open {
            return;
        }
        let token = self.resize_gen.get().wrapping_add(1);
        self.resize_gen.set(token);
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(RESIZE_DEBOUNCE, move || {
            if let Some(i) = weak.upgrade()
                && i.resize_gen.get() == token
            {
                i.send_resize();
            }
        });
    }

    fn send_resize(&self) {
        if self.canvas.mode() != ViewMode::Native {
            return;
        }
        let (vw, vh) = self.canvas.viewport_size();
        if vw < 1.0 || vh < 1.0 {
            return;
        }
        let sf = self.window.scale_factor().max(1);
        let (w, h) = canvas::dynamic_resize_request(vw, vh, self.canvas.zoom(), sf);
        if self.last_resize.get() == Some((w, h)) {
            return;
        }
        self.last_resize.set(Some((w, h)));
        let mm = self.physical_mm.or_else(|| monitor_mm(&self.window));
        self.send(EngineCommand::Resize {
            width: w,
            height: h,
            scale_percent: sf as u32 * 100,
            physical_mm: mm,
        });
    }
}
