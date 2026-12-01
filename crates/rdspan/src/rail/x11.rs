//! Window placement on X11.
//!
//! GTK4 has no API to position a toplevel. On X11 this module reaches the X server through
//! the Xlib connection GDK already holds: symbols are resolved at run time with `dlsym`
//! (no link-time dependency on X11), and everything degrades to a no-op on Wayland where
//! clients cannot place their windows at all.
//!
//! Safety measures: every request is wrapped in GDK's error trap (a `BadValue` or
//! `BadWindow` is swallowed instead of aborting the process), sizes are clamped to the
//! protocol limits, and coordinates cross the boundary in device pixels (logical pixels
//! times the surface scale factor).

use std::ffi::{CString, c_int, c_uint, c_ulong, c_void};

use gtk4 as gtk;
use gtk4::glib::translate::ToGlibPtr;
use gtk4::prelude::*;

type GetXid = unsafe extern "C" fn(*mut gtk::gdk::ffi::GdkSurface) -> c_ulong;
type GetXDisplay = unsafe extern "C" fn(*mut gtk::gdk::ffi::GdkDisplay) -> *mut c_void;
type TrapPush = unsafe extern "C" fn(*mut gtk::gdk::ffi::GdkDisplay);
type MoveResize = unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_int, c_uint, c_uint) -> c_int;
type Move = unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_int) -> c_int;
type Raise = unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int;
type Flush = unsafe extern "C" fn(*mut c_void) -> c_int;
type DefaultRoot = unsafe extern "C" fn(*mut c_void) -> c_ulong;
type InternAtom = unsafe extern "C" fn(*mut c_void, *const std::ffi::c_char, c_int) -> c_ulong;
type ChangeProperty = unsafe extern "C" fn(
    *mut c_void,
    c_ulong,
    c_ulong,
    c_ulong,
    c_int,
    c_int,
    *const u8,
    c_int,
) -> c_int;
type Translate = unsafe extern "C" fn(
    *mut c_void,
    c_ulong,
    c_ulong,
    c_int,
    c_int,
    *mut c_int,
    *mut c_int,
    *mut c_ulong,
) -> c_int;

/// Largest window dimension the X protocol accepts (16-bit signed, positive part).
const MAX_DIM: i32 = 32767;

/// Kind of window hint set before the window is mapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowKind {
    /// Ordinary window.
    Normal,
    /// Menu, drop-down or similar popup (`_NET_WM_WINDOW_TYPE_POPUP_MENU`).
    PopupMenu,
    /// Tooltip (`_NET_WM_WINDOW_TYPE_TOOLTIP`).
    Tooltip,
    /// Tool window / secondary (`_NET_WM_WINDOW_TYPE_UTILITY`).
    Utility,
}

fn sym(name: &str) -> Option<*mut c_void> {
    let c = CString::new(name).ok()?;
    // SAFETY: `dlsym` with RTLD_DEFAULT and a valid NUL-terminated name only looks up a
    // symbol in the already loaded libraries.
    let p = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c.as_ptr()) };
    (!p.is_null()).then_some(p)
}

/// X11 connection and window id of a realized GTK window.
struct Target {
    gdk_display: gtk::gdk::Display,
    display: *mut c_void,
    xid: c_ulong,
    scale: i32,
}

fn target(window: &gtk::Window) -> Option<Target> {
    let surface = window.surface()?;
    if !surface.type_().name().starts_with("GdkX11") {
        return None;
    }
    let get_xid = sym("gdk_x11_surface_get_xid")?;
    let get_dpy = sym("gdk_x11_display_get_xdisplay")?;
    // SAFETY: both symbols have exactly these C signatures in libgtk-4 (X11 backend), and
    // the pointers passed are the live GObject instances of the surface and display.
    unsafe {
        let get_xid: GetXid = std::mem::transmute::<*mut c_void, GetXid>(get_xid);
        let get_dpy: GetXDisplay = std::mem::transmute::<*mut c_void, GetXDisplay>(get_dpy);
        let gdk_display = WidgetExt::display(window);
        let dpy = get_dpy(gdk_display.to_glib_none().0);
        let xid = get_xid(surface.to_glib_none().0);
        (!dpy.is_null() && xid != 0).then_some(Target {
            gdk_display,
            display: dpy,
            xid,
            scale: surface.scale_factor().max(1),
        })
    }
}

impl Target {
    /// Run `f` with GDK's X error trap installed; X errors are ignored.
    fn trapped<R>(&self, f: impl FnOnce() -> R) -> R {
        let push = sym("gdk_x11_display_error_trap_push");
        let pop = sym("gdk_x11_display_error_trap_pop_ignored");
        // SAFETY: `gdk_x11_display_error_trap_push/pop_ignored(GdkDisplay*)` are balanced
        // around `f` on the live display.
        unsafe {
            if let Some(p) = push {
                std::mem::transmute::<*mut c_void, TrapPush>(p)(self.gdk_display.to_glib_none().0);
            }
            let r = f();
            if let Some(p) = pop {
                std::mem::transmute::<*mut c_void, TrapPush>(p)(self.gdk_display.to_glib_none().0);
            }
            r
        }
    }

    fn flush(&self) {
        if let Some(f) = sym("XFlush") {
            // SAFETY: `XFlush(Display*)` on GDK's live display.
            unsafe { std::mem::transmute::<*mut c_void, Flush>(f)(self.display) };
        }
    }

    fn atom(&self, name: &str) -> Option<c_ulong> {
        let f = sym("XInternAtom")?;
        let c = CString::new(name).ok()?;
        // SAFETY: `XInternAtom(Display*, const char*, Bool)` with a NUL-terminated name.
        let a = unsafe {
            std::mem::transmute::<*mut c_void, InternAtom>(f)(self.display, c.as_ptr(), 0)
        };
        (a != 0).then_some(a)
    }

    /// Set a 32-bit ATOM-array property (`XA_ATOM` = 4).
    fn set_atoms(&self, property: &str, values: &[&str]) {
        let (Some(f), Some(prop)) = (sym("XChangeProperty"), self.atom(property)) else {
            return;
        };
        let atoms: Vec<c_ulong> = values.iter().filter_map(|v| self.atom(v)).collect();
        if atoms.is_empty() {
            return;
        }
        // SAFETY: format 32 data is an array of C `long` (`c_ulong` here), `atoms` outlives
        // the call and its length is passed in elements.
        unsafe {
            std::mem::transmute::<*mut c_void, ChangeProperty>(f)(
                self.display,
                self.xid,
                prop,
                4,
                32,
                0,
                atoms.as_ptr().cast::<u8>(),
                atoms.len() as c_int,
            );
        }
    }
}

/// Whether `window` lives on an X11 display and can be placed.
pub fn available(window: &gtk::Window) -> bool {
    target(window).is_some()
}

/// Set window type and taskbar hints. Must run after realize and before map (the window
/// manager reads them when the window appears). `skip_taskbar` also skips the pager.
pub fn set_hints(window: &gtk::Window, kind: WindowKind, skip_taskbar: bool) {
    let Some(t) = target(window) else {
        return;
    };
    t.trapped(|| {
        let ty = match kind {
            WindowKind::Normal => None,
            WindowKind::PopupMenu => Some("_NET_WM_WINDOW_TYPE_POPUP_MENU"),
            WindowKind::Tooltip => Some("_NET_WM_WINDOW_TYPE_TOOLTIP"),
            WindowKind::Utility => Some("_NET_WM_WINDOW_TYPE_UTILITY"),
        };
        if let Some(ty) = ty {
            t.set_atoms("_NET_WM_WINDOW_TYPE", &[ty]);
        }
        if skip_taskbar {
            t.set_atoms(
                "_NET_WM_STATE",
                &["_NET_WM_STATE_SKIP_TASKBAR", "_NET_WM_STATE_SKIP_PAGER"],
            );
        }
        t.flush();
    });
}

/// Move (and when `size` is given, resize) the X window; logical pixels. `false` when not
/// on X11.
pub fn move_resize(window: &gtk::Window, x: i32, y: i32, size: Option<(u32, u32)>) -> bool {
    let Some(t) = target(window) else {
        return false;
    };
    let s = t.scale;
    let (dx, dy) = (x.saturating_mul(s), y.saturating_mul(s));
    let ok = t.trapped(|| match size {
        Some((w, h)) => sym("XMoveResizeWindow").map(|f| {
            let cl = |v: u32| {
                (i32::try_from(v).unwrap_or(MAX_DIM).saturating_mul(s)).clamp(1, MAX_DIM) as c_uint
            };
            // SAFETY: `XMoveResizeWindow(Display*, Window, int, int, uint, uint)`.
            unsafe {
                std::mem::transmute::<*mut c_void, MoveResize>(f)(
                    t.display,
                    t.xid,
                    dx,
                    dy,
                    cl(w),
                    cl(h),
                )
            }
        }),
        None => sym("XMoveWindow").map(|f| {
            // SAFETY: `XMoveWindow(Display*, Window, int, int)`.
            unsafe { std::mem::transmute::<*mut c_void, Move>(f)(t.display, t.xid, dx, dy) }
        }),
    });
    t.flush();
    ok.is_some()
}

/// Raise the window without giving it focus.
pub fn raise(window: &gtk::Window) -> bool {
    let Some(t) = target(window) else {
        return false;
    };
    let Some(f) = sym("XRaiseWindow") else {
        return false;
    };
    t.trapped(|| {
        // SAFETY: `XRaiseWindow(Display*, Window)`.
        unsafe { std::mem::transmute::<*mut c_void, Raise>(f)(t.display, t.xid) };
    });
    t.flush();
    true
}

/// Top-left corner of the window's drawable area in root (screen) coordinates, in logical
/// pixels.
pub fn position(window: &gtk::Window) -> Option<(i32, i32)> {
    let t = target(window)?;
    let root = sym("XDefaultRootWindow")?;
    let translate = sym("XTranslateCoordinates")?;
    let (ok, x, y) = t.trapped(|| {
        // SAFETY: `XDefaultRootWindow(Display*)` and `XTranslateCoordinates(Display*,
        // Window, Window, int, int, int*, int*, Window*)` with valid out pointers on the
        // stack.
        unsafe {
            let root: DefaultRoot = std::mem::transmute::<*mut c_void, DefaultRoot>(root);
            let translate: Translate = std::mem::transmute::<*mut c_void, Translate>(translate);
            let (mut x, mut y, mut child) = (0 as c_int, 0 as c_int, 0 as c_ulong);
            let ok = translate(
                t.display,
                t.xid,
                root(t.display),
                0,
                0,
                &mut x,
                &mut y,
                &mut child,
            );
            (ok, x, y)
        }
    });
    (ok != 0).then_some((x / t.scale, y / t.scale))
}
