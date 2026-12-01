//! Shared desktop framebuffer of a RemoteApp session.
//!
//! RemoteApp windows are cut out of one desktop-sized bitmap: the server draws every
//! window at its desktop position and the client shows the matching rectangle in each
//! local window. This is the cairo `Rgb24` (BGRX) surface they all paint from.

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::cairo;
use rdspan_core::engine::FrameUpdate;

/// Why a frame update was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    /// The rectangle leaves the desktop.
    OutOfBounds,
    /// The pixel payload is shorter than width, height and stride claim.
    ShortPayload,
    /// The destination buffer is too small for the desktop.
    ShortBuffer,
}

/// Copy the rows of `f` into a BGRX buffer `buf` with row pitch `stride`.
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

struct State {
    surface: cairo::ImageSurface,
    width: u32,
    height: u32,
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

/// Cheaply cloneable handle to the shared desktop bitmap.
#[derive(Clone)]
pub struct Framebuffer {
    state: Rc<RefCell<State>>,
}

impl Framebuffer {
    /// Black framebuffer of the given desktop size.
    pub fn new(width: u32, height: u32) -> Self {
        let width = width.max(1);
        let height = height.max(1);
        Self {
            state: Rc::new(RefCell::new(State {
                surface: new_surface(width, height),
                width,
                height,
            })),
        }
    }

    /// Desktop size in pixels.
    #[cfg(test)]
    pub fn size(&self) -> (u32, u32) {
        let s = self.state.borrow();
        (s.width, s.height)
    }

    /// Reallocate (black) for a new desktop size; no-op when unchanged.
    pub fn resize(&self, width: u32, height: u32) {
        let mut s = self.state.borrow_mut();
        let (w, h) = (width.max(1), height.max(1));
        if s.width == w && s.height == h {
            return;
        }
        s.surface = new_surface(w, h);
        s.width = w;
        s.height = h;
    }

    /// Apply a dirty rectangle. Returns `false` (after logging) when it was rejected.
    pub fn apply(&self, f: &FrameUpdate) -> bool {
        let mut s = self.state.borrow_mut();
        let (w, h) = (s.width, s.height);
        let stride = s.surface.stride() as usize;
        let result = match s.surface.data() {
            Ok(mut data) => apply_update(&mut data, stride, w, h, f),
            Err(e) => {
                tracing::warn!(?e, "framebuffer busy, dropping update");
                return false;
            }
        };
        match result {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(?e, ?f, "ignoring invalid frame update");
                false
            }
        }
    }

    /// Run `f` with the surface (for painting).
    pub fn with_surface<R>(&self, f: impl FnOnce(&cairo::ImageSurface) -> R) -> R {
        f(&self.state.borrow().surface)
    }

    /// BGRX bytes of one pixel (for tests and diagnostics); `None` outside the desktop.
    #[cfg(test)]
    pub fn pixel(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        let mut s = self.state.borrow_mut();
        if x >= s.width || y >= s.height {
            return None;
        }
        let stride = s.surface.stride() as usize;
        let data = s.surface.data().ok()?;
        let o = y as usize * stride + x as usize * 4;
        data.get(o..o + 4)?.try_into().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(x: u16, y: u16, w: u16, h: u16, px: u8) -> FrameUpdate {
        FrameUpdate {
            x,
            y,
            width: w,
            height: h,
            stride: usize::from(w) * 4,
            pixels: vec![px; usize::from(w) * usize::from(h) * 4],
        }
    }

    #[test]
    fn apply_and_bounds() {
        let fb = Framebuffer::new(8, 8);
        assert!(fb.apply(&frame(2, 3, 2, 2, 0xAB)));
        assert_eq!(fb.pixel(2, 3), Some([0xAB; 4]));
        assert_eq!(fb.pixel(1, 3), Some([0, 0, 0, 0]));
        assert!(!fb.apply(&frame(7, 7, 2, 2, 1)));
        let mut short = frame(0, 0, 2, 2, 1);
        short.pixels.truncate(4);
        assert!(!fb.apply(&short));
        assert_eq!(fb.pixel(8, 0), None);
    }

    #[test]
    fn resize_clears() {
        let fb = Framebuffer::new(4, 4);
        fb.apply(&frame(0, 0, 4, 4, 9));
        fb.resize(4, 4);
        assert_eq!(fb.pixel(0, 0), Some([9; 4]));
        fb.resize(6, 5);
        assert_eq!(fb.size(), (6, 5));
        assert_eq!(fb.pixel(0, 0), Some([0; 4]));
    }
}
