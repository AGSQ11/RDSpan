//! Remote desktop canvas: framebuffer, view transform and drawing.
//!
//! The framebuffer is a persistent cairo `Rgb24` image surface (BGRX), updated in
//! place by [`apply_update`]. Painting wraps no data per frame: the draw function
//! sets the surface as the source with the view transform applied.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk4 as gtk;
use gtk4::cairo;
use gtk4::gdk;
use gtk4::prelude::*;
use rdspan_core::engine::{FrameUpdate, PointerEvent};

use super::monitors::{Rect, clamp_view};

/// Zoom levels offered by the zoom menu, in percent.
pub const ZOOM_LEVELS: [u32; 8] = [100, 125, 150, 175, 200, 250, 300, 400];

/// How the remote desktop is fitted to the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    /// 1:1 (times zoom), scrollbars when the window is smaller.
    Native,
    /// Scale to fit, preserving aspect ratio, letterboxed.
    Smart,
}

/// Parameters of the view transform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewParams {
    /// Fit mode.
    pub mode: ViewMode,
    /// Zoom in percent (Native mode only).
    pub zoom_percent: u32,
    /// Widget scale factor (1 on standard displays, 2 on HiDPI).
    pub device_scale: i32,
}

/// Mapping from remote pixels to widget (logical) coordinates:
/// `widget = off + remote * scale`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Transform {
    /// Logical widget units per remote pixel.
    pub scale: f64,
    /// Horizontal offset in logical units.
    pub off_x: f64,
    /// Vertical offset in logical units.
    pub off_y: f64,
}

/// Size in logical units of the widget content for Native mode.
pub fn content_size(p: &ViewParams, desk_w: u32, desk_h: u32) -> (i32, i32) {
    let s = f64::from(p.zoom_percent) / 100.0 / f64::from(p.device_scale.max(1));
    (
        (f64::from(desk_w) * s).ceil().max(1.0) as i32,
        (f64::from(desk_h) * s).ceil().max(1.0) as i32,
    )
}

/// Compute the transform for a widget of `widget_w` x `widget_h` logical units.
pub fn compute_transform(
    p: &ViewParams,
    widget_w: f64,
    widget_h: f64,
    desk_w: u32,
    desk_h: u32,
) -> Transform {
    let sf = f64::from(p.device_scale.max(1));
    let (dw, dh) = (f64::from(desk_w.max(1)), f64::from(desk_h.max(1)));
    let scale = match p.mode {
        ViewMode::Native => f64::from(p.zoom_percent) / 100.0 / sf,
        ViewMode::Smart => (widget_w / dw).min(widget_h / dh).max(0.0),
    };
    // Centre, snapped down to a whole device pixel so 1:1 stays sharp.
    let snap = |free: f64| ((free.max(0.0) / 2.0) * sf).floor() / sf;
    Transform {
        scale,
        off_x: snap(widget_w - dw * scale),
        off_y: snap(widget_h - dh * scale),
    }
}

/// The part of `view` (desktop coordinates) visible when the scrolled window shows the
/// widget region starting at `scroll` (logical units) with size `page`.
pub fn visible_rect(t: &Transform, scroll: (f64, f64), page: (f64, f64), view: Rect) -> Rect {
    if t.scale <= 0.0 || page.0 <= 0.0 || page.1 <= 0.0 {
        return view;
    }
    let conv = |lo: f64, size: f64, off: f64, origin: i32, len: u32| -> (i32, u32) {
        let a = ((lo - off) / t.scale).floor().max(0.0).min(f64::from(len));
        let b = ((lo + size - off) / t.scale)
            .ceil()
            .max(a)
            .min(f64::from(len));
        (origin + a as i32, (b - a) as u32)
    };
    let (x, w) = conv(scroll.0, page.0, t.off_x, view.x, view.w);
    let (y, h) = conv(scroll.1, page.1, t.off_y, view.y, view.h);
    Rect { x, y, w, h }
}

/// Map widget coordinates to remote desktop pixels, clamped to the desktop.
/// This is the single mapping used for every view mode.
#[cfg(test)]
pub fn widget_to_remote(t: &Transform, x: f64, y: f64, desk_w: u32, desk_h: u32) -> (u16, u16) {
    let conv = |v: f64, off: f64, max: u32| -> u16 {
        if t.scale <= 0.0 {
            return 0;
        }
        let r = ((v - off) / t.scale).floor();
        let hi = f64::from(max.saturating_sub(1));
        r.clamp(0.0, hi) as u16
    };
    (conv(x, t.off_x, desk_w), conv(y, t.off_y, desk_h))
}

/// Like `widget_to_remote` for a window that shows only `view` of the desktop `desk`:
/// the result is in desktop coordinates, clamped to the whole desktop (not the view), so a
/// drag that started in this window keeps reporting positions beyond its edge.
pub fn widget_to_remote_in_view(
    t: &Transform,
    x: f64,
    y: f64,
    view: Rect,
    desk: (u32, u32),
) -> (u16, u16) {
    let conv = |v: f64, off: f64, origin: i32, max: u32| -> u16 {
        if t.scale <= 0.0 {
            return origin.clamp(0, i32::from(u16::MAX)) as u16;
        }
        let r = ((v - off) / t.scale).floor() + f64::from(origin);
        r.clamp(
            0.0,
            f64::from(max.saturating_sub(1)).min(f64::from(u16::MAX)),
        ) as u16
    };
    (
        conv(x, t.off_x, view.x, desk.0),
        conv(y, t.off_y, view.y, desk.1),
    )
}

/// Whether two rectangles share at least one pixel.
pub fn rects_intersect(a: Rect, b: Rect) -> bool {
    let (ax1, ay1) = (
        i64::from(a.x) + i64::from(a.w),
        i64::from(a.y) + i64::from(a.h),
    );
    let (bx1, by1) = (
        i64::from(b.x) + i64::from(b.w),
        i64::from(b.y) + i64::from(b.h),
    );
    a.w > 0
        && b.w > 0
        && a.h > 0
        && b.h > 0
        && i64::from(a.x) < bx1
        && i64::from(b.x) < ax1
        && i64::from(a.y) < by1
        && i64::from(b.y) < ay1
}

/// Size of the dynamic resolution request for a viewport (logical units):
/// device pixels divided by zoom, width forced even, clamped to 200..=8192.
pub fn dynamic_resize_request(
    viewport_w: f64,
    viewport_h: f64,
    zoom_percent: u32,
    device_scale: i32,
) -> (u16, u16) {
    let k = f64::from(device_scale.max(1)) * 100.0 / f64::from(zoom_percent.max(1));
    let w = ((viewport_w * k).floor() as i64).clamp(200, 8192) as u16;
    let h = ((viewport_h * k).floor() as i64).clamp(200, 8192) as u16;
    (w & !1, h)
}

/// Why a frame update was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    /// Rectangle lies outside the desktop.
    OutOfBounds,
    /// Pixel payload shorter than the rectangle needs.
    ShortPayload,
    /// Destination buffer too small for the desktop.
    ShortBuffer,
}

/// Copy the rows of `f` into a BGRX framebuffer `buf` with row pitch `stride`.
pub fn apply_update(
    buf: &mut [u8],
    stride: usize,
    desk_w: u32,
    desk_h: u32,
    f: &FrameUpdate,
) -> Result<(), FrameError> {
    let (x, y, w, h) = (
        usize::from(f.x),
        usize::from(f.y),
        usize::from(f.width),
        usize::from(f.height),
    );
    if x + w > desk_w as usize || y + h > desk_h as usize {
        return Err(FrameError::OutOfBounds);
    }
    if w == 0 || h == 0 {
        return Ok(());
    }
    let row_bytes = w * 4;
    if f.stride < row_bytes || f.pixels.len() < (h - 1) * f.stride + row_bytes {
        return Err(FrameError::ShortPayload);
    }
    if buf.len() < (y + h - 1) * stride + (x + w) * 4 {
        return Err(FrameError::ShortBuffer);
    }
    for row in 0..h {
        let src = &f.pixels[row * f.stride..row * f.stride + row_bytes];
        let dst = (y + row) * stride + x * 4;
        buf[dst..dst + row_bytes].copy_from_slice(src);
    }
    Ok(())
}

/// The remote framebuffer, shared by every window of a session.
struct Fb {
    surface: cairo::ImageSurface,
    desk_w: u32,
    desk_h: u32,
}

struct State {
    fb: Rc<RefCell<Fb>>,
    /// Part of the desktop this canvas shows; `None` shows all of it.
    view: Option<Rect>,
    mode: ViewMode,
    zoom: u32,
}

impl State {
    /// The rect of the framebuffer being shown (clamped to the desktop).
    fn view_rect(&self) -> Rect {
        let fb = self.fb.borrow();
        let full = Rect {
            x: 0,
            y: 0,
            w: fb.desk_w,
            h: fb.desk_h,
        };
        self.view
            .map_or(full, |v| clamp_view(v, (fb.desk_w, fb.desk_h)))
    }
}

/// The drawing widget inside a scrolled window.
#[derive(Clone)]
pub struct Canvas {
    scrolled: gtk::ScrolledWindow,
    area: gtk::DrawingArea,
    state: Rc<RefCell<State>>,
    drawn: Rc<Cell<u64>>,
}

fn new_surface(w: u32, h: u32) -> cairo::ImageSurface {
    let w = w.clamp(1, 16384) as i32;
    let h = h.clamp(1, 16384) as i32;
    cairo::ImageSurface::create(cairo::Format::Rgb24, w, h).unwrap_or_else(|e| {
        tracing::error!(?e, w, h, "cannot allocate framebuffer, using 1x1");
        // A 1x1 surface cannot realistically fail; if it does the process is out of memory.
        cairo::ImageSurface::create(cairo::Format::Rgb24, 1, 1).expect("1x1 cairo surface")
    })
}

impl Canvas {
    /// Create a canvas for a desktop of the given size.
    pub fn new(desk_w: u32, desk_h: u32, smart: bool) -> Canvas {
        let fb = Rc::new(RefCell::new(Fb {
            surface: new_surface(desk_w, desk_h),
            desk_w,
            desk_h,
        }));
        Canvas::build(fb, None, smart)
    }

    /// A canvas for another window of the same session: it shares the framebuffer of
    /// `self` and paints only `view` (1:1, no smart sizing).
    pub fn new_sibling(&self, view: Rect) -> Canvas {
        let fb = self.state.borrow().fb.clone();
        Canvas::build(fb, Some(view), false)
    }

    fn build(fb: Rc<RefCell<Fb>>, view: Option<Rect>, smart: bool) -> Canvas {
        let area = gtk::DrawingArea::new();
        area.set_focusable(true);
        area.set_hexpand(true);
        area.set_vexpand(true);
        let scrolled = gtk::ScrolledWindow::new();
        scrolled.set_overlay_scrolling(false);
        scrolled.set_child(Some(&area));
        let state = Rc::new(RefCell::new(State {
            fb,
            view,
            mode: if smart {
                ViewMode::Smart
            } else {
                ViewMode::Native
            },
            zoom: 100,
        }));
        let canvas = Canvas {
            scrolled,
            area,
            state,
            drawn: Rc::new(Cell::new(0)),
        };
        canvas.install_draw();
        canvas.apply_mode();
        let c = canvas.clone();
        canvas
            .area
            .connect_notify_local(Some("scale-factor"), move |_, _| c.apply_mode());
        canvas
    }

    fn install_draw(&self) {
        let state = self.state.clone();
        let drawn = self.drawn.clone();
        self.area.set_draw_func(move |area, cr, w, h| {
            drawn.set(drawn.get() + 1);
            let st = state.borrow();
            cr.set_source_rgb(0.0, 0.0, 0.0);
            let _ = cr.paint();
            let p = ViewParams {
                mode: st.mode,
                zoom_percent: st.zoom,
                device_scale: area.scale_factor(),
            };
            let v = st.view_rect();
            let t = compute_transform(&p, f64::from(w), f64::from(h), v.w, v.h);
            let _ = cr.save();
            cr.translate(t.off_x, t.off_y);
            cr.scale(t.scale, t.scale);
            let fb = st.fb.borrow();
            if cr
                .set_source_surface(&fb.surface, -f64::from(v.x), -f64::from(v.y))
                .is_ok()
            {
                let src = cr.source();
                src.set_extend(cairo::Extend::Pad);
                src.set_filter(if (t.scale - 1.0).abs() < 1e-9 {
                    cairo::Filter::Nearest
                } else {
                    cairo::Filter::Good
                });
                cr.rectangle(0.0, 0.0, f64::from(v.w), f64::from(v.h));
                let _ = cr.fill();
            }
            let _ = cr.restore();
        });
    }

    /// Re-apply scrollbar policy and content size after a mode, zoom, size or scale change.
    pub fn apply_mode(&self) {
        // Take what is needed and release the borrow before touching widgets: the
        // setters can re-enter (notify handlers, draw) and borrow the state again.
        let (mode, zoom, dw, dh) = {
            let st = self.state.borrow();
            let v = st.view_rect();
            (st.mode, st.zoom, v.w, v.h)
        };
        match mode {
            ViewMode::Smart => {
                self.scrolled
                    .set_policy(gtk::PolicyType::Never, gtk::PolicyType::Never);
                self.area.set_content_width(0);
                self.area.set_content_height(0);
            }
            ViewMode::Native => {
                self.scrolled
                    .set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
                let p = ViewParams {
                    mode,
                    zoom_percent: zoom,
                    device_scale: self.area.scale_factor(),
                };
                let (w, h) = content_size(&p, dw, dh);
                self.area.set_content_width(w);
                self.area.set_content_height(h);
            }
        }
        self.area.queue_draw();
    }

    /// The widget to put in the window (scrolled window around the canvas).
    pub fn widget(&self) -> &gtk::ScrolledWindow {
        &self.scrolled
    }

    /// The drawing area (target of input controllers).
    pub fn area(&self) -> &gtk::DrawingArea {
        &self.area
    }

    /// Current view mode.
    pub fn mode(&self) -> ViewMode {
        self.state.borrow().mode
    }

    /// Current zoom in percent.
    pub fn zoom(&self) -> u32 {
        self.state.borrow().zoom
    }

    /// Set the zoom (Native mode) and relayout.
    pub fn set_zoom(&self, percent: u32) {
        self.state.borrow_mut().zoom = percent.clamp(25, 800);
        self.apply_mode();
    }

    /// Remote desktop size in pixels.
    pub fn desktop_size(&self) -> (u32, u32) {
        let st = self.state.borrow();
        let fb = st.fb.borrow();
        (fb.desk_w, fb.desk_h)
    }

    /// Show only `view` of the desktop (`None`: all of it) and relayout.
    pub fn set_view(&self, view: Option<Rect>) {
        self.state.borrow_mut().view = view;
        self.apply_mode();
    }

    /// Queue a redraw (another window changed the shared framebuffer).
    pub fn invalidate(&self) {
        self.area.queue_draw();
    }

    /// Paint the whole framebuffer black.
    pub fn clear(&self) {
        {
            let st = self.state.borrow();
            let fb = st.fb.borrow();
            if let Ok(cr) = cairo::Context::new(&fb.surface) {
                cr.set_source_rgb(0.0, 0.0, 0.0);
                let _ = cr.paint();
            }
        }
        self.area.queue_draw();
    }

    /// Number of draw callbacks executed so far (used by rdspan-session-demo).
    #[allow(dead_code)]
    pub fn frames_drawn(&self) -> u64 {
        self.drawn.get()
    }

    /// Size of the scrolled window in logical units, scrollbars included, so that
    /// scrollbars appearing for a too large desktop do not shrink dynamic requests.
    pub fn viewport_size(&self) -> (f64, f64) {
        (
            f64::from(self.scrolled.width()),
            f64::from(self.scrolled.height()),
        )
    }

    /// Run `f` when the viewport size or the scale factor changes.
    pub fn connect_viewport_changed(&self, f: impl Fn() + 'static) {
        let f = Rc::new(f);
        for adj in [self.scrolled.hadjustment(), self.scrolled.vadjustment()] {
            let f = f.clone();
            adj.connect_changed(move |_| f());
        }
        let f2 = f.clone();
        self.area
            .connect_notify_local(Some("scale-factor"), move |_, _| f2());
    }

    /// The picture to copy for a screenshot as `(width, height, RGBA)`: the whole desktop,
    /// or the part currently visible in the window.
    pub fn snapshot(&self, kind: super::screenshot::Kind) -> Option<(u32, u32, Vec<u8>)> {
        let st = self.state.borrow();
        let v = st.view_rect();
        let (dw, dh) = {
            let fb = st.fb.borrow();
            (fb.desk_w, fb.desk_h)
        };
        let rect = match kind {
            super::screenshot::Kind::Desktop => Rect {
                x: 0,
                y: 0,
                w: dw,
                h: dh,
            },
            super::screenshot::Kind::Viewport => {
                let p = ViewParams {
                    mode: st.mode,
                    zoom_percent: st.zoom,
                    device_scale: self.area.scale_factor(),
                };
                let t = compute_transform(
                    &p,
                    f64::from(self.area.width()),
                    f64::from(self.area.height()),
                    v.w,
                    v.h,
                );
                let (h, vt) = (self.scrolled.hadjustment(), self.scrolled.vadjustment());
                visible_rect(
                    &t,
                    (h.value(), vt.value()),
                    (h.page_size(), vt.page_size()),
                    v,
                )
            }
        };
        let mut fb = st.fb.borrow_mut();
        let stride = fb.surface.stride() as usize;
        let data = fb.surface.data().ok()?;
        super::screenshot::crop_to_rgba(&data, stride, (dw, dh), rect)
    }

    /// Map widget coordinates (as delivered to controllers on the area) to remote pixels.
    pub fn map_to_remote(&self, x: f64, y: f64) -> (u16, u16) {
        let st = self.state.borrow();
        let p = ViewParams {
            mode: st.mode,
            zoom_percent: st.zoom,
            device_scale: self.area.scale_factor(),
        };
        let v = st.view_rect();
        let t = compute_transform(
            &p,
            f64::from(self.area.width()),
            f64::from(self.area.height()),
            v.w,
            v.h,
        );
        widget_to_remote_in_view(&t, x, y, v, (st.fb.borrow().desk_w, st.fb.borrow().desk_h))
    }

    /// Copy a dirty rectangle into the framebuffer and queue a redraw.
    pub fn apply_frame(&self, f: &FrameUpdate) -> Option<Rect> {
        let st = self.state.borrow();
        let mut fb = st.fb.borrow_mut();
        let (dw, dh) = (fb.desk_w, fb.desk_h);
        let stride = fb.surface.stride() as usize;
        let result = match fb.surface.data() {
            Ok(mut data) => apply_update(&mut data, stride, dw, dh, f),
            Err(e) => {
                tracing::warn!(?e, "framebuffer busy, dropping update");
                return None;
            }
        };
        drop(fb);
        drop(st);
        match result {
            Ok(()) => {
                let r = Rect {
                    x: i32::from(f.x),
                    y: i32::from(f.y),
                    w: u32::from(f.width),
                    h: u32::from(f.height),
                };
                if self.shows(r) {
                    self.area.queue_draw();
                }
                Some(r)
            }
            Err(e) => {
                tracing::warn!(?e, ?f, "ignoring invalid frame update");
                None
            }
        }
    }

    /// Whether `r` (desktop coordinates) intersects the part of the desktop this canvas shows.
    pub fn shows(&self, r: Rect) -> bool {
        let v = self.state.borrow().view_rect();
        rects_intersect(v, r)
    }

    /// Reallocate the framebuffer (black) for a new desktop size.
    pub fn resize_desktop(&self, w: u32, h: u32) {
        {
            let st = self.state.borrow();
            let mut fb = st.fb.borrow_mut();
            if fb.desk_w == w && fb.desk_h == h {
                return;
            }
            fb.surface = new_surface(w, h);
            fb.desk_w = w.max(1);
            fb.desk_h = h.max(1);
        }
        self.apply_mode();
    }

    /// Apply a remote pointer change to the local cursor over the canvas.
    pub fn set_pointer(&self, ev: &PointerEvent) {
        match ev {
            PointerEvent::Default => self.area.set_cursor(None),
            PointerEvent::Hidden => self.area.set_cursor_from_name(Some("none")),
            PointerEvent::Position { x, y } => {
                tracing::debug!(x, y, "server pointer position ignored")
            }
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
                let bytes = gtk::glib::Bytes::from(&rgba[..w * h * 4]);
                let tex = gdk::MemoryTexture::new(
                    i32::from(*width),
                    i32::from(*height),
                    gdk::MemoryFormat::R8g8b8a8,
                    &bytes,
                    w * 4,
                );
                // The hotspot must lie inside the texture.
                let hx = i32::from(*hotspot_x).min(i32::from(*width) - 1);
                let hy = i32::from(*hotspot_y).min(i32::from(*height) - 1);
                let cursor = gdk::Cursor::from_texture(
                    &tex,
                    hx,
                    hy,
                    gdk::Cursor::from_name("default", None).as_ref(),
                );
                self.area.set_cursor(Some(&cursor));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(mode: ViewMode, zoom: u32, sf: i32) -> ViewParams {
        ViewParams {
            mode,
            zoom_percent: zoom,
            device_scale: sf,
        }
    }

    #[test]
    fn native_one_to_one() {
        let t = compute_transform(&p(ViewMode::Native, 100, 1), 1024.0, 768.0, 1024, 768);
        assert_eq!(
            t,
            Transform {
                scale: 1.0,
                off_x: 0.0,
                off_y: 0.0
            }
        );
        assert_eq!(widget_to_remote(&t, 100.4, 100.9, 1024, 768), (100, 100));
        assert_eq!(widget_to_remote(&t, -5.0, 2000.0, 1024, 768), (0, 767));
    }

    #[test]
    fn native_centred_when_widget_larger() {
        let t = compute_transform(&p(ViewMode::Native, 100, 1), 1100.0, 800.0, 1000, 600);
        assert_eq!((t.off_x, t.off_y), (50.0, 100.0));
        assert_eq!(widget_to_remote(&t, 50.0, 100.0, 1000, 600), (0, 0));
        assert_eq!(widget_to_remote(&t, 1049.5, 699.5, 1000, 600), (999, 599));
    }

    #[test]
    fn hidpi_native_is_half_scale() {
        let t = compute_transform(&p(ViewMode::Native, 100, 2), 512.0, 384.0, 1024, 768);
        assert_eq!(t.scale, 0.5);
        assert_eq!(widget_to_remote(&t, 50.0, 50.0, 1024, 768), (100, 100));
        assert_eq!(
            content_size(&p(ViewMode::Native, 100, 2), 1025, 768),
            (513, 384)
        );
    }

    #[test]
    fn zoom_scales_content() {
        let pr = p(ViewMode::Native, 200, 1);
        assert_eq!(content_size(&pr, 800, 600), (1600, 1200));
        let t = compute_transform(&pr, 1600.0, 1200.0, 800, 600);
        assert_eq!(widget_to_remote(&t, 399.0, 3.0, 800, 600), (199, 1));
        assert_eq!(widget_to_remote(&t, 400.0, 1.0, 800, 600), (200, 0));
    }

    #[test]
    fn smart_letterbox_preserves_aspect() {
        // 1000x500 desktop in a 800x800 widget: scale 0.8, vertical bars of 200px total.
        let t = compute_transform(&p(ViewMode::Smart, 100, 1), 800.0, 800.0, 1000, 500);
        assert!((t.scale - 0.8).abs() < 1e-12);
        assert_eq!(t.off_x, 0.0);
        assert_eq!(t.off_y, 200.0);
        assert_eq!(widget_to_remote(&t, 0.0, 200.0, 1000, 500), (0, 0));
        assert_eq!(widget_to_remote(&t, 400.0, 400.0, 1000, 500), (500, 250));
        // Pointer in the letterbox clamps to the edge.
        assert_eq!(widget_to_remote(&t, 400.0, 10.0, 1000, 500), (500, 0));
        assert_eq!(widget_to_remote(&t, 799.9, 799.9, 1000, 500), (999, 499));
    }

    #[test]
    fn view_mapping_offsets_into_the_desktop() {
        // Second monitor of a 2048x768 desktop: window-local (100,100) is desktop (1124,100).
        let view = Rect {
            x: 1024,
            y: 0,
            w: 1024,
            h: 768,
        };
        let t = compute_transform(&p(ViewMode::Native, 100, 1), 1024.0, 768.0, view.w, view.h);
        assert_eq!(
            widget_to_remote_in_view(&t, 100.0, 100.0, view, (2048, 768)),
            (1124, 100)
        );
        // The first window maps 1:1.
        let first = Rect {
            x: 0,
            y: 0,
            w: 1024,
            h: 768,
        };
        assert_eq!(
            widget_to_remote_in_view(&t, 100.0, 100.0, first, (2048, 768)),
            (100, 100)
        );
        // Clamped to the desktop, not the view: a drag keeps going past the edge.
        assert_eq!(
            widget_to_remote_in_view(&t, -9.0, 5000.0, view, (2048, 768)),
            (1015, 767)
        );
        assert_eq!(
            widget_to_remote_in_view(&t, 5000.0, 5000.0, view, (2048, 768)),
            (2047, 767)
        );
        // HiDPI monitor: logical 512x384 shows physical 1024x768 starting at 2048.
        let hv = Rect {
            x: 2048,
            y: 0,
            w: 1024,
            h: 768,
        };
        let t2 = compute_transform(&p(ViewMode::Native, 100, 2), 512.0, 384.0, hv.w, hv.h);
        assert_eq!(
            widget_to_remote_in_view(&t2, 50.0, 50.0, hv, (3072, 768)),
            (2148, 100)
        );
    }

    #[test]
    fn rect_intersection() {
        let a = Rect {
            x: 0,
            y: 0,
            w: 1024,
            h: 768,
        };
        assert!(rects_intersect(
            a,
            Rect {
                x: 1023,
                y: 767,
                w: 5,
                h: 5
            }
        ));
        assert!(!rects_intersect(
            a,
            Rect {
                x: 1024,
                y: 0,
                w: 5,
                h: 5
            }
        ));
        assert!(!rects_intersect(
            a,
            Rect {
                x: 0,
                y: 0,
                w: 0,
                h: 5
            }
        ));
    }

    #[test]
    fn dynamic_request_even_clamped() {
        assert_eq!(dynamic_resize_request(1001.0, 700.0, 100, 1), (1000, 700));
        assert_eq!(dynamic_resize_request(1000.0, 700.0, 200, 1), (500, 350));
        assert_eq!(dynamic_resize_request(500.0, 400.0, 100, 2), (1000, 800));
        assert_eq!(dynamic_resize_request(10.0, 10.0, 100, 1), (200, 200));
        assert_eq!(
            dynamic_resize_request(99999.0, 99999.0, 100, 1),
            (8192, 8192)
        );
    }

    fn upd(x: u16, y: u16, w: u16, h: u16, fill: u8) -> FrameUpdate {
        let stride = usize::from(w) * 4 + 8;
        FrameUpdate {
            x,
            y,
            width: w,
            height: h,
            stride,
            pixels: vec![fill; stride * usize::from(h)],
        }
    }

    #[test]
    fn visible_part_of_scrolled_view() {
        let view = Rect {
            x: 0,
            y: 0,
            w: 1000,
            h: 800,
        };
        // 100% zoom, scrolled by (200, 100) in a 400x300 window.
        let t = Transform {
            scale: 1.0,
            off_x: 0.0,
            off_y: 0.0,
        };
        assert_eq!(
            visible_rect(&t, (200.0, 100.0), (400.0, 300.0), view),
            Rect {
                x: 200,
                y: 100,
                w: 400,
                h: 300
            }
        );
        // Desktop smaller than the window and centred: all of it.
        let small = Rect {
            x: 0,
            y: 0,
            w: 300,
            h: 200,
        };
        let t = Transform {
            scale: 1.0,
            off_x: 50.0,
            off_y: 40.0,
        };
        assert_eq!(visible_rect(&t, (0.0, 0.0), (400.0, 300.0), small), small);
        // Zoom 50%: 400 logical px show 800 remote px, clamped at the edge.
        let t = Transform {
            scale: 0.5,
            off_x: 0.0,
            off_y: 0.0,
        };
        assert_eq!(
            visible_rect(&t, (100.0, 0.0), (400.0, 300.0), view),
            Rect {
                x: 200,
                y: 0,
                w: 800,
                h: 600
            }
        );
    }

    #[test]
    fn frame_copy_respects_stride_and_rect() {
        let (dw, dh) = (8u32, 4u32);
        let mut buf = vec![0u8; 8 * 4 * 4];
        apply_update(&mut buf, 32, dw, dh, &upd(2, 1, 3, 2, 0xAB)).unwrap();
        for y in 0..4usize {
            for x in 0..8usize {
                let inside = (2..5).contains(&x) && (1..3).contains(&y);
                let px = &buf[y * 32 + x * 4..y * 32 + x * 4 + 4];
                assert_eq!(px == [0xAB; 4], inside, "pixel {x},{y}");
            }
        }
    }

    #[test]
    fn frame_rejects_bad_rects() {
        let mut buf = vec![0u8; 8 * 4 * 4];
        assert_eq!(
            apply_update(&mut buf, 32, 8, 4, &upd(6, 0, 3, 1, 1)),
            Err(FrameError::OutOfBounds)
        );
        assert_eq!(
            apply_update(&mut buf, 32, 8, 4, &upd(0, 3, 1, 2, 1)),
            Err(FrameError::OutOfBounds)
        );
        let mut short = upd(0, 0, 2, 2, 1);
        short.pixels.truncate(10);
        assert_eq!(
            apply_update(&mut buf, 32, 8, 4, &short),
            Err(FrameError::ShortPayload)
        );
        assert!(buf.iter().all(|b| *b == 0));
    }
}
