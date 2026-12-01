//! Pure geometry and policy of RemoteApp windows (no GTK widgets, unit tested).

use gtk4::gdk;
use rdspan_core::engine::rail::{RailMoveType, RailRect, RailWindow, style};

/// When RemoteApp windows get local (client-side) title bars.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
// `Always`/`Never` are selectable through `RailManager::set_decorations` (probes, tests).
#[allow(dead_code)]
pub enum Decorations {
    /// Decorate locally when the server draws no frame around the window.
    #[default]
    Auto,
    /// Always decorate (except popups).
    Always,
    /// Never decorate; the server frame is all there is.
    Never,
}

/// Whether `w` should get a local title bar and borders. `windows_server` is `true` when
/// the server used HandshakeEx, which only Windows does.
///
/// The server normally draws the non-client area itself (then the window rectangle is
/// larger than the client rectangle and a local frame would be a second one). A server that
/// sends bare client windows (xrdp) needs the local frame for move, resize and close.
pub fn local_decorations(w: &RailWindow, mode: Decorations, windows_server: bool) -> bool {
    if w.is_popup_without_caption() {
        return false;
    }
    match mode {
        Decorations::Never => false,
        Decorations::Always => true,
        // A Windows server (it used the extended handshake) always draws its own frames;
        // a bare window from any other server needs a local frame to be movable.
        Decorations::Auto => {
            !windows_server && !w.has_server_frame() && !(w.is_tool_window() && !has_caption(w))
        }
    }
}

/// The part of the desktop shown in the local window: the whole window when the server
/// draws the frame, the client area when the frame is local.
pub fn content_rect(w: &RailWindow, local_frame: bool) -> RailRect {
    if local_frame && !w.client_rect.is_empty() {
        w.client_rect
    } else {
        w.rect
    }
}

/// Map a window-local position to desktop pixels (clamped to the protocol's range).
pub fn to_desktop(content: RailRect, x: f64, y: f64) -> (u16, u16) {
    let cx = (f64::from(content.left) + x).floor();
    let cy = (f64::from(content.top) + y).floor();
    (
        cx.clamp(0.0, f64::from(u16::MAX)) as u16,
        cy.clamp(0.0, f64::from(u16::MAX)) as u16,
    )
}

/// Visible region in window-local coordinates, or `None` when the whole content is visible.
pub fn clip_rects(w: &RailWindow, content: RailRect) -> Option<Vec<RailRect>> {
    if w.visible_region.is_empty() {
        return None;
    }
    let out: Vec<RailRect> = w
        .visible_rects()
        .into_iter()
        .filter_map(|r| {
            let i = RailRect {
                left: r.left.max(content.left),
                top: r.top.max(content.top),
                right: r.right.min(content.right),
                bottom: r.bottom.min(content.bottom),
            };
            (!i.is_empty()).then(|| i.translated(-content.left, -content.top))
        })
        .collect();
    Some(out)
}

/// GDK edge for a server-requested resize; `None` for moves.
pub fn surface_edge(t: RailMoveType) -> Option<gdk::SurfaceEdge> {
    use gdk::SurfaceEdge as E;
    Some(match t {
        RailMoveType::Left => E::West,
        RailMoveType::Right => E::East,
        RailMoveType::Top => E::North,
        RailMoveType::TopLeft => E::NorthWest,
        RailMoveType::TopRight => E::NorthEast,
        RailMoveType::Bottom => E::South,
        RailMoveType::BottomLeft => E::SouthWest,
        RailMoveType::BottomRight => E::SouthEast,
        RailMoveType::Move | RailMoveType::KeyMove | RailMoveType::KeySize => return None,
    })
}

/// Server window rectangle after the local content area moved to `(x, y)` with size
/// `(w, h)`: the frame stays around the content as before.
pub fn server_rect_for(
    win: &RailWindow,
    local_frame: bool,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
) -> RailRect {
    let content = content_rect(win, local_frame);
    let left_margin = content.left - win.rect.left;
    let top_margin = content.top - win.rect.top;
    let right_margin = win.rect.right - content.right;
    let bottom_margin = win.rect.bottom - content.bottom;
    RailRect {
        left: x - left_margin,
        top: y - top_margin,
        right: x + w + right_margin,
        bottom: y + h + bottom_margin,
    }
}

/// Windows that must never take focus or report activation: popups without caption (menus,
/// drop-downs), tool windows without caption and `WS_EX_NOACTIVATE` windows.
pub fn is_passive(w: &RailWindow) -> bool {
    w.is_no_activate() || w.is_popup_without_caption() || (w.is_tool_window() && !has_caption(w))
}

/// Style bit helper used for tooltips in logs.
pub fn describe(w: &RailWindow) -> String {
    format!(
        "{} \"{}\" style {:#x}/{:#x} rect {:?}",
        w.id, w.title, w.style, w.ex_style, w.rect
    )
}

/// `true` when the style carries a caption (title bar) bit set.
pub fn has_caption(w: &RailWindow) -> bool {
    w.style & style::CAPTION == style::CAPTION
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(l: i32, t: i32, rr: i32, b: i32) -> RailRect {
        RailRect {
            left: l,
            top: t,
            right: rr,
            bottom: b,
        }
    }

    fn win() -> RailWindow {
        RailWindow {
            id: 1,
            style: 0x16CF_0000,
            rect: r(100, 100, 500, 400),
            client_rect: r(104, 130, 496, 396),
            ..RailWindow::default()
        }
    }

    #[test]
    fn decoration_policy() {
        let framed = win();
        assert!(!local_decorations(&framed, Decorations::Auto, false));
        assert!(local_decorations(&framed, Decorations::Always, false));
        assert!(!local_decorations(&framed, Decorations::Never, false));
        let bare = RailWindow {
            client_rect: framed.rect,
            ..framed.clone()
        };
        assert!(local_decorations(&bare, Decorations::Auto, false));
        assert!(!local_decorations(&bare, Decorations::Auto, true));
        let popup = RailWindow {
            style: style::POPUP,
            client_rect: framed.rect,
            ..framed
        };
        assert!(!local_decorations(&popup, Decorations::Always, false));
    }

    #[test]
    fn content_selection() {
        let w = win();
        assert_eq!(content_rect(&w, false), w.rect);
        assert_eq!(content_rect(&w, true), w.client_rect);
        let no_client = RailWindow {
            client_rect: RailRect::default(),
            ..w.clone()
        };
        assert_eq!(content_rect(&no_client, true), w.rect);
    }

    #[test]
    fn coordinate_mapping() {
        let c = r(100, 50, 300, 200);
        assert_eq!(to_desktop(c, 10.9, 5.2), (110, 55));
        assert_eq!(to_desktop(r(-20, -20, 10, 10), 5.0, 5.0), (0, 0));
        assert_eq!(to_desktop(c, 1e9, 1e9), (u16::MAX, u16::MAX));
    }

    #[test]
    fn clipping() {
        let mut w = win();
        assert_eq!(clip_rects(&w, w.rect), None);
        w.visible_offset = (100, 100);
        w.visible_region = vec![r(0, 0, 200, 100), r(0, 100, 50, 300)];
        let c = clip_rects(&w, w.rect).expect("clip");
        assert_eq!(c, vec![r(0, 0, 200, 100), r(0, 100, 50, 300)]);
        // Content narrower than the region: intersect and re-origin.
        let c = clip_rects(&w, w.client_rect).expect("clip");
        assert_eq!(c, vec![r(0, 0, 196, 70), r(0, 70, 46, 266)]);
    }

    #[test]
    fn server_rect_keeps_frame() {
        let w = win();
        // Server frame: content == rect, so the rectangle is just the new content.
        assert_eq!(
            server_rect_for(&w, false, 10, 20, 30, 40),
            r(10, 20, 40, 60)
        );
        // Local frame: content == client_rect, margins are added back.
        let rr = server_rect_for(&w, true, 104, 130, 392, 266);
        assert_eq!(rr, w.rect);
    }

    #[test]
    fn edges() {
        assert_eq!(
            surface_edge(RailMoveType::TopLeft),
            Some(gdk::SurfaceEdge::NorthWest)
        );
        assert_eq!(surface_edge(RailMoveType::Move), None);
    }
}
