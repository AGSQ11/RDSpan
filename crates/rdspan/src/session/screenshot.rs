//! Ctrl+Alt+Plus / Ctrl+Alt+Minus: copy the remote picture to the local clipboard.
//!
//! mstsc: Ctrl+Alt+Plus (numpad) is Print Screen for the whole remote desktop,
//! Ctrl+Alt+Minus is Alt+Print Screen for the active remote window. Remote window
//! rectangles are only known for RemoteApp, so the "window" variant copies the part of
//! the desktop currently visible in the session window. A PNG copy is also saved to
//! `<Pictures>/RDSpan/<host>-<timestamp>.png`.

use std::path::{Path, PathBuf};

use gtk4 as gtk;
use gtk4::gdk;
use gtk4::prelude::*;

use super::monitors::Rect;

/// Which picture to copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The whole remote desktop (Ctrl+Alt+Plus).
    Desktop,
    /// The visible part of the desktop (Ctrl+Alt+Minus).
    Viewport,
}

/// Crop `rect` out of a BGRX framebuffer (`stride` bytes per row) into tightly packed
/// RGBA with opaque alpha, as `(width, height, pixels)`. `None` when the rect is empty or outside the buffer.
pub fn crop_to_rgba(
    bgrx: &[u8],
    stride: usize,
    fb: (u32, u32),
    rect: Rect,
) -> Option<(u32, u32, Vec<u8>)> {
    let x0 = rect.x.max(0) as usize;
    let y0 = rect.y.max(0) as usize;
    let x1 = (rect.x.saturating_add(rect.w as i32)).clamp(0, fb.0 as i32) as usize;
    let y1 = (rect.y.saturating_add(rect.h as i32)).clamp(0, fb.1 as i32) as usize;
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let (w, h) = (x1 - x0, y1 - y0);
    if bgrx.len() < (y1 - 1) * stride + x1 * 4 {
        return None;
    }
    let mut out = Vec::with_capacity(w * h * 4);
    for y in y0..y1 {
        let row = &bgrx[y * stride + x0 * 4..y * stride + x1 * 4];
        for px in row.chunks_exact(4) {
            out.extend_from_slice(&[px[2], px[1], px[0], 0xFF]);
        }
    }
    Some((w as u32, h as u32, out))
}

/// A texture for tightly packed RGBA pixels.
pub fn texture(w: u32, h: u32, rgba: &[u8]) -> Option<gdk::MemoryTexture> {
    if w == 0 || h == 0 || rgba.len() != w as usize * h as usize * 4 {
        return None;
    }
    let bytes = gtk::glib::Bytes::from(rgba);
    Some(gdk::MemoryTexture::new(
        w as i32,
        h as i32,
        gdk::MemoryFormat::R8g8b8a8,
        &bytes,
        w as usize * 4,
    ))
}

/// PNG bytes for tightly packed RGBA pixels.
pub fn encode_png(w: u32, h: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let tex = texture(w, h, rgba)?;
    Some(tex.save_to_png_bytes().to_vec())
}

/// Replace characters that are unsafe in a file name.
pub fn sanitize_host(host: &str) -> String {
    let s: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let s = s.trim_matches('.').to_string();
    if s.chars().any(|c| c.is_ascii_alphanumeric()) {
        s
    } else {
        "remote".into()
    }
}

/// `<host>-<YYYYMMDD-HHMMSS>.png`.
pub fn file_name(host: &str, stamp: &str) -> String {
    format!("{}-{stamp}.png", sanitize_host(host))
}

/// Local time as `YYYYMMDD-HHMMSS`.
pub fn timestamp_now() -> String {
    // SAFETY: `time` accepts a null pointer; `localtime_r` writes into the zeroed `tm`.
    let tm = unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm
    };
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// Save `png` under `<pictures>/RDSpan/`, returning the path.
pub fn save_copy(pictures: &Path, host: &str, stamp: &str, png: &[u8]) -> std::io::Result<PathBuf> {
    let dir = pictures.join("RDSpan");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(file_name(host, stamp));
    std::fs::write(&path, png)?;
    Ok(path)
}

/// Put the picture on `display`'s clipboard and save a PNG copy. Returns whether the
/// clipboard was set.
pub fn copy(display: &gdk::Display, host: &str, w: u32, h: u32, rgba: &[u8]) -> bool {
    let Some(tex) = texture(w, h, rgba) else {
        return false;
    };
    display.clipboard().set_texture(&tex);
    if let Some(dir) = rdspan_core::app_state::pictures_dir()
        && let Some(png) = encode_png(w, h, rgba)
    {
        match save_copy(&dir, host, &timestamp_now(), &png) {
            Ok(p) => tracing::info!(path = %p.display(), "screenshot saved"),
            Err(e) => tracing::warn!("cannot save the screenshot copy: {e}"),
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 3x2 framebuffer, stride 16 (4 bytes of padding per row).
    fn fb() -> Vec<u8> {
        let mut v = vec![0u8; 32];
        for y in 0..2usize {
            for x in 0..3usize {
                let o = y * 16 + x * 4;
                v[o..o + 4].copy_from_slice(&[x as u8 * 10, y as u8 * 20 + 1, 200, 0]);
            }
        }
        v
    }

    #[test]
    fn crop_converts_bgrx_to_rgba() {
        let r = Rect {
            x: 1,
            y: 0,
            w: 2,
            h: 2,
        };
        let (w, h, out) = crop_to_rgba(&fb(), 16, (3, 2), r).unwrap();
        assert_eq!((w, h, out.len()), (2, 2, 16));
        assert_eq!(&out[0..4], &[200, 1, 10, 255]);
        assert_eq!(&out[8..12], &[200, 21, 10, 255]);
        let all = Rect {
            x: -5,
            y: -5,
            w: 100,
            h: 100,
        };
        assert_eq!(crop_to_rgba(&fb(), 16, (3, 2), all).unwrap().2.len(), 24);
        assert!(
            crop_to_rgba(
                &fb(),
                16,
                (3, 2),
                Rect {
                    x: 9,
                    y: 0,
                    w: 2,
                    h: 2
                }
            )
            .is_none()
        );
        assert!(crop_to_rgba(&fb()[..10], 16, (3, 2), all).is_none());
    }

    #[test]
    fn png_encoding_round_trips() {
        let (_, _, rgba) = crop_to_rgba(
            &fb(),
            16,
            (3, 2),
            Rect {
                x: 0,
                y: 0,
                w: 3,
                h: 2,
            },
        )
        .unwrap();
        let png = encode_png(3, 2, &rgba).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        // IHDR width and height.
        assert_eq!(&png[16..24], &[0, 0, 0, 3, 0, 0, 0, 2]);
        assert!(encode_png(3, 3, &rgba).is_none());
        assert!(encode_png(0, 2, &[]).is_none());
    }

    #[test]
    fn names_and_saving() {
        assert_eq!(
            sanitize_host("srv.example.com:3390"),
            "srv.example.com_3390"
        );
        assert_eq!(sanitize_host("../.."), "remote");
        assert_eq!(
            file_name("a/b", "20260101-101010"),
            "a_b-20260101-101010.png"
        );
        assert_eq!(timestamp_now().len(), 15);
        let dir = std::env::temp_dir().join(format!("rdspan-shot-{}", std::process::id()));
        let p = save_copy(&dir, "h", "20260101-000000", b"x").unwrap();
        assert!(p.ends_with("RDSpan/h-20260101-000000.png"));
        assert_eq!(std::fs::read(&p).unwrap(), b"x");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
