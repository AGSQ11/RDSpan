//! Window table: merges the partial Windowing Alternate Secondary Drawing Orders of the
//! server into complete [`RailWindow`] snapshots and turns them into [`RailEvent`]s.

use std::collections::HashMap;

use ironrdp_pdu::geometry::ExclusiveRectangle;
use ironrdp_pdu::window::{
    DesktopOrder, IconSource, NotifyIconOrder, ShowState, WindowIcon, WindowOrder, WindowOrderBody,
    WindowState, WindowingOrder,
};
use tracing::{debug, trace};

use super::events::{
    RailEvent, RailIcon, RailNotifyIcon, RailNotifyKind, RailRect, RailShowState, RailWindow,
};
use super::icon::{IconPixels, decode_icon};

/// `NO_ACTIVE_WINDOW` marker of the desktop order.
const NO_ACTIVE_WINDOW: u32 = 0xFFFF_FFFF;

/// State of every window the server has announced.
#[derive(Debug, Default)]
pub struct WindowTracker {
    windows: HashMap<u32, RailWindow>,
    icon_cache: HashMap<(u8, u16), IconPixels>,
    active: Option<u32>,
}

fn rect(r: &ExclusiveRectangle) -> RailRect {
    RailRect {
        left: i32::from(r.left),
        top: i32::from(r.top),
        right: i32::from(r.right),
        bottom: i32::from(r.bottom),
    }
}

fn show_state(s: ShowState) -> RailShowState {
    match s {
        ShowState::Hide => RailShowState::Hidden,
        ShowState::Minimized => RailShowState::Minimized,
        ShowState::Maximized => RailShowState::Maximized,
        ShowState::Show => RailShowState::Normal,
    }
}

impl WindowTracker {
    /// New, empty table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Snapshot of window `id`.
    pub fn window(&self, id: u32) -> Option<&RailWindow> {
        self.windows.get(&id)
    }

    /// Number of known windows.
    pub fn len(&self) -> usize {
        self.windows.len()
    }

    /// Whether no window is known.
    pub fn is_empty(&self) -> bool {
        self.windows.is_empty()
    }

    /// Currently active window.
    pub fn active(&self) -> Option<u32> {
        self.active
    }

    /// Set the cloak state of `id`.
    pub fn set_cloaked(&mut self, id: u32, cloaked: bool) {
        if let Some(w) = self.windows.get_mut(&id) {
            w.cloaked = cloaked;
        }
    }

    /// Apply orders in wire order.
    pub fn apply_all(&mut self, orders: Vec<WindowingOrder>) -> Vec<RailEvent> {
        let mut out = Vec::new();
        for order in orders {
            self.apply(order, &mut out);
        }
        out
    }

    /// Apply one order, appending events to `out`.
    pub fn apply(&mut self, order: WindowingOrder, out: &mut Vec<RailEvent>) {
        match order {
            WindowingOrder::Window(o) => self.window_order(o, out),
            WindowingOrder::NotifyIcon(o) => notify_order(&o, out),
            WindowingOrder::Desktop(o) => self.desktop_order(o, out),
        }
    }

    fn reset(&mut self, out: &mut Vec<RailEvent>) {
        self.windows.clear();
        self.icon_cache.clear();
        self.active = None;
        out.push(RailEvent::Reset);
    }

    fn desktop_order(&mut self, order: DesktopOrder, out: &mut Vec<RailEvent>) {
        if order.resets_windows() {
            self.reset(out);
        }
        match order {
            DesktopOrder::NonMonitored => {}
            DesktopOrder::ActivelyMonitored(d) => {
                if let Some(id) = d.active_window_id {
                    let new = (id != NO_ACTIVE_WINDOW && id != 0).then_some(id);
                    self.set_active(new, out);
                }
                if let Some(z) = d.z_order {
                    out.push(RailEvent::ZOrder(z));
                }
            }
        }
    }

    fn set_active(&mut self, new: Option<u32>, out: &mut Vec<RailEvent>) {
        if let Some(old) = self.active
            && let Some(w) = self.windows.get_mut(&old)
        {
            w.active = false;
        }
        if let Some(id) = new
            && let Some(w) = self.windows.get_mut(&id)
        {
            w.active = true;
        }
        self.active = new;
        out.push(RailEvent::ActiveWindow(new));
    }

    fn window_order(&mut self, o: WindowOrder, out: &mut Vec<RailEvent>) {
        let id = o.window_id;
        match o.body {
            WindowOrderBody::Deleted => {
                if self.windows.remove(&id).is_some() {
                    if self.active == Some(id) {
                        self.active = None;
                    }
                    out.push(RailEvent::WindowDeleted(id));
                } else {
                    debug!(id, "delete of unknown window");
                }
            }
            WindowOrderBody::State(state) => {
                let known = self.windows.contains_key(&id);
                let active = self.active == Some(id);
                let w = self.windows.entry(id).or_insert_with(|| RailWindow {
                    id,
                    active,
                    ..RailWindow::default()
                });
                merge(w, &state);
                let snapshot = w.clone();
                out.push(if known && !o.is_new {
                    RailEvent::WindowUpdated(snapshot)
                } else {
                    RailEvent::WindowCreated(snapshot)
                });
            }
            WindowOrderBody::Icon(icon) => self.icon_order(id, &icon, out),
        }
    }

    fn icon_order(&mut self, id: u32, icon: &WindowIcon, out: &mut Vec<RailEvent>) {
        let pixels = match &icon.icon {
            IconSource::Icon(info) => {
                let Some(px) = decode_icon(info) else {
                    debug!(id, bpp = info.bpp, "undecodable window icon");
                    return;
                };
                if info.cache_id != 0xFF && info.cache_entry != 0xFFFF {
                    self.icon_cache
                        .insert((info.cache_id, info.cache_entry), px.clone());
                }
                px
            }
            IconSource::Cached(c) => match self.icon_cache.get(&(c.cache_id, c.cache_entry)) {
                Some(px) => px.clone(),
                None => {
                    debug!(
                        id,
                        cache = c.cache_id,
                        entry = c.cache_entry,
                        "icon cache miss"
                    );
                    return;
                }
            },
        };
        trace!(id, w = pixels.width, h = pixels.height, "window icon");
        out.push(RailEvent::WindowIcon(RailIcon {
            window_id: id,
            big: icon.big,
            overlay: icon.overlay,
            width: pixels.width,
            height: pixels.height,
            rgba: pixels.rgba,
        }));
    }
}

fn notify_order(o: &NotifyIconOrder, out: &mut Vec<RailEvent>) {
    let (kind, tooltip) = match &o.state {
        None => (RailNotifyKind::Deleted, None),
        Some(s) => (
            if o.is_new {
                RailNotifyKind::Created
            } else {
                RailNotifyKind::Updated
            },
            s.tooltip.clone(),
        ),
    };
    out.push(RailEvent::NotifyIcon(RailNotifyIcon {
        window_id: o.window_id,
        notify_icon_id: o.notify_icon_id,
        kind,
        tooltip,
    }));
}

/// Keep the size of `r` and move its origin to `(x, y)`.
fn moved(r: RailRect, x: i32, y: i32) -> RailRect {
    RailRect {
        left: x,
        top: y,
        right: x.saturating_add(r.width()),
        bottom: y.saturating_add(r.height()),
    }
}

/// Merge the present fields of `s` into `w`.
fn merge(w: &mut RailWindow, s: &WindowState) {
    if let Some(v) = s.owner_window_id {
        w.owner = v;
    }
    if let Some(v) = s.style {
        w.style = v.style;
        w.ex_style = v.extended_style;
    }
    if let Some(v) = s.show_state {
        w.show_state = show_state(v);
    }
    if let Some(v) = &s.title {
        w.title.clone_from(v);
    }
    if let Some(p) = s.window_offset {
        let (dx, dy) = (
            p.x.saturating_sub(w.rect.left),
            p.y.saturating_sub(w.rect.top),
        );
        w.rect = moved(w.rect, p.x, p.y);
        // The client area keeps its place inside the window when only the window moves.
        if s.client_offset.is_none() && s.client_delta.is_none() {
            w.client_rect = w.client_rect.translated(dx, dy);
        }
    }
    if let Some(sz) = s.window_size {
        w.rect = RailRect::from_origin_size(w.rect.left, w.rect.top, sz.width, sz.height);
    }
    if let Some(p) = s.client_offset {
        w.client_rect = moved(w.client_rect, p.x, p.y);
    }
    if let Some(d) = s.client_delta {
        // Client area origin relative to the window origin.
        w.client_rect = moved(
            w.client_rect,
            w.rect.left.saturating_add(d.x),
            w.rect.top.saturating_add(d.y),
        );
    }
    if let Some(sz) = s.client_area_size {
        w.client_rect =
            RailRect::from_origin_size(w.client_rect.left, w.client_rect.top, sz.width, sz.height);
    }
    if let Some(p) = s.visible_offset {
        w.visible_offset = (p.x, p.y);
    }
    if let Some(v) = &s.visibility_rects {
        w.visible_region = v.iter().map(rect).collect();
    }
    if let Some(v) = &s.window_rects {
        w.shape = v.iter().map(rect).collect();
    }
    if s.resize_margin_x.is_some() || s.resize_margin_y.is_some() {
        let (mut l, mut r, mut t, mut b) = w.resize_margins;
        if let Some(x) = s.resize_margin_x {
            l = x.start;
            r = x.end;
        }
        if let Some(y) = s.resize_margin_y {
            t = y.start;
            b = y.end;
        }
        w.resize_margins = (l, r, t, b);
    }
    if let Some(v) = s.taskbar_button {
        w.taskbar_hidden = v != 0;
    }
}

#[cfg(test)]
mod tests {
    use ironrdp_pdu::window::{
        CachedIconInfo, IconInfo, MonitoredDesktop, WindowPoint, WindowSize, WindowStyle,
    };

    use super::*;

    fn state_order(id: u32, is_new: bool, state: WindowState) -> WindowingOrder {
        WindowingOrder::Window(WindowOrder {
            window_id: id,
            is_new,
            body: WindowOrderBody::State(Box::new(state)),
        })
    }

    fn full_state() -> WindowState {
        WindowState {
            owner_window_id: Some(0),
            style: Some(WindowStyle {
                style: 0x16CF_0000,
                extended_style: 0x0000_0100,
            }),
            show_state: Some(ShowState::Show),
            title: Some("Terminal".into()),
            window_offset: Some(WindowPoint { x: 10, y: 20 }),
            window_size: Some(WindowSize {
                width: 300,
                height: 200,
            }),
            client_offset: Some(WindowPoint { x: 14, y: 50 }),
            client_area_size: Some(WindowSize {
                width: 292,
                height: 166,
            }),
            visible_offset: Some(WindowPoint { x: 10, y: 20 }),
            visibility_rects: Some(vec![ExclusiveRectangle {
                left: 0,
                top: 0,
                right: 300,
                bottom: 200,
            }]),
            ..WindowState::default()
        }
    }

    fn r(l: i32, t: i32, rr: i32, b: i32) -> RailRect {
        RailRect {
            left: l,
            top: t,
            right: rr,
            bottom: b,
        }
    }

    #[test]
    fn create_then_partial_update_merges() {
        let mut t = WindowTracker::new();
        let ev = t.apply_all(vec![state_order(7, true, full_state())]);
        let RailEvent::WindowCreated(w) = &ev[0] else {
            panic!("expected create, got {ev:?}");
        };
        assert_eq!(w.id, 7);
        assert_eq!(w.title, "Terminal");
        assert_eq!(w.rect, r(10, 20, 310, 220));
        assert_eq!(w.client_rect, r(14, 50, 306, 216));
        assert!(w.has_server_frame());
        assert_eq!(w.visible_rects(), vec![r(10, 20, 310, 220)]);

        // Move only: size is preserved.
        let upd = WindowState {
            window_offset: Some(WindowPoint { x: 100, y: 120 }),
            ..WindowState::default()
        };
        let ev = t.apply_all(vec![state_order(7, false, upd)]);
        let RailEvent::WindowUpdated(w) = &ev[0] else {
            panic!("expected update");
        };
        assert_eq!(w.rect, r(100, 120, 400, 320));
        assert_eq!(w.title, "Terminal");

        // Resize only: origin is preserved.
        let upd = WindowState {
            window_size: Some(WindowSize {
                width: 50,
                height: 60,
            }),
            title: Some("x".into()),
            ..WindowState::default()
        };
        let ev = t.apply_all(vec![state_order(7, false, upd)]);
        let RailEvent::WindowUpdated(w) = &ev[0] else {
            panic!("expected update");
        };
        assert_eq!(w.rect, r(100, 120, 150, 180));
        assert_eq!(w.title, "x");
    }

    #[test]
    fn update_of_unknown_window_creates_it() {
        let mut t = WindowTracker::new();
        let ev = t.apply_all(vec![state_order(3, false, full_state())]);
        assert!(matches!(ev[0], RailEvent::WindowCreated(_)));
        assert_eq!(t.len(), 1);
    }

    #[test]
    fn delete_and_active_tracking() {
        let mut t = WindowTracker::new();
        t.apply_all(vec![state_order(1, true, full_state())]);
        let ev = t.apply_all(vec![WindowingOrder::Desktop(
            DesktopOrder::ActivelyMonitored(MonitoredDesktop {
                active_window_id: Some(1),
                z_order: Some(vec![1, 2]),
                ..MonitoredDesktop::default()
            }),
        )]);
        assert_eq!(
            ev,
            vec![
                RailEvent::ActiveWindow(Some(1)),
                RailEvent::ZOrder(vec![1, 2])
            ]
        );
        assert!(t.window(1).is_some_and(|w| w.active));
        let ev = t.apply_all(vec![WindowingOrder::Window(WindowOrder {
            window_id: 1,
            is_new: false,
            body: WindowOrderBody::Deleted,
        })]);
        assert_eq!(ev, vec![RailEvent::WindowDeleted(1)]);
        assert_eq!(t.active(), None);
        assert!(t.is_empty());
    }

    #[test]
    fn desktop_reset_clears_everything() {
        let mut t = WindowTracker::new();
        t.apply_all(vec![state_order(1, true, full_state())]);
        let ev = t.apply_all(vec![WindowingOrder::Desktop(DesktopOrder::NonMonitored)]);
        assert_eq!(ev, vec![RailEvent::Reset]);
        assert!(t.is_empty());
    }

    #[test]
    fn icons_and_icon_cache() {
        let mut t = WindowTracker::new();
        let info = IconInfo {
            cache_entry: 2,
            cache_id: 1,
            bpp: 32,
            width: 1,
            height: 1,
            bits_mask: vec![0, 0],
            color_table: vec![],
            bits_color: vec![1, 2, 3, 255],
        };
        let mk = |icon: IconSource| {
            WindowingOrder::Window(WindowOrder {
                window_id: 5,
                is_new: false,
                body: WindowOrderBody::Icon(WindowIcon {
                    big: true,
                    overlay: false,
                    icon,
                }),
            })
        };
        let ev = t.apply_all(vec![mk(IconSource::Icon(info))]);
        let RailEvent::WindowIcon(i) = &ev[0] else {
            panic!("icon expected");
        };
        assert_eq!(i.rgba, vec![3, 2, 1, 255]);
        assert!(i.big);
        // Cached reference resolves; a miss yields nothing.
        let ev = t.apply_all(vec![mk(IconSource::Cached(CachedIconInfo {
            cache_entry: 2,
            cache_id: 1,
        }))]);
        assert!(matches!(&ev[0], RailEvent::WindowIcon(i) if i.rgba == vec![3, 2, 1, 255]));
        let ev = t.apply_all(vec![mk(IconSource::Cached(CachedIconInfo {
            cache_entry: 9,
            cache_id: 1,
        }))]);
        assert!(ev.is_empty());
    }

    #[test]
    fn notify_icon_kinds() {
        let mut out = Vec::new();
        notify_order(
            &NotifyIconOrder {
                window_id: 1,
                notify_icon_id: 2,
                is_new: true,
                state: Some(Box::default()),
            },
            &mut out,
        );
        notify_order(
            &NotifyIconOrder {
                window_id: 1,
                notify_icon_id: 2,
                is_new: false,
                state: None,
            },
            &mut out,
        );
        assert!(matches!(&out[0], RailEvent::NotifyIcon(n) if n.kind == RailNotifyKind::Created));
        assert!(matches!(&out[1], RailEvent::NotifyIcon(n) if n.kind == RailNotifyKind::Deleted));
    }

    #[test]
    fn wire_round_trip_into_events() {
        use ironrdp_core::{ReadCursor, WriteCursor};
        use ironrdp_pdu::window::{
            encode_slow_path_windowing_orders_update, slow_path_windowing_orders_update_size,
            try_decode_slow_path_windowing_orders,
        };

        let orders = vec![
            state_order(11, true, full_state()),
            WindowingOrder::Desktop(DesktopOrder::ActivelyMonitored(MonitoredDesktop {
                active_window_id: Some(11),
                ..MonitoredDesktop::default()
            })),
        ];
        let mut buf = vec![0u8; slow_path_windowing_orders_update_size(&orders)];
        let mut dst = WriteCursor::new(&mut buf);
        encode_slow_path_windowing_orders_update(&orders, &mut dst).expect("encode");
        // Skip updateType, as the session does.
        let mut src = ReadCursor::new(&buf[2..]);
        let decoded = try_decode_slow_path_windowing_orders(&mut src).expect("decode");
        assert!(!decoded.contains_non_window_orders);
        let mut t = WindowTracker::new();
        let ev = t.apply_all(decoded.orders);
        assert!(
            matches!(&ev[0], RailEvent::WindowCreated(w) if w.title == "Terminal" && w.id == 11)
        );
        assert_eq!(ev[1], RailEvent::ActiveWindow(Some(11)));
    }

    #[test]
    fn client_delta_and_window_move() {
        let mut t = WindowTracker::new();
        let mut st = full_state();
        st.client_offset = None;
        st.client_delta = Some(WindowPoint { x: 4, y: 30 });
        let ev = t.apply_all(vec![state_order(2, true, st)]);
        let RailEvent::WindowCreated(w) = &ev[0] else {
            panic!("create")
        };
        assert_eq!(w.client_rect, r(14, 50, 306, 216));
        let upd = WindowState {
            window_offset: Some(WindowPoint { x: 110, y: 120 }),
            ..WindowState::default()
        };
        let ev = t.apply_all(vec![state_order(2, false, upd)]);
        let RailEvent::WindowUpdated(w) = &ev[0] else {
            panic!("upd")
        };
        assert_eq!(w.client_rect, r(114, 150, 406, 316));
    }
}
