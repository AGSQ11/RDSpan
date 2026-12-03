//! One local GTK window showing one remote RemoteApp window.
//!
//! The window paints its rectangle of the shared desktop [`Framebuffer`] (or, when the
//! server sends window surfaces, its own pixels), clipped to the server's visible region.
//! Pointer and keyboard events are translated to desktop coordinates and sent through the
//! normal [`EngineCommand`] path; window management (activate, minimize, maximize, close,
//! move, resize) goes out as [`RailCommand`]s.
//!
//! Passive windows (menus, tooltips, `WS_EX_NOACTIVATE`; see [`geom::is_passive`]) never
//! take keyboard focus and never report activation, so opening a menu does not make the
//! server believe the application lost focus.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk4 as gtk;
use gtk4::cairo;
use gtk4::gdk;
use gtk4::glib;
use gtk4::graphene;
use gtk4::prelude::*;
use rdspan_core::engine::rail::{
    RailCommand, RailIcon, RailMoveType, RailShowState, RailSurfaceUpdate, RailSysCommand,
    RailWindow,
};
use rdspan_core::engine::{EngineCommand, MouseButton};
use tokio::sync::mpsc::UnboundedSender;

use super::fb::Framebuffer;
use super::geom::{self, Decorations};
use super::x11::{self, WindowKind};

/// Poll interval while a local move is in progress.
const MOVE_POLL: Duration = Duration::from_millis(60);
/// Interval of the geometry watcher (window manager moves, user resizes).
const GEOMETRY_POLL: Duration = Duration::from_millis(300);
/// Geometry changes this soon after creation are the initial layout, not user actions.
const SETTLE_TIME: Duration = Duration::from_millis(800);
/// Window managers park minimized windows at huge negative coordinates.
const PARKED: i32 = -30000;

/// Pixels of one remote window delivered by the graphics pipeline. Owned by the manager so
/// updates arriving before the local window exists are kept.
pub type Pixels = Rc<RefCell<Option<cairo::ImageSurface>>>;

/// Paint a window-surface update into `pixels`. Returns `false` when it was rejected.
/// The bitmap is only reallocated when the window size changes.
pub fn update_pixels(pixels: &Pixels, u: &RailSurfaceUpdate) -> bool {
    let (w, h) = (i32::from(u.width), i32::from(u.height));
    if w <= 0 || h <= 0 {
        return false;
    }
    let mut slot = pixels.borrow_mut();
    if slot
        .as_ref()
        .is_none_or(|s| s.width() != w || s.height() != h)
    {
        match cairo::ImageSurface::create(cairo::Format::ARgb32, w, h) {
            Ok(s) => *slot = Some(s),
            Err(e) => {
                tracing::warn!(?e, w, h, "cannot allocate window surface");
                return false;
            }
        }
    }
    let Some(s) = slot.as_mut() else {
        return false;
    };
    let stride = s.stride() as usize;
    let r = u.region;
    let (rw, rh) = (r.width().max(0) as usize, r.height().max(0) as usize);
    if r.left < 0 || r.top < 0 || r.right > w || r.bottom > h || u.rgba.len() < rw * rh * 4 {
        tracing::warn!(?r, "window surface update out of bounds");
        return false;
    }
    let Ok(mut data) = s.data() else {
        return false;
    };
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
    true
}

fn send(tx: &UnboundedSender<EngineCommand>, cmd: EngineCommand) -> bool {
    let ok = tx.send(cmd).is_ok();
    if !ok {
        tracing::debug!("engine command channel closed");
    }
    ok
}

fn rail(tx: &UnboundedSender<EngineCommand>, cmd: RailCommand) -> bool {
    send(tx, EngineCommand::Rail(cmd))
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
    chrome_h: Cell<i32>,
    /// Window pixels delivered by the graphics pipeline (preferred over the desktop).
    pixels: Pixels,
    press: RefCell<Option<Press>>,
    pointer: Cell<(f64, f64)>,
    /// Content geometry last requested from or reported by the toolkit: x, y, width, height.
    applied: Cell<(i32, i32, i32, i32)>,
    /// Geometry seen once by the watcher, reported when it is seen again unchanged.
    pending_geo: Cell<Option<(i32, i32, i32, i32)>>,
    /// Show state the local window is known to be in (server driven or reported).
    local_state: Cell<RailShowState>,
    created: Instant,
    moving: Cell<bool>,
    move_kind: Cell<Option<RailMoveType>>,
    move_device: RefCell<Option<gdk::Device>>,
    keys: RefCell<HashMap<u32, EngineCommand>>,
    buttons: RefCell<HashSet<u32>>,
    wheel: Cell<(f64, f64)>,
}

impl Shared {
    fn passive(&self) -> bool {
        geom::is_passive(&self.info.borrow())
    }
}

/// A local window for one remote window.
pub struct RailWin {
    window: gtk::Window,
    area: gtk::DrawingArea,
    header_icon: RefCell<Option<gtk::Image>>,
    shared: Rc<Shared>,
}

impl RailWin {
    #[allow(clippy::too_many_arguments)]
    /// Create (and show, unless hidden) the local window for `info`. `windows_server` is
    /// `true` when the server used HandshakeEx (a Windows server, which draws its own frames).
    pub fn new(
        app: &gtk::Application,
        info: &RailWindow,
        fb: &Framebuffer,
        pixels: Pixels,
        commands: &UnboundedSender<EngineCommand>,
        mode: Decorations,
        windows_server: bool,
        owner: Option<&gtk::Window>,
    ) -> Rc<Self> {
        let local_frame = geom::local_decorations(info, mode, windows_server);
        let content = geom::content_rect(info, local_frame);
        let passive = geom::is_passive(info);
        let window = gtk::Window::builder()
            .application(app)
            .decorated(local_frame)
            .resizable(info.is_resizable() || local_frame)
            .title(&info.title)
            .default_width(content.width().max(1))
            .default_height(content.height().max(1))
            .build();
        // No border, padding or shadow around the content (the CSS class also covers the
        // client-side title bar case): the drawing area then is the content.
        window.add_css_class("rail-bare");
        let area = gtk::DrawingArea::new();
        area.set_hexpand(true);
        area.set_vexpand(true);
        area.set_focusable(!passive);
        window.set_child(Some(&area));
        if passive {
            window.set_focus_on_click(false);
            window.set_focusable(false);
        }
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
            chrome_h: Cell::new(chrome_h),
            pixels,
            press: RefCell::new(None),
            pointer: Cell::new((0.0, 0.0)),
            applied: Cell::new((content.left, content.top, content.width(), content.height())),
            pending_geo: Cell::new(None),
            local_state: Cell::new(RailShowState::Normal),
            created: Instant::now(),
            moving: Cell::new(false),
            move_kind: Cell::new(None),
            move_device: RefCell::new(None),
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
        me.watch_geometry();
        me.apply_show_state(RailShowState::Hidden, info.show_state, info.cloaked);
        tracing::debug!(win = %geom::describe(info), local_frame, passive, chrome_h, "RemoteApp window created");
        me
    }

    /// The GTK window.
    pub fn gtk(&self) -> &gtk::Window {
        &self.window
    }

    fn install_draw(&self) {
        let sh = self.shared.clone();
        self.area.set_draw_func(move |_, cr, w, h| {
            let info = sh.info.borrow();
            let content = geom::content_rect(&info, sh.local_frame);
            match geom::clip_rects(&info, content) {
                Some(clip) => {
                    // Outside the visible region the window is transparent.
                    cr.set_operator(cairo::Operator::Clear);
                    let _ = cr.paint();
                    cr.set_operator(cairo::Operator::Over);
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
                None => {
                    cr.set_source_rgb(0.0, 0.0, 0.0);
                    cr.rectangle(0.0, 0.0, f64::from(w), f64::from(h));
                    let _ = cr.fill();
                }
            }
            if let Some(s) = sh.pixels.borrow().as_ref() {
                // The surface covers the whole window rectangle.
                let (ox, oy) = (info.rect.left - content.left, info.rect.top - content.top);
                if cr
                    .set_source_surface(s, f64::from(ox), f64::from(oy))
                    .is_ok()
                {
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

    /// Pointer position as desktop coordinates.
    fn pointer_desktop(&self) -> (u16, u16) {
        let sh = &self.shared;
        let content = geom::content_rect(&sh.info.borrow(), sh.local_frame);
        let local = sh
            .move_device
            .borrow()
            .as_ref()
            .and_then(|d| {
                let (surface, x, y) = d.surface_at_position();
                (surface? == self.window.surface()?).then_some((x, y))
            })
            .and_then(|(x, y)| {
                let p = self
                    .window
                    .compute_point(&self.area, &graphene::Point::new(x as f32, y as f32))?;
                Some((f64::from(p.x()), f64::from(p.y())))
            })
            .unwrap_or_else(|| sh.pointer.get());
        geom::to_desktop(content, local.0, local.1)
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
                    return glib::Propagation::Stop; // already released (grab broken)
                }
                if pressed {
                    if !sh.passive() {
                        area.grab_focus();
                    }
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
            key.connect_key_pressed(move |_, keyval, keycode, state| {
                let cmd = key_command(keyval, keycode, true);
                if crate::keytrace::enabled() {
                    crate::keytrace::key("press", keyval, keycode, state, None, cmd.as_slice());
                }
                if let Some(c) = cmd {
                    sh.keys.borrow_mut().insert(keycode, c.clone());
                    send(&sh.commands, c);
                }
                glib::Propagation::Stop
            });
        }
        {
            let sh = sh.clone();
            key.connect_key_released(move |_, keyval, keycode, state| {
                let mut pressed = sh.keys.borrow_mut().remove(&keycode);
                if pressed.is_none() {
                    // Windows delivers only the key-up for Print Screen.
                    if let Some(k) =
                        rdspan_core::keymap::pressless_release_tap(cfg!(windows), keycode)
                    {
                        let tap = [true, false].map(|pressed| EngineCommand::Key {
                            scancode: k.scancode,
                            extended: k.extended,
                            pressed,
                        });
                        if crate::keytrace::enabled() {
                            crate::keytrace::key("release", keyval, keycode, state, None, &tap);
                        }
                        for c in tap {
                            send(&sh.commands, c);
                        }
                        return;
                    }
                    // Windows: the VK may differ from the press (NumLock, Shift).
                    if cfg!(windows)
                        && let Some(sc) = rdspan_core::keymap::gdk_keycode_to_rdp(keycode)
                    {
                        let mut keys = sh.keys.borrow_mut();
                        let held = keys.iter().filter_map(|(k, c)| match c {
                            EngineCommand::Key {
                                scancode,
                                pressed: true,
                                ..
                            } => Some((*k, *scancode)),
                            _ => None,
                        });
                        if let Some(k) = rdspan_core::keymap::held_alias(held, keycode, sc.scancode)
                        {
                            pressed = keys.remove(&k);
                        }
                    }
                }
                if crate::keytrace::enabled() {
                    let r = match &pressed {
                        Some(EngineCommand::Key {
                            scancode, extended, ..
                        }) => Some(EngineCommand::Key {
                            scancode: *scancode,
                            extended: *extended,
                            pressed: false,
                        }),
                        Some(EngineCommand::Unicode { ch, .. }) => Some(EngineCommand::Unicode {
                            ch: *ch,
                            pressed: false,
                        }),
                        _ => None,
                    };
                    crate::keytrace::key("release", keyval, keycode, state, None, r.as_slice());
                }
                match pressed {
                    Some(EngineCommand::Key {
                        scancode, extended, ..
                    }) => {
                        send(
                            &sh.commands,
                            EngineCommand::Key {
                                scancode,
                                extended,
                                pressed: false,
                            },
                        );
                    }
                    Some(EngineCommand::Unicode { ch, .. }) => {
                        send(&sh.commands, EngineCommand::Unicode { ch, pressed: false });
                    }
                    _ => {}
                }
            });
        }
        self.window.add_controller(key);
    }

    fn install_window_signals(&self) {
        let sh = &self.shared;
        // Close: ask the server to close its window; ours goes when the server deletes it,
        // or right away when the connection is gone.
        {
            let sh = sh.clone();
            self.window.connect_close_request(move |_| {
                let sent = rail(
                    &sh.commands,
                    RailCommand::SysCommand {
                        window_id: sh.id,
                        command: RailSysCommand::Close,
                    },
                );
                if sent {
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            });
        }
        // Focus. Passive windows never report activation.
        {
            let sh = sh.clone();
            self.window.connect_is_active_notify(move |w| {
                if sh.passive() {
                    return;
                }
                let enabled = w.is_active();
                if crate::keytrace::enabled() {
                    let g = if enabled { "gained" } else { "lost" };
                    crate::keytrace::note(&format!("focus {g}: RemoteApp window {}", sh.id));
                }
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
                    if crate::keytrace::enabled() {
                        crate::keytrace::note(
                            "sending ReleaseAllKeys (RemoteApp window lost focus)",
                        );
                    }
                    send(&sh.commands, EngineCommand::ReleaseAllKeys);
                }
            });
        }
        // Realize: window type and taskbar hints (before map), input region, state tracking.
        {
            let sh = sh.clone();
            let me = self.weak_parts();
            self.window.connect_realize(move |w| {
                let info = sh.info.borrow().clone();
                let kind = if info.is_no_activate() && info.is_tool_window() {
                    WindowKind::Tooltip
                } else if info.is_popup_without_caption() {
                    WindowKind::PopupMenu
                } else if info.is_tool_window() {
                    WindowKind::Utility
                } else {
                    WindowKind::Normal
                };
                x11::set_hints(w, kind, !info.wants_taskbar_entry());
                if let Some((win, area)) = me.upgrade_parts() {
                    update_region(&sh, &win, &area);
                }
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
            let parts = self.weak_parts();
            self.window.connect_map(move |w| {
                if sh.local_state.get() == RailShowState::Normal {
                    let (x, y, cw, ch) = sh.applied.get();
                    place(w, sh.local_frame, sh.chrome_h.get(), x, y, cw, ch);
                }
                // Window managers may place the window after mapping; assert once more,
                // with the title bar height measured from the real layout.
                let sh = sh.clone();
                let parts = parts.clone();
                glib::timeout_add_local_once(Duration::from_millis(120), move || {
                    let Some((w, area)) = parts.upgrade_parts() else {
                        return;
                    };
                    if sh.local_frame && area.height() > 0 && w.height() > area.height() {
                        sh.chrome_h.set(w.height() - area.height());
                    }
                    if sh.local_state.get() == RailShowState::Normal {
                        let (x, y, cw, ch) = sh.applied.get();
                        place(&w, sh.local_frame, sh.chrome_h.get(), x, y, cw, ch);
                    }
                });
            });
        }
        // Keep the input region in step with the size.
        {
            let sh = sh.clone();
            let window = self.window.clone();
            self.area.connect_resize(move |a, _, _| {
                update_region(&sh, &window, a);
            });
        }
    }

    fn weak_parts(&self) -> WeakParts {
        WeakParts {
            window: self.window.downgrade(),
            area: self.area.downgrade(),
        }
    }

    /// Content geometry (x, y, width, height) in desktop pixels as the toolkit has it now:
    /// the origin of the drawing area, not of the X window, so the title bar and borders do
    /// not skew it.
    fn content_geometry(&self) -> Option<(i32, i32, i32, i32)> {
        let (px, py) = x11::position(&self.window)?;
        let p = self
            .area
            .compute_point(&self.window, &graphene::Point::new(0.0, 0.0))?;
        Some((
            px + p.x().round() as i32,
            py + p.y().round() as i32,
            self.area.width(),
            self.area.height(),
        ))
    }

    /// Report window manager and user driven position or size changes to the server: a
    /// changed geometry is sent once it has been seen unchanged on two polls.
    fn watch_geometry(self: &Rc<Self>) {
        let me = Rc::downgrade(self);
        glib::timeout_add_local(GEOMETRY_POLL, move || {
            let Some(me) = me.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let sh = &me.shared;
            if !me.window.is_visible()
                || sh.moving.get()
                || sh.created.elapsed() < SETTLE_TIME
                || sh.local_state.get() != RailShowState::Normal
                || me.area.width() <= 1
            {
                sh.pending_geo.set(None);
                return glib::ControlFlow::Continue;
            }
            let (ax, ay, _, _) = sh.applied.get();
            let geo = me
                .content_geometry()
                .unwrap_or((ax, ay, me.area.width(), me.area.height()));
            if geo == sh.applied.get() {
                sh.pending_geo.set(None);
            } else if sh.pending_geo.get() == Some(geo) {
                sh.pending_geo.set(None);
                sh.applied.set(geo);
                me.report_geometry(geo);
            } else {
                sh.pending_geo.set(Some(geo));
            }
            glib::ControlFlow::Continue
        });
    }

    fn report_geometry(&self, (x, y, w, h): (i32, i32, i32, i32)) {
        let sh = &self.shared;
        let rect = geom::server_rect_for(&sh.info.borrow(), sh.local_frame, x, y, w, h);
        rail(
            &sh.commands,
            RailCommand::WindowMove {
                window_id: sh.id,
                rect,
            },
        );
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
        // Minimized or maximized windows keep their local geometry; the server rectangle
        // of a minimized window is a parking position.
        let placeable = new.show_state == RailShowState::Normal
            && self.shared.local_state.get() == RailShowState::Normal
            && content.left > PARKED
            && content.top > PARKED;
        if want != self.shared.applied.get() && placeable {
            self.shared.applied.set(want);
            self.shared.pending_geo.set(None);
            if want.2 > 0 && want.3 > 0 {
                place(
                    &self.window,
                    self.shared.local_frame,
                    self.shared.chrome_h.get(),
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
        update_region(&self.shared, &self.window, &self.area);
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

    /// Bring to the front and give focus (never for passive windows).
    pub fn present(&self) {
        if self.shared.passive() {
            return;
        }
        if self.window.is_visible() && !self.window.is_active() {
            self.window.present();
        }
    }

    /// Raise without taking focus (z-order sync); no-op without X11.
    ///
    /// `XRaiseWindow` puts the window above every window on the screen, including local
    /// non-RDSpan ones, and there is no cheap way to restrict it to "above RDSpan windows
    /// only". So the server's z-order is applied only while one of this application's
    /// windows is active (the user is working in RDSpan); otherwise a server could keep
    /// drawing its windows over local applications.
    pub fn raise(&self) {
        let app_active = self
            .window
            .application()
            .is_some_and(|a| a.active_window().is_some());
        if self.window.is_visible() && app_active {
            x11::raise(&self.window);
        }
    }

    /// Redraw the whole window.
    pub fn queue_draw(&self) {
        self.area.queue_draw();
    }

    /// Redraw if a desktop rectangle overlaps this window's content.
    pub fn damage(&self, x: i32, y: i32, w: i32, h: i32) {
        if self.shared.pixels.borrow().is_some() {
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

    /// Set the cursor shown over this window.
    pub fn set_cursor(&self, cursor: Option<&gdk::Cursor>) {
        self.area.set_cursor(cursor);
    }

    /// Start a compositor-driven move or resize requested by the server
    /// ([`RailMoveType`]). The end is detected by polling and finished with
    /// [`Self::end_local_move`]; keyboard moves are not supported (logged).
    pub fn begin_local_move(self: &Rc<Self>, kind: RailMoveType) {
        if matches!(kind, RailMoveType::KeyMove | RailMoveType::KeySize) {
            tracing::debug!(
                ?kind,
                "keyboard move/size requested by the server (unsupported)"
            );
            return;
        }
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
        self.shared.move_kind.set(Some(kind));
        *self.shared.move_device.borrow_mut() = Some(device.clone());
        match geom::surface_edge(kind) {
            None => top.begin_move(&device, button as i32, x, y, time),
            Some(edge) => top.begin_resize(edge, Some(&device), button as i32, x, y, time),
        }
        self.watch_move_end(device);
    }

    /// Finish a server-requested move or resize: the compositor swallowed the button
    /// release, so replay it to the server (pointer position, then left button up) and drop
    /// the stale pressed state. Keyboard moves report the final rectangle instead.
    /// Idempotent; also driven by the server's end-of-move PDU.
    pub fn end_local_move(&self) {
        let sh = &self.shared;
        if !sh.moving.replace(false) {
            return;
        }
        let kind = sh.move_kind.take();
        if matches!(kind, Some(RailMoveType::KeyMove | RailMoveType::KeySize)) {
            let (ax, ay, _, _) = sh.applied.get();
            let geo =
                self.content_geometry()
                    .unwrap_or((ax, ay, self.area.width(), self.area.height()));
            sh.applied.set(geo);
            self.report_geometry(geo);
        } else {
            let (x, y) = self.pointer_desktop();
            send(&sh.commands, EngineCommand::MouseMove { x, y });
            send(
                &sh.commands,
                EngineCommand::MouseButton {
                    button: MouseButton::Left,
                    pressed: false,
                },
            );
            sh.buttons.borrow_mut().remove(&1);
            // The final geometry is picked up by the geometry watcher.
        }
        *sh.move_device.borrow_mut() = None;
    }

    /// Poll until the pointer button is up and the window rests, then end the move.
    fn watch_move_end(self: &Rc<Self>, device: gdk::Device) {
        let me = Rc::downgrade(self);
        let still = Cell::new(0u32);
        let last = Cell::new(None::<(i32, i32, i32, i32)>);
        glib::timeout_add_local(MOVE_POLL, move || {
            let Some(me) = me.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if !me.shared.moving.get() {
                return glib::ControlFlow::Break;
            }
            let buttons_up = !device.modifier_state().intersects(
                gdk::ModifierType::BUTTON1_MASK
                    | gdk::ModifierType::BUTTON2_MASK
                    | gdk::ModifierType::BUTTON3_MASK,
            );
            let geo = me.content_geometry();
            if geo == last.get() {
                still.set(still.get() + 1);
            } else {
                still.set(0);
                last.set(geo);
            }
            if !(buttons_up && still.get() >= 3) {
                return glib::ControlFlow::Continue;
            }
            me.end_local_move();
            glib::ControlFlow::Break
        });
    }

    /// Destroy the local window.
    pub fn destroy(&self) {
        self.window.destroy();
    }
}

/// Weak references to the widgets of a window, for closures stored on the window itself.
#[derive(Clone)]
struct WeakParts {
    window: glib::WeakRef<gtk::Window>,
    area: glib::WeakRef<gtk::DrawingArea>,
}

impl WeakParts {
    fn upgrade_parts(&self) -> Option<(gtk::Window, gtk::DrawingArea)> {
        Some((self.window.upgrade()?, self.area.upgrade()?))
    }
}

/// Input region for the visible region (free function for use from signal closures).
fn update_region(sh: &Shared, window: &gtk::Window, area: &gtk::DrawingArea) {
    if sh.local_frame {
        return;
    }
    let Some(surface) = window.surface() else {
        return;
    };
    let info = sh.info.borrow();
    let content = geom::content_rect(&info, false);
    let rects: Vec<cairo::RectangleInt> = match geom::clip_rects(&info, content) {
        Some(c) => c
            .iter()
            .map(|r| cairo::RectangleInt::new(r.left, r.top, r.width(), r.height()))
            .collect(),
        None => vec![cairo::RectangleInt::new(
            0,
            0,
            area.width().max(content.width()).max(1),
            area.height().max(content.height()).max(1),
        )],
    };
    surface.set_input_region(Some(&cairo::Region::create_rectangles(&rects)));
}

/// Geometry of every monitor in logical pixels (the area windows may be placed in; GTK 4
/// exposes no work area, so panels are not subtracted).
fn monitor_rects() -> Vec<(i32, i32, i32, i32)> {
    let Some(display) = gdk::Display::default() else {
        return Vec::new();
    };
    let list = display.monitors();
    (0..list.n_items())
        .filter_map(|i| list.item(i).and_downcast::<gdk::Monitor>())
        .map(|m| {
            let g = m.geometry();
            (g.x(), g.y(), g.width(), g.height())
        })
        .collect()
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
        // For framed windows the X window origin is the frame origin, one title bar above
        // the content.
        let y = if local_frame { y - chrome_h } else { y };
        // The server is not trusted with placement: keep at least 32x32 px of the window
        // on a monitor so it can neither hide off-screen nor be parked out of reach.
        let (fw, fh) = (
            cw.max(1),
            (ch + if local_frame { chrome_h } else { 0 }).max(1),
        );
        let (x, y) = geom::clamp_visible(x, y, fw, fh, &monitor_rects());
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
