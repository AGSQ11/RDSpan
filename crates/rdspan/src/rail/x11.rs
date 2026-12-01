//! Window placement on X11.
//!
//! GTK4 has no API to position a toplevel. On X11 this module reaches the X server through
//! the Xlib connection GDK already holds: symbols are resolved at run time with `dlsym`
//! (no link-time dependency on X11), and everything degrades to a no-op on Wayland where
//! clients cannot place their windows at all.

use std::ffi::{CString, c_int, c_uint, c_ulong, c_void};

use gtk4 as gtk;
use gtk4::glib::translate::ToGlibPtr;
use gtk4::prelude::*;

type GetXid = unsafe extern "C" fn(*mut gtk::gdk::ffi::GdkSurface) -> c_ulong;
type GetXDisplay = unsafe extern "C" fn(*mut gtk::gdk::ffi::GdkDisplay) -> *mut c_void;
type MoveResize = unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_int, c_uint, c_uint) -> c_int;
type Move = unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_int) -> c_int;
type Raise = unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int;
type Flush = unsafe extern "C" fn(*mut c_void) -> c_int;
type DefaultRoot = unsafe extern "C" fn(*mut c_void) -> c_ulong;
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

fn sym(name: &str) -> Option<*mut c_void> {
    let c = CString::new(name).ok()?;
    // SAFETY: `dlsym` with RTLD_DEFAULT and a valid NUL-terminated name only looks up a
    // symbol in the already loaded libraries.
    let p = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c.as_ptr()) };
    (!p.is_null()).then_some(p)
}

/// X11 connection and window id of a realized GTK window.
struct Target {
    display: *mut c_void,
    xid: c_ulong,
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
        let display = WidgetExt::display(window);
        let dpy = get_dpy(display.to_glib_none().0);
        let xid = get_xid(surface.to_glib_none().0);
        (!dpy.is_null() && xid != 0).then_some(Target { display: dpy, xid })
    }
}

/// Whether `window` lives on an X11 display and can be placed.
pub fn available(window: &gtk::Window) -> bool {
    target(window).is_some()
}

fn flush(dpy: *mut c_void) {
    if let Some(f) = sym("XFlush") {
        // SAFETY: `XFlush(Display*)` on GDK's live display.
        unsafe { std::mem::transmute::<*mut c_void, Flush>(f)(dpy) };
    }
}

/// Move (and when `size` is given, resize) the X window. `false` when not on X11.
pub fn move_resize(window: &gtk::Window, x: i32, y: i32, size: Option<(u32, u32)>) -> bool {
    let Some(t) = target(window) else {
        return false;
    };
    let ok = match size {
        Some((w, h)) => sym("XMoveResizeWindow").map(|f| {
            // SAFETY: `XMoveResizeWindow(Display*, Window, int, int, uint, uint)`.
            unsafe {
                std::mem::transmute::<*mut c_void, MoveResize>(f)(
                    t.display,
                    t.xid,
                    x,
                    y,
                    w.max(1),
                    h.max(1),
                )
            }
        }),
        None => sym("XMoveWindow").map(|f| {
            // SAFETY: `XMoveWindow(Display*, Window, int, int)`.
            unsafe { std::mem::transmute::<*mut c_void, Move>(f)(t.display, t.xid, x, y) }
        }),
    };
    flush(t.display);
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
    // SAFETY: `XRaiseWindow(Display*, Window)`.
    unsafe { std::mem::transmute::<*mut c_void, Raise>(f)(t.display, t.xid) };
    flush(t.display);
    true
}

/// Top-left corner of the window's drawable area in root (screen) coordinates.
pub fn position(window: &gtk::Window) -> Option<(i32, i32)> {
    let t = target(window)?;
    let root = sym("XDefaultRootWindow")?;
    let translate = sym("XTranslateCoordinates")?;
    // SAFETY: `XDefaultRootWindow(Display*)` and `XTranslateCoordinates(Display*, Window,
    // Window, int, int, int*, int*, Window*)` with valid out pointers on the stack.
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
        (ok != 0).then_some((x, y))
    }
}
