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

/// PNG bytes of a texture.
pub fn png_bytes(tex: &gdk::MemoryTexture) -> Vec<u8> {
    tex.save_to_png_bytes().to_vec()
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

/// Local time as `YYYYMMDD-HHMMSS-mmm`.
pub fn timestamp_now() -> String {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_millis());
    #[cfg(unix)]
    let (year, mon, day, hour, min, sec) = {
        // SAFETY: `time` accepts a null pointer; `localtime_r` writes into the zeroed `tm`.
        let tm = unsafe {
            let t = libc::time(std::ptr::null_mut());
            let mut tm: libc::tm = std::mem::zeroed();
            libc::localtime_r(&t, &mut tm);
            tm
        };
        (
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec,
        )
    };
    // No portable local-time API in std: use UTC (civil-from-days, H. Hinnant).
    #[cfg(not(unix))]
    let (year, mon, day, hour, min, sec) = {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()) as i64;
        let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = yoe + era * 400 + i64::from(m <= 2);
        (
            y as i32,
            m as i32,
            d as i32,
            (rem / 3600) as i32,
            (rem % 3600 / 60) as i32,
            (rem % 60) as i32,
        )
    };
    format!("{year:04}{mon:02}{day:02}-{hour:02}{min:02}{sec:02}-{millis:03}")
}

/// Save `png` under `<pictures>/RDSpan/` (directory mode 0700, file mode 0600) without
/// overwriting an existing file (a counter is appended on a name clash), returning the path.
pub fn save_copy(pictures: &Path, host: &str, stamp: &str, png: &[u8]) -> std::io::Result<PathBuf> {
    use std::io::Write;
    #[cfg(unix)]
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

    let dir = pictures.join("RDSpan");
    #[cfg(unix)]
    {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(&dir)?;
    for n in 0..1000u32 {
        let stamp = if n == 0 {
            stamp.to_owned()
        } else {
            format!("{stamp}-{n}")
        };
        let path = dir.join(file_name(host, &stamp));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        match opts.open(&path) {
            Ok(mut f) => {
                f.write_all(png)?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "too many screenshots with the same name",
    ))
}

/// A texture handed to the worker thread that writes the PNG copy.
struct SendTexture(gdk::MemoryTexture);
// SAFETY: a GdkTexture is immutable after creation and documented as usable from any
// thread (its reference count is atomic); the worker only calls `save_to_png_bytes`.
unsafe impl Send for SendTexture {}

/// Put the picture on `display`'s clipboard. With `save`, a PNG copy is encoded and
/// written on a worker thread from the same texture. Returns whether the clipboard was set.
pub fn copy(display: &gdk::Display, host: &str, w: u32, h: u32, rgba: Vec<u8>, save: bool) -> bool {
    let Some(tex) = texture(w, h, &rgba) else {
        return false;
    };
    drop(rgba);
    display.clipboard().set_texture(&tex);
    if save && let Some(dir) = rdspan_core::app_state::pictures_dir() {
        let (host, stamp, tex) = (host.to_owned(), timestamp_now(), SendTexture(tex));
        gtk::gio::spawn_blocking(move || {
            let png = png_bytes(&tex.0);
            match save_copy(&dir, &host, &stamp, &png) {
                Ok(p) => tracing::info!(path = %p.display(), "screenshot saved"),
                Err(e) => tracing::warn!("cannot save the screenshot copy: {e}"),
            }
        });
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
        let png = png_bytes(&texture(3, 2, &rgba).unwrap());
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        // IHDR width and height.
        assert_eq!(&png[16..24], &[0, 0, 0, 3, 0, 0, 0, 2]);
        assert!(texture(3, 3, &rgba).is_none());
        assert!(texture(0, 2, &[]).is_none());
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
        assert_eq!(timestamp_now().len(), 19);
        let dir = std::env::temp_dir().join(format!("rdspan-shot-{}", std::process::id()));
        let p = save_copy(&dir, "h", "20260101-000000", b"x").unwrap();
        assert!(p.ends_with("RDSpan/h-20260101-000000.png"));
        assert_eq!(std::fs::read(&p).unwrap(), b"x");
        // Same name again: no overwrite.
        let p2 = save_copy(&dir, "h", "20260101-000000", b"y").unwrap();
        assert_ne!(p, p2);
        assert_eq!(std::fs::read(&p).unwrap(), b"x");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&p), 0o600);
            assert_eq!(mode(p.parent().unwrap()), 0o700);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
