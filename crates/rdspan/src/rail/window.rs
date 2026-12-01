//! One local GTK window showing one remote RemoteApp window.
//!
//! The window paints its rectangle of the shared desktop [`Framebuffer`] (or, when the
//! server sends window surfaces, its own pixels), clipped to the server's visible region.
//! Pointer and keyboard events are translated to desktop coordinates and sent through the
//! normal [`EngineCommand`] path; window management (activate, minimize, maximize, close,
//! move, resize) goes out as [`RailCommand`]s.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk4 as gtk;
use gtk4::cairo;
use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use rdspan_core::engine::rail::{
    RailCommand, RailIcon, RailMoveType, RailRect, RailShowState, RailSurfaceUpdate,
    RailSysCommand, RailWindow,
};
use rdspan_core::engine::{EngineCommand, MouseButton};
use tokio::sync::mpsc::UnboundedSender;

use super::fb::Framebuffer;
use super::geom::{self, Decorations};
use super::x11;

/// Quiet period before a local resize is reported to the server.
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(200);
/// Poll interval while a local move is in progress.
const MOVE_POLL: Duration = Duration::from_millis(60);
/// Resizes this soon after creation are the initial layout, not user actions.
const SETTLE_TIME: Duration = Duration::from_millis(800);

fn send(tx: &UnboundedSender<EngineCommand>, cmd: EngineCommand) {
    if tx.send(cmd).is_err() {
        tracing::debug!("engine command channel closed");
    }
}

fn rail(tx: &UnboundedSender<EngineCommand>, cmd: RailCommand) {
    send(tx, EngineCommand::Rail(cmd));
}

/// Last button press on a window, needed to start a compositor-driven move or resize.
#[derive(Clone)]
struct Press {
    device: gdk::Device,
    button: u32,
    time: u32,
    x: f64,
    y: f64,
}

fn map_button(button: u32) -> Option<MouseButton> {
    match button {
        1 => Some(MouseButton::Left),
        2 => Some(MouseButton::Middle),
        3 => Some(MouseButton::Right),
        8 => Some(MouseButton::X1),
        9 => Some(MouseButton::X2),
        _ => None,
    }
}

fn key_command(keyval: gdk::Key, keycode: u32, pressed: bool) -> Option<EngineCommand> {
    if let Some(k) = rdspan_core::keymap::gdk_keycode_to_rdp(keycode) {
        return Some(EngineCommand::Key {
            scancode: k.scancode,
            extended: k.extended,
            pressed,
        });
    }
    keyval
        .to_unicode()
        .map(|ch| EngineCommand::Unicode { ch, pressed })
}

struct Shared {
    id: u32,
    fb: Framebuffer,
    commands: UnboundedSender<EngineCommand>,
    info: RefCell<RailWindow>,
    local_frame: bool,
    /// Height of the local title bar, added to the content height for the window size.
    chrome_h: i32,
    /// Window pixels delivered by the graphics pipeline (preferred over the desktop).
    surface: RefCell<Option<cairo::ImageSurface>>,
    press: RefCell<Option<Press>>,
    pointer: Cell<(f64, f64)>,
    /// Content geometry last requested from the toolkit: x, y, width, height.
    applied: Cell<(i32, i32, i32, i32)>,
    /// Show state the local window is known to be in (server driven or reported).
    local_state: Cell<RailShowState>,
    created: Instant,
    resize_gen: Cell<u32>,
    moving: Cell<bool>,
    keys: RefCell<HashMap<u32, EngineCommand>>,
    buttons: RefCell<HashSet<u32>>,
    wheel: Cell<(f64, f64)>,
}

/// A local window for one remote window.
pub struct RailWin {
    window: gtk::Window,
    area: gtk::DrawingArea,
    header_icon: RefCell<Option<gtk::Image>>,
    shared: Rc<Shared>,
}

impl RailWin {
    /// Create (and show, unless hidden) the local window for `info`.
    pub fn new(
        app: &gtk::Application,
        info: &RailWindow,
        fb: &Framebuffer,
        commands: &UnboundedSender<EngineCommand>,
        mode: Decorations,
        owner: Option<&gtk::Window>,
    ) -> Rc<Self> {
        let local_frame = geom::local_decorations(info, mode);
        let content = geom::content_rect(info, local_frame);
        let window = gtk::Window::builder()
            .application(app)
            .decorated(local_frame)
            .resizable(info.is_resizable() || local_frame)
            .title(&info.title)
            .default_width(content.width().max(1))
            .default_height(content.height().max(1))
            .build();
        // Square, shadowless client-side decorations: the X window then coincides with the
        // content, so placement by coordinates is exact.
        window.add_css_class(if local_frame {
            "solid-csd"
        } else {
            "rail-bare"
        });
        let area = gtk::DrawingArea::new();
        area.set_hexpand(true);
        area.set_vexpand(true);
        area.set_focusable(true);
        window.set_child(Some(&area));
        let mut header_icon = None;
        let mut chrome_h = 0;
        if local_frame {
            let hb = gtk::HeaderBar::new();
            let img = gtk::Image::new();
            img.set_pixel_size(16);
            img.set_visible(false);
            hb.pack_start(&img);
            chrome_h = hb.measure(gtk::Orientation::Vertical, -1).1;
            window.set_titlebar(Some(&hb));
            window.set_default_size(content.width().max(1), content.height().max(1) + chrome_h);
            header_icon = Some(img);
        }
        if let Some(o) = owner {
            window.set_transient_for(Some(o));
        }

        let shared = Rc::new(Shared {
            id: info.id,
            fb: fb.clone(),
            commands: commands.clone(),
            info: RefCell::new(info.clone()),
            local_frame,
            chrome_h,
            surface: RefCell::new(None),
            press: RefCell::new(None),
            pointer: Cell::new((0.0, 0.0)),
            applied: Cell::new((content.left, content.top, content.width(), content.height())),
            local_state: Cell::new(RailShowState::Normal),
            created: Instant::now(),
            resize_gen: Cell::new(0),
            moving: Cell::new(false),
            keys: RefCell::default(),
            buttons: RefCell::default(),
            wheel: Cell::new((0.0, 0.0)),
        });
        let me = Rc::new(Self {
            window,
            area,
            header_icon: RefCell::new(header_icon),
            shared,
        });
        me.install_draw();
        me.install_input();
        me.install_window_signals();
        me.apply_show_state(RailShowState::Hidden, info.show_state, info.cloaked);
        tracing::debug!(win = %geom::describe(info), local_frame, "RemoteApp window created");
        me
    }

    /// The GTK window.
    pub fn gtk(&self) -> &gtk::Window {
        &self.window
    }

    /// Last snapshot from the server.
    pub fn info(&self) -> RailWindow {
        self.shared.info.borrow().clone()
    }

    /// Whether the local window has a local frame.
    pub fn has_local_frame(&self) -> bool {
        self.shared.local_frame
    }

    fn install_draw(&self) {
        let sh = self.shared.clone();
        self.area.set_draw_func(move |_, cr, w, h| {
            let info = sh.info.borrow();
            let content = geom::content_rect(&info, sh.local_frame);
            cr.set_source_rgb(0.0, 0.0, 0.0);
            cr.rectangle(0.0, 0.0, f64::from(w), f64::from(h));
            let _ = cr.fill();
            if let Some(clip) = geom::clip_rects(&info, content) {
                for r in &clip {
                    cr.rectangle(
                        f64::from(r.left),
                        f64::from(r.top),
                        f64::from(r.width()),
                        f64::from(r.height()),
                    );
                }
                cr.clip();
            }
            if let Some(s) = sh.surface.borrow().as_ref() {
                if cr.set_source_surface(s, 0.0, 0.0).is_ok() {
                    let _ = cr.paint();
                }
                return;
            }
            sh.fb.with_surface(|s| {
                if cr
                    .set_source_surface(s, -f64::from(content.left), -f64::from(content.top))
                    .is_ok()
                {
                    cr.source().set_filter(cairo::Filter::Nearest);
                    let _ = cr.paint();
                }
            });
        });
    }

    fn install_input(&self) {
        let sh = &self.shared;
        // Pointer motion.
        let motion = gtk::EventControllerMotion::new();
        {
            let sh = sh.clone();
            motion.connect_motion(move |_, x, y| {
                sh.pointer.set((x, y));
                let (dx, dy) =
                    geom::to_desktop(geom::content_rect(&sh.info.borrow(), sh.local_frame), x, y);
                send(&sh.commands, EngineCommand::MouseMove { x: dx, y: dy });
            });
        }
        {
            let sh = sh.clone();
            motion.connect_enter(move |_, x, y| sh.pointer.set((x, y)));
        }
        self.area.add_controller(motion);

        // Buttons: raw events so every button keeps its own press/release.
        let legacy = gtk::EventControllerLegacy::new();
        {
            let sh = sh.clone();
            let area = self.area.clone();
            legacy.connect_event(move |_, event| {
                let t = event.event_type();
                if t != gdk::EventType::ButtonPress && t != gdk::EventType::ButtonRelease {
                    return glib::Propagation::Proceed;
                }
                let pressed = t == gdk::EventType::ButtonPress;
                let Some(be) = event.downcast_ref::<gdk::ButtonEvent>() else {
                    return glib::Propagation::Proceed;
                };
                let button = be.button();
                let Some(mb) = map_button(button) else {
                    return glib::Propagation::Proceed;
                };
                if !pressed && !sh.buttons.borrow_mut().remove(&button) {
                    return glib::Propagation::Stop;
                }
                if pressed {
                    area.grab_focus();
                    sh.buttons.borrow_mut().insert(button);
                    if let (Some(device), Some((x, y))) = (event.device(), event.position()) {
                        *sh.press.borrow_mut() = Some(Press {
                            device,
                            button,
                            time: event.time(),
                            x,
                            y,
                        });
                    }
                }
                let (px, py) = sh.pointer.get();
                let (dx, dy) = geom::to_desktop(
                    geom::content_rect(&sh.info.borrow(), sh.local_frame),
                    px,
                    py,
                );
                send(&sh.commands, EngineCommand::MouseMove { x: dx, y: dy });
                send(
                    &sh.commands,
                    EngineCommand::MouseButton {
                        button: mb,
                        pressed,
                    },
                );
                glib::Propagation::Stop
            });
        }
        self.area.add_controller(legacy);

        // Wheel.
        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
        {
            let sh = sh.clone();
            scroll.connect_scroll(move |_, dx, dy| {
                let (mut h, mut v) = sh.wheel.get();
                v -= dy * 120.0;
                h += dx * 120.0;
                for (vertical, acc) in [(true, &mut v), (false, &mut h)] {
                    let whole = (*acc / 120.0).trunc();
                    if whole != 0.0 {
                        let units = (whole * 120.0).clamp(-32760.0, 32760.0) as i16;
                        *acc -= whole * 120.0;
                        send(&sh.commands, EngineCommand::Wheel { vertical, units });
                    }
                }
                sh.wheel.set((h, v));
                glib::Propagation::Stop
            });
        }
        self.area.add_controller(scroll);

        // Keyboard, on the window so it works wherever the focus is inside it.
        let key = gtk::EventControllerKey::new();
        key.set_propagation_phase(gtk::PropagationPhase::Capture);
        {
            let sh = sh.clone();
            key.connect_key_pressed(move |_, keyval, keycode, _| {
                if let Some(c) = key_command(keyval, keycode, true) {
                    sh.keys.borrow_mut().insert(keycode, c.clone());
                    send(&sh.commands, c);
                }
                glib::Propagation::Stop
            });
        }
        {
            let sh = sh.clone();
            key.connect_key_released(move |_, _, keycode, _| {
                let pressed = sh.keys.borrow_mut().remove(&keycode);
                match pressed {
                    Some(EngineCommand::Key {
                        scancode, extended, ..
                    }) => send(
                        &sh.commands,
                        EngineCommand::Key {
                            scancode,
                            extended,
                            pressed: false,
                        },
                    ),
                    Some(EngineCommand::Unicode { ch, .. }) => {
                        send(&sh.commands, EngineCommand::Unicode { ch, pressed: false })
                    }
                    _ => {}
                }
            });
        }
        self.window.add_controller(key);
    }

    fn install_window_signals(&self) {
        let sh = &self.shared;
        // Close: ask the server to close its window; ours goes when the server deletes it.
        {
            let sh = sh.clone();
            self.window.connect_close_request(move |_| {
                rail(
                    &sh.commands,
                    RailCommand::SysCommand {
                        window_id: sh.id,
                        command: RailSysCommand::Close,
                    },
                );
                glib::Propagation::Stop
            });
        }
        // Focus.
        {
            let sh = sh.clone();
            self.window.connect_is_active_notify(move |w| {
                let enabled = w.is_active();
                rail(
                    &sh.commands,
                    RailCommand::Activate {
                        window_id: sh.id,
                        enabled,
                    },
                );
                if enabled {
                    let (scroll, num, caps) = lock_state(&WidgetExt::display(w));
                    send(
                        &sh.commands,
                        EngineCommand::SyncLocks {
                            scroll,
                            num,
                            caps,
                            kana: false,
                        },
                    );
                } else {
                    sh.keys.borrow_mut().clear();
                    sh.buttons.borrow_mut().clear();
                    send(&sh.commands, EngineCommand::ReleaseAllKeys);
                }
            });
        }
        // Minimize / maximize / restore by the user (window manager or CSD buttons).
        {
            let sh = sh.clone();
            self.window.connect_realize(move |w| {
                let Some(surface) = w.surface() else { return };
                let sh = sh.clone();
                surface.connect_notify_local(Some("state"), move |s, _| {
                    let Some(top) = s.downcast_ref::<gdk::Toplevel>() else {
                        return;
                    };
                    let st = top.state();
                    let new = if st.contains(gdk::ToplevelState::MINIMIZED) {
                        RailShowState::Minimized
                    } else if st.contains(gdk::ToplevelState::MAXIMIZED) {
                        RailShowState::Maximized
                    } else {
                        RailShowState::Normal
                    };
                    if new == sh.local_state.replace(new) {
                        return;
                    }
                    let command = match new {
                        RailShowState::Minimized => RailSysCommand::Minimize,
                        RailShowState::Maximized => RailSysCommand::Maximize,
                        _ => RailSysCommand::Restore,
                    };
                    rail(
                        &sh.commands,
                        RailCommand::SysCommand {
                            window_id: sh.id,
                            command,
                        },
                    );
                });
            });
        }
        // Place on first map (the X window exists only now).
        {
            let sh = sh.clone();
            self.window.connect_map(move |w| {
                let (x, y, cw, ch) = sh.applied.get();
                place(w, sh.local_frame, sh.chrome_h, x, y, cw, ch);
                // Window managers may place the window after mapping; assert once more.
                let w = w.clone();
                let sh = sh.clone();
                glib::timeout_add_local_once(Duration::from_millis(120), move || {
                    let (x, y, cw, ch) = sh.applied.get();
                    place(&w, sh.local_frame, sh.chrome_h, x, y, cw, ch);
                });
            });
        }
        // Local resize by the user: report to the server (debounced).
        {
            let sh = sh.clone();
            let window = self.window.clone();
            self.area.connect_resize(move |_, w, h| {
                if sh.created.elapsed() < SETTLE_TIME || sh.moving.get() {
                    return;
                }
                let (ax, ay, aw, ah) = sh.applied.get();
                if (aw, ah) == (w, h) {
                    return;
                }
                let token = sh.resize_gen.get().wrapping_add(1);
                sh.resize_gen.set(token);
                let sh = sh.clone();
                let window = window.clone();
                glib::timeout_add_local_once(RESIZE_DEBOUNCE, move || {
                    if sh.resize_gen.get() != token {
                        return;
                    }
                    let (x, y) = x11::position(&window).unwrap_or((ax, ay));
                    sh.applied.set((x, y, w, h));
                    let rect = geom::server_rect_for(&sh.info.borrow(), sh.local_frame, x, y, w, h);
                    rail(
                        &sh.commands,
                        RailCommand::WindowMove {
                            window_id: sh.id,
                            rect,
                        },
                    );
                });
            });
        }
    }

    /// Apply a new server snapshot.
    pub fn update(&self, new: &RailWindow, owner: Option<&gtk::Window>) {
        let old = self.shared.info.replace(new.clone());
        let content = geom::content_rect(new, self.shared.local_frame);
        if old.title != new.title {
            self.window.set_title(Some(&new.title));
        }
        if old.owner != new.owner {
            self.window.set_transient_for(owner);
        }
        let want = (content.left, content.top, content.width(), content.height());
        if want != self.shared.applied.get() {
            self.shared.applied.set(want);
            if want.2 > 0 && want.3 > 0 {
                place(
                    &self.window,
                    self.shared.local_frame,
                    self.shared.chrome_h,
                    want.0,
                    want.1,
                    want.2,
                    want.3,
                );
            }
        }
        if old.show_state != new.show_state || old.cloaked != new.cloaked {
            self.apply_show_state(old.show_state, new.show_state, new.cloaked);
        }
        self.area.queue_draw();
    }

    fn apply_show_state(&self, old: RailShowState, new: RailShowState, cloaked: bool) {
        let w = &self.window;
        self.shared.local_state.set(new);
        if cloaked || new == RailShowState::Hidden {
            w.set_visible(false);
            return;
        }
        match new {
            RailShowState::Minimized => {
                w.set_visible(true);
                w.minimize();
            }
            RailShowState::Maximized => {
                w.set_visible(true);
                w.maximize();
            }
            _ => {
                if old == RailShowState::Maximized {
                    w.unmaximize();
                }
                if old == RailShowState::Minimized {
                    w.unminimize();
                }
                w.set_visible(true);
            }
        }
    }

    /// Show a cloaked or un-cloaked window.
    pub fn set_cloaked(&self, cloaked: bool) {
        let mut info = self.shared.info.borrow_mut();
        info.cloaked = cloaked;
        let state = info.show_state;
        drop(info);
        self.apply_show_state(RailShowState::Hidden, state, cloaked);
    }

    /// Bring to the front and give focus.
    pub fn present(&self) {
        if self.window.is_visible() && !self.window.is_active() {
            self.window.present();
        }
    }

    /// Raise without taking focus (z-order sync); no-op without X11.
    pub fn raise(&self) {
        if self.window.is_visible() {
            x11::raise(&self.window);
        }
    }

    /// Redraw the whole window.
    pub fn queue_draw(&self) {
        self.area.queue_draw();
    }

    /// Redraw if a desktop rectangle overlaps this window's content.
    pub fn damage(&self, x: i32, y: i32, w: i32, h: i32) {
        if self.shared.surface.borrow().is_some() {
            return;
        }
        let c = geom::content_rect(&self.shared.info.borrow(), self.shared.local_frame);
        if x < c.right && x + w > c.left && y < c.bottom && y + h > c.top {
            self.area.queue_draw();
        }
    }

    /// Set the icon (shown in the local title bar when there is one).
    pub fn set_icon(&self, icon: &RailIcon) {
        if icon.overlay {
            return;
        }
        let (w, h) = (usize::from(icon.width), usize::from(icon.height));
        if w == 0 || h == 0 || icon.rgba.len() < w * h * 4 {
            return;
        }
        let bytes = glib::Bytes::from(&icon.rgba[..w * h * 4]);
        let tex = gdk::MemoryTexture::new(
            i32::from(icon.width),
            i32::from(icon.height),
            gdk::MemoryFormat::R8g8b8a8,
            &bytes,
            w * 4,
        );
        if let Some(img) = self.header_icon.borrow().as_ref() {
            img.set_paintable(Some(&tex));
            img.set_visible(true);
        }
    }

    /// Paint pixels from a mapped graphics surface into the window's own bitmap.
    pub fn set_window_pixels(&self, u: &RailSurfaceUpdate) {
        let (w, h) = (i32::from(u.width), i32::from(u.height));
        if w <= 0 || h <= 0 {
            return;
        }
        let mut slot = self.shared.surface.borrow_mut();
        let need_new = slot
            .as_ref()
            .is_none_or(|s| s.width() != w || s.height() != h);
        if need_new {
            match cairo::ImageSurface::create(cairo::Format::ARgb32, w, h) {
                Ok(s) => *slot = Some(s),
                Err(e) => {
                    tracing::warn!(?e, w, h, "cannot allocate window surface");
                    return;
                }
            }
        }
        let Some(s) = slot.as_mut() else { return };
        let stride = s.stride() as usize;
        let r = u.region;
        let (rw, rh) = (r.width().max(0) as usize, r.height().max(0) as usize);
        if r.left < 0 || r.top < 0 || r.right > w || r.bottom > h || u.rgba.len() < rw * rh * 4 {
            tracing::warn!(?r, "window surface update out of bounds");
            return;
        }
        if let Ok(mut data) = s.data() {
            for row in 0..rh {
                for col in 0..rw {
                    let src = (row * rw + col) * 4;
                    let (rr, gg, bb, aa) = (
                        u32::from(u.rgba[src]),
                        u32::from(u.rgba[src + 1]),
                        u32::from(u.rgba[src + 2]),
                        u32::from(u.rgba[src + 3]),
                    );
                    // cairo ARGB32 is premultiplied, native-endian (BGRA bytes on LE).
                    let pm = |c: u32| ((c * aa + 127) / 255) as u8;
                    let dst = (r.top as usize + row) * stride + (r.left as usize + col) * 4;
                    data[dst] = pm(bb);
                    data[dst + 1] = pm(gg);
                    data[dst + 2] = pm(rr);
                    data[dst + 3] = aa as u8;
                }
            }
        }
        drop(slot);
        self.area.queue_draw();
    }

    /// Set the cursor shown over this window.
    pub fn set_cursor(&self, cursor: Option<&gdk::Cursor>) {
        self.area.set_cursor(cursor);
    }

    /// Start a compositor-driven move or resize requested by the server
    /// ([`RailMoveType`]); the final rectangle is reported with a Window Move.
    pub fn begin_local_move(self: &Rc<Self>, kind: RailMoveType) {
        let Some(top) = self
            .window
            .surface()
            .and_then(|s| s.downcast::<gdk::Toplevel>().ok())
        else {
            return;
        };
        let press = self.shared.press.borrow().clone();
        let (device, button, time, x, y) = match press {
            Some(p) => (p.device, p.button, p.time, p.x, p.y),
            None => {
                let Some(dev) = WidgetExt::display(&self.window)
                    .default_seat()
                    .and_then(|s| s.pointer())
                else {
                    return;
                };
                let (px, py) = self.shared.pointer.get();
                (dev, 1, gdk::CURRENT_TIME, px, py)
            }
        };
        self.shared.moving.set(true);
        match geom::surface_edge(kind) {
            None => top.begin_move(&device, button as i32, x, y, time),
            Some(edge) => top.begin_resize(edge, Some(&device), button as i32, x, y, time),
        }
        self.watch_move_end(device);
    }

    /// Poll until the pointer button is up and the window rests, then send Window Move.
    fn watch_move_end(self: &Rc<Self>, device: gdk::Device) {
        let me = Rc::downgrade(self);
        let still = Cell::new(0u32);
        let last = Cell::new(None::<(i32, i32, i32, i32)>);
        glib::timeout_add_local(MOVE_POLL, move || {
            let Some(me) = me.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let sh = &me.shared;
            let buttons_up = !device.modifier_state().intersects(
                gdk::ModifierType::BUTTON1_MASK
                    | gdk::ModifierType::BUTTON2_MASK
                    | gdk::ModifierType::BUTTON3_MASK,
            );
            let geo =
                x11::position(&me.window).map(|(x, y)| (x, y, me.area.width(), me.area.height()));
            if geo == last.get() {
                still.set(still.get() + 1);
            } else {
                still.set(0);
                last.set(geo);
            }
            if !(buttons_up && still.get() >= 3) {
                return glib::ControlFlow::Continue;
            }
            sh.moving.set(false);
            if let Some((x, y, w, h)) = geo {
                sh.applied.set((x, y, w, h));
                let rect = geom::server_rect_for(&sh.info.borrow(), sh.local_frame, x, y, w, h);
                rail(
                    &sh.commands,
                    RailCommand::WindowMove {
                        window_id: sh.id,
                        rect,
                    },
                );
            } else {
                tracing::debug!("window position unknown (not X11); move not reported");
            }
            glib::ControlFlow::Break
        });
    }

    /// Destroy the local window.
    pub fn destroy(&self) {
        self.window.destroy();
    }
}

/// Apply content geometry: exact on X11, size only elsewhere.
fn place(w: &gtk::Window, local_frame: bool, chrome_h: i32, x: i32, y: i32, cw: i32, ch: i32) {
    if cw > 0 && ch > 0 {
        w.set_default_size(cw, ch + chrome_h);
    }
    if x11::available(w) {
        // Undecorated: the X window is the content, set both. Framed: size comes from the
        // toolkit (the title bar adds to it), only the position is forced.
        let size = (!local_frame && cw > 0 && ch > 0).then_some((cw as u32, ch as u32));
        x11::move_resize(w, x, y, size);
    } else {
        tracing::trace!("window placement unavailable (not X11)");
    }
}

fn lock_state(display: &gdk::Display) -> (bool, bool, bool) {
    match display.default_seat().and_then(|s| s.keyboard()) {
        Some(kb) => (
            kb.is_scroll_locked(),
            kb.is_num_locked(),
            kb.is_caps_locked(),
        ),
        None => (false, false, false),
    }
}

/// Rectangle helper for callers.
pub fn rect_of(r: &RailRect) -> (i32, i32, i32, i32) {
    (r.left, r.top, r.width(), r.height())
}
