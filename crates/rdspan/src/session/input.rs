//! Keyboard and mouse input forwarding, mstsc local shortcuts, lock key sync,
//! Windows key (system shortcut) inhibition and edge auto-scroll.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk4 as gtk;
use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use rdspan_core::engine::{EngineCommand, MouseButton};
use rdspan_core::keymap::{HwKeys, NATIVE_HW_KEYS};
use rdspan_core::settings::KeyboardHook;
use tokio::sync::mpsc::UnboundedSender;

use super::canvas::{Canvas, ViewMode};
use super::screenshot::Kind as ShotKind;

/// Local interval between pointer moves sent to the engine (about 60 per second).
const MOVE_INTERVAL: Duration = Duration::from_millis(16);
/// How long after Ctrl+Alt was broken a press-less numpad release still counts as part of
/// the chord (XKB turns Ctrl+Alt+KP_Add/Subtract into keysyms GDK reports only as releases).
const CHORD_GRACE: Duration = Duration::from_millis(500);
/// Distance from the viewport edge that triggers auto-scroll, in logical pixels.
const EDGE_MARGIN: f64 = 2.0;
/// Auto-scroll step per 16 ms tick, in logical pixels.
const EDGE_STEP: f64 = 12.0;

/// Alt plus one of these keys sends the mstsc equivalent of a Windows key combination
/// (documented in the Remote Desktop keyboard shortcut list). They are honoured in every
/// `keyboardhook` mode: Microsoft documents them as always available, also when the real
/// combination would reach the remote computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AltKey {
    /// Alt+Page Up: Alt+Tab (switch programs left to right).
    PageUp,
    /// Alt+Page Down: Alt+Shift+Tab.
    PageDown,
    /// Alt+Insert: Alt+Esc (cycle programs in the order they were started).
    Insert,
    /// Alt+Home: Ctrl+Esc (Start menu).
    Home,
}

/// Shortcuts handled locally instead of being sent to the remote computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalShortcut {
    /// Ctrl+Alt+Break / Ctrl+Alt+Pause: toggle full screen.
    ToggleFullscreen,
    /// Ctrl+Alt+End: send Ctrl+Alt+Del to the remote.
    CtrlAltDel,
    /// Ctrl+Alt+Plus (numpad): copy the whole remote desktop (mstsc: Print Screen).
    ScreenshotDesktop,
    /// Ctrl+Alt+Minus (numpad): copy the active window (mstsc: Alt+Print Screen); here the
    /// visible part of the desktop.
    ScreenshotWindow,
    /// Alt+Page Up/Page Down/Insert/Home.
    AltEquivalent(AltKey),
}

fn alt_key(keys: &HwKeys, keyval: gdk::Key, keycode: u32) -> Option<AltKey> {
    if keyval == gdk::Key::Page_Up || keyval == gdk::Key::KP_Page_Up || keycode == keys.page_up {
        Some(AltKey::PageUp)
    } else if keyval == gdk::Key::Page_Down
        || keyval == gdk::Key::KP_Page_Down
        || keycode == keys.page_down
    {
        Some(AltKey::PageDown)
    } else if keyval == gdk::Key::Insert || keyval == gdk::Key::KP_Insert || keycode == keys.insert
    {
        Some(AltKey::Insert)
    } else if keyval == gdk::Key::Home || keyval == gdk::Key::KP_Home || keycode == keys.home {
        Some(AltKey::Home)
    } else {
        None
    }
}

/// Classify a key press as a local shortcut. `keycode` is the GDK hardware keycode (evdev + 8
/// on X11 and Wayland, the Windows virtual-key code on Windows), checked in addition to the
/// keyval so it works on any layout.
pub fn local_shortcut(
    keyval: gdk::Key,
    keycode: u32,
    state: gdk::ModifierType,
) -> Option<LocalShortcut> {
    local_shortcut_for(&NATIVE_HW_KEYS, keyval, keycode, state)
}

fn local_shortcut_for(
    keys: &HwKeys,
    keyval: gdk::Key,
    keycode: u32,
    state: gdk::ModifierType,
) -> Option<LocalShortcut> {
    let alt = state.contains(gdk::ModifierType::ALT_MASK);
    let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
    if alt && !ctrl {
        return alt_key(keys, keyval, keycode).map(LocalShortcut::AltEquivalent);
    }
    if !(alt && ctrl) {
        return None;
    }
    if keyval == gdk::Key::Pause
        || keyval == gdk::Key::Break
        || keycode == keys.pause
        || keycode == keys.pause_alt
    {
        Some(LocalShortcut::ToggleFullscreen)
    } else if keyval == gdk::Key::End || keyval == gdk::Key::KP_End || keycode == keys.end {
        Some(LocalShortcut::CtrlAltDel)
    } else if keyval == gdk::Key::KP_Add || keycode == keys.kp_add {
        Some(LocalShortcut::ScreenshotDesktop)
    } else if keyval == gdk::Key::KP_Subtract || keycode == keys.kp_subtract {
        Some(LocalShortcut::ScreenshotWindow)
    } else {
        None
    }
}

/// Commands for an Alt+Page Up/Page Down/Insert/Home press. Alt is already down on the
/// remote, so only the substitute keys are sent (Tab, Shift+Tab, Esc). Shift+Tab does not
/// press Shift again when `shift_held`. Ctrl+Esc needs Alt up, so `alt_release` (the release
/// of the held Alt keys) is sent after Ctrl goes down.
pub fn alt_equivalent_commands(
    key: AltKey,
    alt_release: &[EngineCommand],
    shift_held: bool,
) -> Vec<EngineCommand> {
    let k = |scancode: u16, pressed: bool| EngineCommand::Key {
        scancode,
        extended: false,
        pressed,
    };
    const TAB: u16 = 0x0F;
    const ESC: u16 = 0x01;
    const SHIFT: u16 = 0x2A;
    const CTRL: u16 = 0x1D;
    match key {
        AltKey::PageUp => vec![k(TAB, true), k(TAB, false)],
        AltKey::PageDown if shift_held => vec![k(TAB, true), k(TAB, false)],
        AltKey::PageDown => vec![k(SHIFT, true), k(TAB, true), k(TAB, false), k(SHIFT, false)],
        AltKey::Insert => vec![k(ESC, true), k(ESC, false)],
        AltKey::Home => {
            // Alt goes up only after Ctrl is down: a lone Alt tap would open the menu mode,
            // and a key between Alt down and up cancels it.
            let mut v = vec![k(CTRL, true)];
            v.extend_from_slice(alt_release);
            v.extend([k(ESC, true), k(ESC, false), k(CTRL, false)]);
            v
        }
    }
}

/// Commands for Ctrl+Alt+End. When Ctrl and Alt are already held on the remote
/// only Del is sent; otherwise the whole Ctrl, Alt, Del sequence.
pub fn ctrl_alt_del_commands(ctrl_down: bool, alt_down: bool) -> Vec<EngineCommand> {
    if ctrl_down && alt_down {
        let del = |pressed| EngineCommand::Key {
            scancode: 0x53,
            extended: true,
            pressed,
        };
        vec![del(true), del(false)]
    } else {
        ctrl_alt_del_sequence()
    }
}

/// The release matching a forwarded press command.
pub fn release_of(cmd: &EngineCommand) -> Option<EngineCommand> {
    match *cmd {
        EngineCommand::Key {
            scancode, extended, ..
        } => Some(EngineCommand::Key {
            scancode,
            extended,
            pressed: false,
        }),
        EngineCommand::Unicode { ch, .. } => Some(EngineCommand::Unicode { ch, pressed: false }),
        _ => None,
    }
}

/// Keyboard bookkeeping shared by the key and focus controllers.
#[derive(Default)]
struct KeyState {
    /// Keycodes whose press was consumed locally; their release is not forwarded.
    consumed: RefCell<HashSet<u32>>,
    /// When Ctrl or Alt was last released while both were held.
    chord_released: Cell<Option<Instant>>,
    /// Press command sent per keycode (XKB turns Ctrl+Alt+KP_Add/Subtract into XF86
    /// keysyms GDK never reports as presses, so a release without a press is dropped).
    sent: RefCell<HashMap<u32, EngineCommand>>,
}

impl KeyState {
    /// Releases for the pressed keys with this scancode (either extended flavour), and
    /// forget those keys so their physical release is not
    /// forwarded a second time.
    fn take_release_all(&self, scancode: u16) -> Vec<EngineCommand> {
        let mut sent = self.sent.borrow_mut();
        let keys: Vec<u32> = sent
            .iter()
            .filter(|(_, c)| {
                matches!(c, EngineCommand::Key { scancode: s, pressed: true, .. } if *s == scancode)
            })
            .map(|(k, _)| *k)
            .collect();
        keys.iter()
            .filter_map(|k| sent.remove(k))
            .filter_map(|c| release_of(&c))
            .collect()
    }

    /// Windows: the held key whose scancode equals the one `keycode` maps to, removed and
    /// returned (the VK changed between press and release).
    fn take_alias(&self, keycode: u32) -> Option<EngineCommand> {
        let scancode = rdspan_core::keymap::gdk_keycode_to_rdp(keycode)?.scancode;
        let mut sent = self.sent.borrow_mut();
        let held = sent.iter().filter_map(|(k, c)| match c {
            EngineCommand::Key {
                scancode: s,
                pressed: true,
                ..
            } => Some((*k, *s)),
            _ => None,
        });
        let k = rdspan_core::keymap::held_alias(held, keycode, scancode)?;
        sent.remove(&k)
    }

    fn held(&self, scancode: u16) -> bool {
        self.sent.borrow().values().any(|c| {
            matches!(c, EngineCommand::Key { scancode: s, pressed: true, .. } if *s == scancode)
        })
    }
}

/// The command sequence for Ctrl+Alt+Del: Ctrl, Alt, Del down, then up in reverse.
pub fn ctrl_alt_del_sequence() -> Vec<EngineCommand> {
    let key = |scancode: u16, extended: bool, pressed: bool| EngineCommand::Key {
        scancode,
        extended,
        pressed,
    };
    vec![
        key(0x1D, false, true),
        key(0x38, false, true),
        key(0x53, true, true),
        key(0x53, true, false),
        key(0x38, false, false),
        key(0x1D, false, false),
    ]
}

/// Look up the RDP scancode for a GDK hardware keycode.
fn lookup_scancode(keycode: u32) -> Option<(u16, bool)> {
    rdspan_core::keymap::gdk_keycode_to_rdp(keycode).map(|k| (k.scancode, k.extended))
}

/// Turn a key event into engine commands (scancode, else Unicode, else nothing).
pub fn key_command(keyval: gdk::Key, keycode: u32, pressed: bool) -> Option<EngineCommand> {
    if let Some((scancode, extended)) = lookup_scancode(keycode) {
        return Some(EngineCommand::Key {
            scancode,
            extended,
            pressed,
        });
    }
    keyval
        .to_unicode()
        .map(|ch| EngineCommand::Unicode { ch, pressed })
}

/// Accumulates scroll deltas (GTK notches) into WHEEL_DELTA units of 120.
#[derive(Debug, Default)]
pub struct WheelAccumulator {
    v: f64,
    h: f64,
}

impl WheelAccumulator {
    /// Add GTK scroll deltas; returns `(vertical, units)` events for every whole 120.
    /// GTK dy > 0 is scroll down, which Windows reports as negative.
    pub fn add(&mut self, dx: f64, dy: f64) -> Vec<(bool, i16)> {
        let mut out = Vec::new();
        self.v -= dy * 120.0;
        self.h += dx * 120.0;
        for (vertical, acc) in [(true, &mut self.v), (false, &mut self.h)] {
            let n = ((*acc + acc.signum() * 1e-6) / 120.0)
                .trunc()
                .clamp(-273.0, 273.0);
            if n != 0.0 {
                *acc -= n * 120.0;
                out.push((vertical, (n * 120.0) as i16));
            }
        }
        out
    }
}

/// Which way to auto-scroll for a pointer at `(px, py)` in viewport coordinates.
/// Returns `(dx, dy)` each in -1..=1.
#[allow(clippy::too_many_arguments)]
pub fn edge_scroll_direction(
    px: f64,
    py: f64,
    vw: f64,
    vh: f64,
    can_left: bool,
    can_right: bool,
    can_up: bool,
    can_down: bool,
) -> (i32, i32) {
    let dx = if px < EDGE_MARGIN && can_left {
        -1
    } else if px >= vw - EDGE_MARGIN && can_right {
        1
    } else {
        0
    };
    let dy = if py < EDGE_MARGIN && can_up {
        -1
    } else if py >= vh - EDGE_MARGIN && can_down {
        1
    } else {
        0
    };
    (dx, dy)
}

/// Convert surface coordinates of an event to coordinates of `widget`.
fn surface_to_widget(widget: &gtk::DrawingArea, x: f64, y: f64) -> Option<(f64, f64)> {
    let native = widget.native()?;
    let (nx, ny) = native.surface_transform();
    let p = native.upcast_ref::<gtk::Widget>().compute_point(
        widget,
        &gtk::graphene::Point::new((x - nx) as f32, (y - ny) as f32),
    )?;
    Some((f64::from(p.x()), f64::from(p.y())))
}

/// Map a GDK button number to an engine button.
pub fn map_button(button: u32) -> Option<MouseButton> {
    match button {
        1 => Some(MouseButton::Left),
        2 => Some(MouseButton::Middle),
        3 => Some(MouseButton::Right),
        8 => Some(MouseButton::X1),
        9 => Some(MouseButton::X2),
        _ => None,
    }
}

/// What to do with a pointer position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThrottleAction {
    /// Send this position now.
    SendNow((u16, u16)),
    /// Hold; call `flush` after this delay.
    Defer(Duration),
    /// Duplicate of the last position, nothing to do.
    Nothing,
}

/// Coalesces pointer moves to at most one per interval, always delivering the last.
#[derive(Debug)]
pub struct MoveThrottle {
    interval: Duration,
    last_time: Option<Instant>,
    last_sent: Option<(u16, u16)>,
    pending: Option<(u16, u16)>,
}

impl MoveThrottle {
    /// New throttle with the given minimum interval.
    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            last_time: None,
            last_sent: None,
            pending: None,
        }
    }

    /// Offer a new position at time `now`.
    pub fn submit(&mut self, now: Instant, pos: (u16, u16)) -> ThrottleAction {
        if self.last_sent == Some(pos) {
            self.pending = None;
            return ThrottleAction::Nothing;
        }
        match self.last_time {
            Some(t) if now.duration_since(t) < self.interval => {
                self.pending = Some(pos);
                ThrottleAction::Defer(self.interval - now.duration_since(t))
            }
            _ => {
                self.mark_sent(now, pos);
                ThrottleAction::SendNow(pos)
            }
        }
    }

    /// Take the pending position, if any, marking it as sent.
    pub fn flush(&mut self, now: Instant) -> Option<(u16, u16)> {
        let pos = self.pending.take()?;
        if self.last_sent == Some(pos) {
            return None;
        }
        self.mark_sent(now, pos);
        Some(pos)
    }

    /// Send immediately regardless of the interval (before button events).
    pub fn force(&mut self, now: Instant, pos: (u16, u16)) -> Option<(u16, u16)> {
        self.pending = None;
        if self.last_sent == Some(pos) {
            return None;
        }
        self.mark_sent(now, pos);
        Some(pos)
    }

    fn mark_sent(&mut self, now: Instant, pos: (u16, u16)) {
        self.last_time = Some(now);
        self.last_sent = Some(pos);
        self.pending = None;
    }
}

/// Behaviour options for `Input`.
pub struct InputConfig {
    /// `keyboardhook:i` mode.
    pub keyboard_hook: KeyboardHook,
    /// Called for Ctrl+Alt+Break.
    pub toggle_fullscreen: Rc<dyn Fn()>,
    /// Called for Ctrl+Alt+Plus / Ctrl+Alt+Minus.
    pub screenshot: Rc<dyn Fn(ShotKind)>,
}

fn send(cmds: &UnboundedSender<EngineCommand>, cmd: EngineCommand) {
    if cmds.send(cmd).is_err() {
        tracing::debug!("engine command channel closed");
    }
}

/// Input state shared by every window of a session (multi monitor sessions have one
/// window per monitor): key bookkeeping and pointer move throttling.
pub struct Input {
    cmds: UnboundedSender<EngineCommand>,
    cfg: InputConfig,
    ks: Rc<KeyState>,
    throttle: Rc<RefCell<MoveThrottle>>,
    timer_armed: Rc<Cell<bool>>,
    focus: Rc<Focus>,
}

/// Focus bookkeeping across the windows of one session: moving between our own windows
/// must neither release the held keys nor resend the lock state.
#[derive(Default)]
struct Focus {
    windows: RefCell<Vec<glib::WeakRef<gtk::ApplicationWindow>>>,
    /// Whether some session window was active (the session has keyboard focus).
    active: Cell<bool>,
}

impl Focus {
    fn any_active(&self) -> bool {
        self.windows
            .borrow()
            .iter()
            .filter_map(|w| w.upgrade())
            .any(|w| w.is_active())
    }
}

/// Delay before losing focus counts as leaving the session (focus moving between two of
/// our windows deactivates one a moment before the other activates).
const FOCUS_GRACE: Duration = Duration::from_millis(30);

impl Input {
    /// New shared input state sending to `cmds`.
    pub fn new(cmds: UnboundedSender<EngineCommand>, cfg: InputConfig) -> Rc<Input> {
        Rc::new(Input {
            cmds,
            cfg,
            ks: Rc::default(),
            throttle: Rc::new(RefCell::new(MoveThrottle::new(MOVE_INTERVAL))),
            timer_armed: Rc::new(Cell::new(false)),
            focus: Rc::default(),
        })
    }

    /// Install keyboard and mouse controllers on a window and its canvas. Positions are
    /// mapped by the canvas, so a window showing part of the desktop reports desktop
    /// coordinates.
    pub fn install_window(&self, window: &gtk::ApplicationWindow, canvas: &Canvas) {
        install_keyboard(window, self.cmds.clone(), &self.cfg, self.ks.clone());
        self.focus.windows.borrow_mut().push(window.downgrade());
        install_focus(
            window,
            self.cmds.clone(),
            self.cfg.keyboard_hook,
            self.ks.clone(),
            self.focus.clone(),
        );
        install_mouse(
            canvas,
            self.cmds.clone(),
            self.throttle.clone(),
            self.timer_armed.clone(),
        );
    }
}

fn install_keyboard(
    window: &gtk::ApplicationWindow,
    cmds: UnboundedSender<EngineCommand>,
    cfg: &InputConfig,
    state_rc: Rc<KeyState>,
) {
    let key = gtk::EventControllerKey::new();
    key.set_propagation_phase(gtk::PropagationPhase::Capture);

    {
        let cmds = cmds.clone();
        let ks = state_rc.clone();
        let toggle = cfg.toggle_fullscreen.clone();
        let shot = cfg.screenshot.clone();
        key.connect_key_pressed(move |_, keyval, keycode, state| {
            let shortcut = local_shortcut(keyval, keycode, state);
            if let Some(sc) = shortcut {
                // `false` for an auto-repeat of a key whose press was already consumed.
                let first = ks.consumed.borrow_mut().insert(keycode);
                match sc {
                    LocalShortcut::ToggleFullscreen => toggle(),
                    LocalShortcut::CtrlAltDel => {
                        let cs = ctrl_alt_del_commands(ks.held(0x1D), ks.held(0x38));
                        trace_key(
                            "press",
                            keyval,
                            keycode,
                            state,
                            shortcut.as_ref().map(|s| s as _),
                            &cs,
                        );
                        for c in cs {
                            send(&cmds, c);
                        }
                        return glib::Propagation::Stop;
                    }
                    LocalShortcut::ScreenshotDesktop if first => shot(ShotKind::Desktop),
                    LocalShortcut::ScreenshotWindow if first => shot(ShotKind::Viewport),
                    LocalShortcut::ScreenshotDesktop | LocalShortcut::ScreenshotWindow => {}
                    LocalShortcut::AltEquivalent(k) => {
                        let alt_up = if k == AltKey::Home {
                            ks.take_release_all(0x38)
                        } else {
                            Vec::new()
                        };
                        let shift = ks.held(0x2A) || ks.held(0x36);
                        let cs = alt_equivalent_commands(k, &alt_up, shift);
                        trace_key(
                            "press",
                            keyval,
                            keycode,
                            state,
                            shortcut.as_ref().map(|s| s as _),
                            &cs,
                        );
                        for c in cs {
                            send(&cmds, c);
                        }
                        return glib::Propagation::Stop;
                    }
                }
                trace_key(
                    "press",
                    keyval,
                    keycode,
                    state,
                    shortcut.as_ref().map(|s| s as _),
                    &[],
                );
                return glib::Propagation::Stop;
            }
            rdspan_core::keymap::begin_forwarded_press(&mut ks.consumed.borrow_mut(), keycode);
            let cmd = key_command(keyval, keycode, true);
            if crate::keytrace::enabled() {
                trace_key("press", keyval, keycode, state, None, cmd.as_slice());
            }
            if let Some(c) = cmd {
                ks.sent.borrow_mut().insert(keycode, c.clone());
                send(&cmds, c);
            }
            glib::Propagation::Stop
        });
    }
    {
        let ks = state_rc.clone();
        let shot = cfg.screenshot.clone();
        key.connect_key_released(move |_, keyval, keycode, state| {
            let aliasing = cfg!(windows) && !ks.sent.borrow().contains_key(&keycode);
            if rdspan_core::keymap::take_consumed_release(
                &mut ks.consumed.borrow_mut(),
                keycode,
                aliasing,
                |k| rdspan_core::keymap::gdk_keycode_to_rdp(k).map(|r| r.scancode),
            ) {
                trace_key(
                    "release",
                    keyval,
                    keycode,
                    state,
                    Some(&"consumed press" as &dyn std::fmt::Debug),
                    &[],
                );
                return;
            }
            let chord = gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK;
            // On X11 the modifiers may be released before the numpad key's own release
            // arrives, so remember when a Ctrl or Alt was released out of the chord.
            if NATIVE_HW_KEYS.ctrl_alt.contains(&keycode) && state.contains(chord) {
                ks.chord_released.set(Some(Instant::now()));
            }
            let mut pressed = ks.sent.borrow_mut().remove(&keycode);
            if pressed.is_none() {
                // Windows delivers only the key-up for Print Screen.
                if let Some(k) = rdspan_core::keymap::pressless_release_tap(cfg!(windows), keycode)
                {
                    let tap = [true, false].map(|pressed| EngineCommand::Key {
                        scancode: k.scancode,
                        extended: k.extended,
                        pressed,
                    });
                    trace_key("release", keyval, keycode, state, None, &tap);
                    for c in tap {
                        send(&cmds, c);
                    }
                    return;
                }
                // Windows: the VK may differ from the press (NumLock, Shift).
                if cfg!(windows) {
                    pressed = ks.take_alias(keycode);
                }
            }
            if crate::keytrace::enabled() {
                let r = pressed.as_ref().and_then(release_of);
                trace_key("release", keyval, keycode, state, None, r.as_slice());
            }
            match pressed {
                // Release exactly what the press sent (the keyval may differ on release).
                Some(c) => {
                    if let Some(r) = release_of(&c) {
                        send(&cmds, r);
                    }
                }
                // Press-less release: Ctrl+Alt+KP_Add / KP_Subtract; go by keycode.
                None if state.contains(chord)
                    || ks
                        .chord_released
                        .get()
                        .is_some_and(|t| t.elapsed() < CHORD_GRACE) =>
                {
                    ks.chord_released.set(None);
                    if keycode == NATIVE_HW_KEYS.kp_add {
                        shot(ShotKind::Desktop);
                    } else if keycode == NATIVE_HW_KEYS.kp_subtract {
                        shot(ShotKind::Viewport);
                    }
                }
                None => {}
            }
        });
    }
    window.add_controller(key);
}

/// Key trace line (only when `RDSPAN_KEY_TRACE=1`).
fn trace_key(
    dir: &str,
    keyval: gdk::Key,
    keycode: u32,
    state: gdk::ModifierType,
    claimed: Option<&dyn std::fmt::Debug>,
    cmds: &[EngineCommand],
) {
    if crate::keytrace::enabled() {
        crate::keytrace::key(dir, keyval, keycode, state, claimed, cmds);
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

struct Inhibitor {
    window: gtk::ApplicationWindow,
    hook: KeyboardHook,
    inhibited: Cell<bool>,
}

impl Inhibitor {
    fn update(&self) {
        let active = self.window.is_active();
        let want = match self.hook {
            KeyboardHook::Remote => active,
            KeyboardHook::FullScreenOnly => active && self.window.is_fullscreen(),
            KeyboardHook::Local | KeyboardHook::RemoteApp => false,
        };
        if want == self.inhibited.get() {
            return;
        }
        let Some(toplevel) = self
            .window
            .surface()
            .and_then(|s| s.downcast::<gdk::Toplevel>().ok())
        else {
            return;
        };
        if want {
            toplevel.inhibit_system_shortcuts(None::<&gdk::Event>);
        } else {
            toplevel.restore_system_shortcuts();
        }
        self.inhibited.set(want);
        if crate::keytrace::enabled() {
            crate::keytrace::note(&format!(
                "shortcut inhibit: requested={want} granted={}",
                toplevel.is_shortcuts_inhibited()
            ));
        }
    }
}

fn install_focus(
    window: &gtk::ApplicationWindow,
    cmds: UnboundedSender<EngineCommand>,
    hook: KeyboardHook,
    ks: Rc<KeyState>,
    focus: Rc<Focus>,
) {
    let inhibitor = Rc::new(Inhibitor {
        window: window.clone(),
        hook,
        inhibited: Cell::new(false),
    });
    {
        let inhibitor = inhibitor.clone();
        window.connect_is_active_notify(move |w| {
            if crate::keytrace::enabled() {
                let g = if w.is_active() { "gained" } else { "lost" };
                crate::keytrace::note(&format!("focus {g}: session window"));
            }
            if w.is_active() {
                if !focus.active.replace(true) {
                    let (scroll, num, caps) = lock_state(&WidgetExt::display(w));
                    send(
                        &cmds,
                        EngineCommand::SyncLocks {
                            scroll,
                            num,
                            caps,
                            kana: false,
                        },
                    );
                }
            } else {
                let (focus, cmds, ks) = (focus.clone(), cmds.clone(), ks.clone());
                glib::timeout_add_local_once(FOCUS_GRACE, move || {
                    if !focus.any_active() && focus.active.replace(false) {
                        ks.consumed.borrow_mut().clear();
                        ks.sent.borrow_mut().clear();
                        if crate::keytrace::enabled() {
                            crate::keytrace::note(
                                "sending ReleaseAllKeys (focus left the session)",
                            );
                        }
                        send(&cmds, EngineCommand::ReleaseAllKeys);
                    }
                });
            }
            inhibitor.update();
        });
    }
    window.connect_fullscreened_notify(move |_| inhibitor.update());
}

struct AutoScroll {
    dir: Cell<(i32, i32)>,
    running: Cell<bool>,
    /// Pointer position in viewport coordinates.
    pointer: Cell<(f64, f64)>,
}

fn install_mouse(
    canvas: &Canvas,
    cmds: UnboundedSender<EngineCommand>,
    throttle: Rc<RefCell<MoveThrottle>>,
    timer_armed: Rc<Cell<bool>>,
) {
    let area = canvas.area().clone();

    // Shared pointer submit: widget coordinates -> remote move, throttled.
    let submit: Rc<dyn Fn(f64, f64)> = {
        let (canvas, cmds, throttle, timer_armed) = (
            canvas.clone(),
            cmds.clone(),
            throttle.clone(),
            timer_armed.clone(),
        );
        Rc::new(move |x, y| {
            let pos = canvas.map_to_remote(x, y);
            let action = throttle.borrow_mut().submit(Instant::now(), pos);
            match action {
                ThrottleAction::SendNow((x, y)) => send(&cmds, EngineCommand::MouseMove { x, y }),
                ThrottleAction::Defer(delay) => {
                    if !timer_armed.replace(true) {
                        let (cmds, throttle, timer_armed) =
                            (cmds.clone(), throttle.clone(), timer_armed.clone());
                        glib::timeout_add_local_once(delay, move || {
                            timer_armed.set(false);
                            if let Some((x, y)) = throttle.borrow_mut().flush(Instant::now()) {
                                send(&cmds, EngineCommand::MouseMove { x, y });
                            }
                        });
                    }
                }
                ThrottleAction::Nothing => {}
            }
        })
    };

    // Motion plus edge auto-scroll.
    let motion = gtk::EventControllerMotion::new();
    let auto = Rc::new(AutoScroll {
        dir: Cell::new((0, 0)),
        running: Cell::new(false),
        pointer: Cell::new((0.0, 0.0)),
    });
    {
        let (submit, canvas, auto) = (submit.clone(), canvas.clone(), auto.clone());
        motion.connect_motion(move |_, x, y| {
            submit(x, y);
            if canvas.mode() != ViewMode::Native {
                return;
            }
            let (h, v) = (canvas.widget().hadjustment(), canvas.widget().vadjustment());
            let (vx, vy) = (x - h.value(), y - v.value());
            auto.pointer.set((vx, vy));
            let dir = edge_scroll_direction(
                vx,
                vy,
                h.page_size(),
                v.page_size(),
                h.value() > h.lower(),
                h.value() + h.page_size() < h.upper() - 0.5,
                v.value() > v.lower(),
                v.value() + v.page_size() < v.upper() - 0.5,
            );
            auto.dir.set(dir);
            if dir != (0, 0) && !auto.running.replace(true) {
                let (auto, submit) = (auto.clone(), submit.clone());
                let area_w = canvas.area().downgrade();
                let scrolled_w = canvas.widget().downgrade();
                glib::timeout_add_local(MOVE_INTERVAL, move || {
                    let (dx, dy) = auto.dir.get();
                    let (Some(area), Some(scrolled)) = (area_w.upgrade(), scrolled_w.upgrade())
                    else {
                        auto.running.set(false);
                        return glib::ControlFlow::Break;
                    };
                    if (dx, dy) == (0, 0) || !area.is_realized() {
                        auto.running.set(false);
                        auto.dir.set((0, 0));
                        return glib::ControlFlow::Break;
                    }
                    let (h, v) = (scrolled.hadjustment(), scrolled.vadjustment());
                    let clamp = |a: &gtk::Adjustment, d: i32| {
                        let max = (a.upper() - a.page_size()).max(a.lower());
                        a.set_value((a.value() + f64::from(d) * EDGE_STEP).clamp(a.lower(), max));
                    };
                    clamp(&h, dx);
                    clamp(&v, dy);
                    let (vx, vy) = auto.pointer.get();
                    submit(vx + h.value(), vy + v.value());
                    glib::ControlFlow::Continue
                });
            }
        });
    }
    {
        let auto = auto.clone();
        motion.connect_leave(move |_| auto.dir.set((0, 0)));
    }
    area.add_controller(motion);

    // Raw button events (EventControllerLegacy): independent per-button press/release so
    // chords such as Left held + Right click keep their own order, and buttons 8/9
    // (X1/X2) are seen. Per-button GestureClick would end every button's gesture when any
    // one is released.
    let legacy = gtk::EventControllerLegacy::new();
    let down: Rc<RefCell<HashSet<u32>>> = Rc::default();
    {
        let (cmds, throttle, canvas, down) =
            (cmds.clone(), throttle.clone(), canvas.clone(), down.clone());
        legacy.connect_event(move |_, event| {
            let release_all = |down: &RefCell<HashSet<u32>>| {
                for b in down.borrow_mut().drain() {
                    if let Some(mb) = map_button(b) {
                        send(
                            &cmds,
                            EngineCommand::MouseButton {
                                button: mb,
                                pressed: false,
                            },
                        );
                    }
                }
            };
            match event.event_type() {
                gdk::EventType::ButtonPress | gdk::EventType::ButtonRelease => {
                    let pressed = event.event_type() == gdk::EventType::ButtonPress;
                    let Some(be) = event.downcast_ref::<gdk::ButtonEvent>() else {
                        return glib::Propagation::Proceed;
                    };
                    let button = be.button();
                    let Some(mb) = map_button(button) else {
                        return glib::Propagation::Proceed;
                    };
                    if !pressed && !down.borrow_mut().remove(&button) {
                        return glib::Propagation::Stop; // already released (grab broken)
                    }
                    if pressed {
                        canvas.area().grab_focus();
                        down.borrow_mut().insert(button);
                    }
                    if let Some((x, y)) = event.position()
                        && let Some((ax, ay)) = surface_to_widget(canvas.area(), x, y)
                    {
                        let pos = canvas.map_to_remote(ax, ay);
                        if let Some((px, py)) = throttle.borrow_mut().force(Instant::now(), pos) {
                            send(&cmds, EngineCommand::MouseMove { x: px, y: py });
                        }
                    }
                    send(
                        &cmds,
                        EngineCommand::MouseButton {
                            button: mb,
                            pressed,
                        },
                    );
                    glib::Propagation::Stop
                }
                // The pointer grab was lost: no release will follow.
                gdk::EventType::GrabBroken => {
                    release_all(&down);
                    glib::Propagation::Proceed
                }
                _ => glib::Propagation::Proceed,
            }
        });
    }
    area.add_controller(legacy);

    // Wheel: vertical and horizontal, 120 units per notch.
    let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
    let acc = RefCell::new(WheelAccumulator::default());
    scroll.connect_scroll(move |_, dx, dy| {
        for (vertical, units) in acc.borrow_mut().add(dx, dy) {
            send(&cmds, EngineCommand::Wheel { vertical, units });
        }
        glib::Propagation::Stop
    });
    area.add_controller(scroll);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctrl_alt_del_order() {
        let seq = ctrl_alt_del_sequence();
        let got: Vec<(u16, bool, bool)> = seq
            .iter()
            .map(|c| match c {
                EngineCommand::Key {
                    scancode,
                    extended,
                    pressed,
                } => (*scancode, *extended, *pressed),
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(
            got,
            vec![
                (0x1D, false, true),
                (0x38, false, true),
                (0x53, true, true),
                (0x53, true, false),
                (0x38, false, false),
                (0x1D, false, false),
            ]
        );
    }

    #[test]
    fn ctrl_alt_del_only_del_when_held() {
        let both = ctrl_alt_del_commands(true, true);
        assert_eq!(both.len(), 2);
        assert!(matches!(
            both[0],
            EngineCommand::Key {
                scancode: 0x53,
                extended: true,
                pressed: true
            }
        ));
        assert_eq!(ctrl_alt_del_commands(true, false).len(), 6);
        assert_eq!(ctrl_alt_del_commands(false, false).len(), 6);
    }

    #[test]
    fn release_mirrors_press() {
        let p = EngineCommand::Unicode {
            ch: 'x',
            pressed: true,
        };
        assert!(matches!(
            release_of(&p),
            Some(EngineCommand::Unicode {
                ch: 'x',
                pressed: false
            })
        ));
        let k = EngineCommand::Key {
            scancode: 5,
            extended: true,
            pressed: true,
        };
        assert!(matches!(
            release_of(&k),
            Some(EngineCommand::Key {
                scancode: 5,
                extended: true,
                pressed: false
            })
        ));
    }

    #[test]
    fn wheel_discrete_signs() {
        let mut w = WheelAccumulator::default();
        assert_eq!(w.add(0.0, -1.0), vec![(true, 120)]);
        assert_eq!(w.add(0.0, 1.0), vec![(true, -120)]);
        assert_eq!(w.add(1.0, 0.0), vec![(false, 120)]);
        assert_eq!(w.add(-2.0, 0.0), vec![(false, -240)]);
    }

    #[test]
    fn wheel_smooth_accumulates() {
        let mut w = WheelAccumulator::default();
        let mut total = 0i32;
        let mut events = 0;
        for _ in 0..25 {
            for (v, u) in w.add(0.0, -0.1) {
                assert!(v);
                total += i32::from(u);
                events += 1;
            }
        }
        // 25 * 0.1 notches = 2.5 notches: two whole events, half a notch left over.
        assert_eq!((total, events), (240, 2));
    }

    #[test]
    fn alt_equivalents() {
        fn seq(v: Vec<EngineCommand>) -> Vec<(u16, bool)> {
            v.into_iter()
                .map(|c| match c {
                    EngineCommand::Key {
                        scancode, pressed, ..
                    } => (scancode, pressed),
                    other => panic!("unexpected {other:?}"),
                })
                .collect()
        }
        assert_eq!(
            seq(alt_equivalent_commands(AltKey::PageUp, &[], false)),
            [(0x0F, true), (0x0F, false)]
        );
        assert_eq!(
            seq(alt_equivalent_commands(AltKey::PageDown, &[], false)),
            [(0x2A, true), (0x0F, true), (0x0F, false), (0x2A, false)]
        );
        // Shift already held: no synthetic Shift.
        assert_eq!(
            seq(alt_equivalent_commands(AltKey::PageDown, &[], true)),
            [(0x0F, true), (0x0F, false)]
        );
        assert_eq!(
            seq(alt_equivalent_commands(AltKey::Insert, &[], false)),
            [(0x01, true), (0x01, false)]
        );
        // Ctrl+Esc: Ctrl down, Alt up, Esc down and up, Ctrl up (never a lone Alt tap).
        let alt_up = [EngineCommand::Key {
            scancode: 0x38,
            extended: false,
            pressed: false,
        }];
        assert_eq!(
            seq(alt_equivalent_commands(AltKey::Home, &alt_up, false)),
            [
                (0x1D, true),
                (0x38, false),
                (0x01, true),
                (0x01, false),
                (0x1D, false)
            ]
        );
    }

    #[test]
    fn shortcuts() {
        let ca = gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK;
        // The X11 keycode set, whatever platform the tests run on.
        let ls = |kv, kc, st| local_shortcut_for(&rdspan_core::keymap::X11_HW_KEYS, kv, kc, st);
        assert_eq!(
            ls(gdk::Key::Pause, 127, ca),
            Some(LocalShortcut::ToggleFullscreen)
        );
        assert_eq!(
            ls(gdk::Key::Break, 0, ca),
            Some(LocalShortcut::ToggleFullscreen)
        );
        assert_eq!(ls(gdk::Key::End, 115, ca), Some(LocalShortcut::CtrlAltDel));
        // Microsoft: Ctrl+Alt+Plus = whole desktop, Ctrl+Alt+Minus = active window.
        assert_eq!(
            ls(gdk::Key::KP_Add, 86, ca),
            Some(LocalShortcut::ScreenshotDesktop)
        );
        assert_eq!(
            ls(gdk::Key::KP_Subtract, 82, ca),
            Some(LocalShortcut::ScreenshotWindow)
        );
        let alt = gdk::ModifierType::ALT_MASK;
        for (kv, kc, k) in [
            (gdk::Key::Page_Up, 112, AltKey::PageUp),
            (gdk::Key::Page_Down, 117, AltKey::PageDown),
            (gdk::Key::Insert, 118, AltKey::Insert),
            (gdk::Key::Home, 110, AltKey::Home),
        ] {
            assert_eq!(ls(kv, kc, alt), Some(LocalShortcut::AltEquivalent(k)));
            // Without Alt (or with Ctrl) the key goes to the remote untouched.
            assert_eq!(ls(kv, kc, gdk::ModifierType::empty()), None);
            assert_eq!(ls(kv, kc, ca), None);
        }
        assert_eq!(
            ls(gdk::Key::End, 115, gdk::ModifierType::CONTROL_MASK),
            None
        );
        assert_eq!(ls(gdk::Key::a, 38, ca), None);
    }

    #[test]
    fn local_shortcuts_with_windows_virtual_keys() {
        use rdspan_core::keymap::WIN32_HW_KEYS as W;
        let ca = gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK;
        let alt = gdk::ModifierType::ALT_MASK;
        let ls = |kv, kc, st| local_shortcut_for(&W, kv, kc, st);
        assert_eq!(ls(gdk::Key::End, 0x23, ca), Some(LocalShortcut::CtrlAltDel));
        // Ctrl+Pause arrives as VK_CANCEL (keyval Cancel).
        assert_eq!(
            ls(gdk::Key::Cancel, 0x03, ca),
            Some(LocalShortcut::ToggleFullscreen)
        );
        assert_eq!(
            ls(gdk::Key::Pause, 0x13, ca),
            Some(LocalShortcut::ToggleFullscreen)
        );
        assert_eq!(
            ls(gdk::Key::Page_Up, 0x21, alt),
            Some(LocalShortcut::AltEquivalent(AltKey::PageUp))
        );
        // The X11 codes are VK_F4 (115), VK_F1 (112), 'V' (86) and 'R' (82) on Windows: these
        // must not trigger shortcuts.
        assert_eq!(ls(gdk::Key::F4, 0x73, ca), None);
        assert_eq!(ls(gdk::Key::F1, 0x70, alt), None);
        assert_eq!(ls(gdk::Key::v, 0x56, ca), None);
        assert_eq!(ls(gdk::Key::r, 0x52, ca), None);
        assert_eq!(ls(gdk::Key::F16, 0x7F, ca), None);
    }

    #[test]
    fn buttons() {
        assert_eq!(map_button(8), Some(MouseButton::X1));
        assert_eq!(map_button(9), Some(MouseButton::X2));
        assert_eq!(map_button(4), None);
    }

    #[test]
    fn throttle_leading_and_trailing() {
        let mut t = MoveThrottle::new(Duration::from_millis(16));
        let t0 = Instant::now();
        assert_eq!(t.submit(t0, (1, 1)), ThrottleAction::SendNow((1, 1)));
        assert!(matches!(
            t.submit(t0 + Duration::from_millis(2), (2, 2)),
            ThrottleAction::Defer(_)
        ));
        assert!(matches!(
            t.submit(t0 + Duration::from_millis(4), (3, 3)),
            ThrottleAction::Defer(_)
        ));
        assert_eq!(t.flush(t0 + Duration::from_millis(16)), Some((3, 3)));
        assert_eq!(t.flush(t0 + Duration::from_millis(17)), None);
        assert_eq!(
            t.submit(t0 + Duration::from_millis(40), (3, 3)),
            ThrottleAction::Nothing
        );
        assert_eq!(
            t.force(t0 + Duration::from_millis(41), (9, 9)),
            Some((9, 9))
        );
    }

    #[test]
    fn edge_directions() {
        let d = |px, py| edge_scroll_direction(px, py, 800.0, 600.0, true, true, true, true);
        assert_eq!(d(0.0, 300.0), (-1, 0));
        assert_eq!(d(799.0, 300.0), (1, 0));
        assert_eq!(d(400.0, 0.5), (0, -1));
        assert_eq!(d(799.5, 599.5), (1, 1));
        assert_eq!(d(400.0, 300.0), (0, 0));
        assert_eq!(
            edge_scroll_direction(0.0, 0.0, 800.0, 600.0, false, true, false, true),
            (0, 0)
        );
    }

    #[test]
    fn unicode_fallback() {
        // Keycode 1 has no scancode in the table; a printable keyval becomes Unicode.
        match key_command(gdk::Key::eacute, 1, true) {
            Some(EngineCommand::Unicode { ch, pressed }) => {
                assert_eq!((ch, pressed), ('\u{e9}', true))
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(key_command(gdk::Key::Shift_L, 1, true).is_none());
    }
}
