//! Local monitor discovery and the multi monitor plan.
//!
//! mstsc options mapped here:
//! * `use multimon:i:1` ("Use all my monitors"): one window per monitor, the layout sent
//!   to the server has one entry per monitor;
//! * `span monitors:i:1`: the same windows, but the server sees one monitor that spans the
//!   union of the selected monitors;
//! * `selectedmonitors:s:0,1`: indexes into GDK's monitor list that restrict the set.
//!
//! RDP wants physical pixels with the primary monitor at 0,0 (other monitors keep their
//! relative positions, possibly negative). The framebuffer coordinates of a monitor are its
//! rect minus the top left corner of the bounding box, which is also what mouse positions
//! use.

use std::cell::Cell;

use gtk4 as gtk;
use gtk4::gdk;
use gtk4::prelude::*;
use rdspan_core::settings::{ConnectionSettings, MonitorSpec};

/// Smallest and largest desktop size the engine accepts (see `engine::config::clamp_desktop`).
const MIN_DESKTOP: u32 = 200;
const MAX_DESKTOP: u32 = 8192;

/// A rectangle in framebuffer (physical pixel) coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    /// Left edge.
    pub x: i32,
    /// Top edge.
    pub y: i32,
    /// Width.
    pub w: u32,
    /// Height.
    pub h: u32,
}

/// A monitor as GDK reports it: logical geometry plus the integer scale factor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    /// Logical left edge.
    pub x: i32,
    /// Logical top edge.
    pub y: i32,
    /// Logical width.
    pub w: i32,
    /// Logical height.
    pub h: i32,
    /// Scale factor (1, 2, ...).
    pub scale: i32,
}

/// One session window: which monitor it covers and what part of the desktop it shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot {
    /// Index into GDK's monitor list at planning time; `None` for fake monitors (demo).
    pub index: Option<usize>,
    /// The GDK monitor object (`None` for fake monitors).
    pub monitor: Option<gdk::Monitor>,
    /// Connector name (for example `DP-1`), used to find the monitor again if the object
    /// became invalid.
    pub connector: Option<String>,
    /// The part of the framebuffer this window paints.
    pub view: Rect,
    /// Whether this window carries the connection bar and the primary monitor.
    pub is_primary: bool,
    /// Device scale of the monitor.
    pub scale: i32,
}

/// The result of planning: what to tell the server and which windows to open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// Layout for the server (primary at 0,0). One entry per monitor, or a single
    /// spanning entry in span mode.
    pub specs: Vec<MonitorSpec>,
    /// One slot per window, in monitor order.
    pub slots: Vec<Slot>,
    /// Size of the virtual desktop (even width, clamped).
    pub desktop: (u32, u32),
}

impl Plan {
    /// Index into `slots` of the primary window.
    pub fn primary_pos(&self) -> usize {
        self.slots.iter().position(|s| s.is_primary).unwrap_or(0)
    }

    /// Slot of the primary window.
    pub fn primary(&self) -> &Slot {
        &self.slots[self.primary_pos()]
    }

    /// Views of every slot clamped to a desktop of the given size (after a resize).
    pub fn views_for(&self, desk: (u32, u32)) -> Vec<Rect> {
        self.slots
            .iter()
            .map(|s| clamp_view(s.view, desk))
            .collect()
    }
}

/// Parse `selectedmonitors:s` ("0,1"): unique indexes, ascending. Junk is ignored.
pub fn parse_selected(s: &str) -> Vec<usize> {
    let mut v: Vec<usize> = s
        .split(|c: char| c == ',' || c == ';' || c.is_whitespace())
        .filter_map(|p| p.trim().parse().ok())
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// Clamp `r` into a desktop of `desk` size; never smaller than 1x1.
pub fn clamp_view(r: Rect, desk: (u32, u32)) -> Rect {
    let (dw, dh) = (desk.0.max(1), desk.1.max(1));
    let x = r.x.clamp(0, dw as i32 - 1);
    let y = r.y.clamp(0, dh as i32 - 1);
    Rect {
        x,
        y,
        w: r.w.min(dw - x as u32).max(1),
        h: r.h.min(dh - y as u32).max(1),
    }
}

fn desktop_size(w: u32, h: u32) -> (u32, u32) {
    (
        (w.clamp(MIN_DESKTOP, MAX_DESKTOP)) & !1,
        h.clamp(MIN_DESKTOP, MAX_DESKTOP),
    )
}

/// RDP allows at most this many monitors.
pub const MAX_MONITORS: usize = 16;

fn overlaps(a0: i32, a1: i32, b0: i32, b1: i32) -> bool {
    a0 < b1 && b0 < a1
}

/// GDK geometry to physical `MonitorSpec`s (absolute coordinates, not yet rebased).
///
/// Logical GDK coordinates cannot simply be multiplied by each monitor's own scale on a
/// mixed DPI setup (a 1x monitor next to a 2x one would overlap or leave gaps). Physical
/// positions are chained from the primary by logical adjacency (breadth first): a right
/// neighbour starts where the placed monitor ends, with the vertical offset converted at
/// the placed monitor's scale. Monitors not connected to the primary by adjacency fall back
/// to `x * own_scale` with a warning.
///
/// `selected` (display indexes) filters when non empty; a selection that matches nothing is
/// ignored with a warning. The primary is `primary` when part of the set, else the first
/// monitor of the set. At most 16 are kept: the primary and the nearest ones.
pub fn physical_specs(
    geos: &[Geometry],
    primary: usize,
    selected: &[usize],
) -> Vec<(usize, MonitorSpec)> {
    let mut chosen: Vec<usize> = (0..geos.len())
        .filter(|i| selected.is_empty() || selected.contains(i))
        .collect();
    if chosen.is_empty() && !geos.is_empty() {
        tracing::warn!(
            ?selected,
            monitors = geos.len(),
            "selectedmonitors matches no monitor: using all monitors"
        );
        chosen = (0..geos.len()).collect();
    }
    if chosen.is_empty() {
        return Vec::new();
    }
    let primary = if chosen.contains(&primary) {
        primary
    } else {
        chosen.first().copied().unwrap_or(0)
    };
    if chosen.len() > MAX_MONITORS {
        tracing::warn!(
            monitors = chosen.len(),
            "more than 16 monitors: keeping the primary and the 15 nearest"
        );
        let c = |i: usize| {
            let g = geos[i];
            (
                i64::from(g.x) + i64::from(g.w) / 2,
                i64::from(g.y) + i64::from(g.h) / 2,
            )
        };
        let (cx, cy) = c(primary);
        chosen.retain(|i| *i != primary);
        chosen.sort_by_key(|i| {
            let (x, y) = c(*i);
            (x - cx).pow(2) + (y - cy).pow(2)
        });
        chosen.truncate(MAX_MONITORS - 1);
        chosen.push(primary);
        chosen.sort_unstable();
    }
    let phys = |i: usize| {
        let g = geos[i];
        let s = g.scale.max(1);
        (g.w.max(1) * s, g.h.max(1) * s)
    };
    // (px, py) per monitor.
    let mut placed: std::collections::HashMap<usize, (i32, i32)> = Default::default();
    let pg = geos[primary];
    placed.insert(primary, (pg.x * pg.scale.max(1), pg.y * pg.scale.max(1)));
    let mut queue = std::collections::VecDeque::from([primary]);
    while let Some(p) = queue.pop_front() {
        let (g, (ppx, ppy)) = (geos[p], placed[&p]);
        let (pw, ph) = phys(p);
        let ps = g.scale.max(1);
        for &n in &chosen {
            if placed.contains_key(&n) {
                continue;
            }
            let (ng, (nw, nh)) = (geos[n], phys(n));
            let vert = overlaps(g.y, g.y + g.h, ng.y, ng.y + ng.h);
            let horiz = overlaps(g.x, g.x + g.w, ng.x, ng.x + ng.w);
            let pos = if ng.x == g.x + g.w && vert {
                Some((ppx + pw, ppy + (ng.y - g.y) * ps))
            } else if ng.x + ng.w == g.x && vert {
                Some((ppx - nw, ppy + (ng.y - g.y) * ps))
            } else if ng.y == g.y + g.h && horiz {
                Some((ppx + (ng.x - g.x) * ps, ppy + ph))
            } else if ng.y + ng.h == g.y && horiz {
                Some((ppx + (ng.x - g.x) * ps, ppy - nh))
            } else {
                None
            };
            if let Some(pos) = pos {
                placed.insert(n, pos);
                queue.push_back(n);
            }
        }
    }
    chosen
        .into_iter()
        .map(|i| {
            let g = geos[i];
            let s = g.scale.max(1);
            let (px, py) = placed.get(&i).copied().unwrap_or_else(|| {
                tracing::warn!(monitor = i, "monitor is not adjacent to the others: placing it at its logical position times its scale");
                (g.x * s, g.y * s)
            });
            let (w, h) = phys(i);
            (
                i,
                MonitorSpec {
                    x: px,
                    y: py,
                    width: w as u32,
                    height: h as u32,
                    scale_percent: (s * 100) as u32,
                    is_primary: i == primary,
                },
            )
        })
        .collect()
}

/// Build the plan from absolute physical monitors. `span` makes the server see one big
/// monitor. Returns `None` for an empty list. Odd monitor widths are rounded up to even
/// (the protocol wants even widths); monitors to the right shift to keep adjacency.
pub fn plan_from_specs(monitors: &[(Option<usize>, MonitorSpec)], span: bool) -> Option<Plan> {
    if monitors.is_empty() {
        return None;
    }
    let mut monitors: Vec<(Option<usize>, MonitorSpec)> = monitors.to_vec();
    monitors.truncate(MAX_MONITORS);
    let pi = monitors.iter().position(|(_, m)| m.is_primary).unwrap_or(0);
    let (ox, oy) = (monitors[pi].1.x, monitors[pi].1.y);
    for (i, (_, m)) in monitors.iter_mut().enumerate() {
        m.x -= ox;
        m.y -= oy;
        m.is_primary = i == pi;
    }
    // Even widths, leftmost first.
    let mut order: Vec<usize> = (0..monitors.len()).collect();
    order.sort_by_key(|i| monitors[*i].1.x);
    for i in order {
        if monitors[i].1.width % 2 == 1 {
            let right = monitors[i].1.x + monitors[i].1.width as i32;
            monitors[i].1.width += 1;
            for (j, (_, m)) in monitors.iter_mut().enumerate() {
                if j != i && m.x >= right {
                    m.x += 1;
                }
            }
        }
    }
    let rebased = monitors;
    let minx = rebased.iter().map(|(_, m)| m.x).min()?;
    let miny = rebased.iter().map(|(_, m)| m.y).min()?;
    let maxx = rebased.iter().map(|(_, m)| m.x + m.width as i32).max()?;
    let maxy = rebased.iter().map(|(_, m)| m.y + m.height as i32).max()?;
    let desktop = desktop_size((maxx - minx) as u32, (maxy - miny) as u32);
    let slots = rebased
        .iter()
        .enumerate()
        .map(|(i, (idx, m))| Slot {
            index: *idx,
            monitor: None,
            connector: None,
            view: clamp_view(
                Rect {
                    x: m.x - minx,
                    y: m.y - miny,
                    w: m.width,
                    h: m.height,
                },
                desktop,
            ),
            is_primary: i == pi,
            scale: (m.scale_percent / 100).max(1) as i32,
        })
        .collect();
    let specs = if span {
        vec![MonitorSpec {
            x: 0,
            y: 0,
            width: desktop.0,
            height: desktop.1,
            scale_percent: rebased[pi].1.scale_percent,
            is_primary: true,
        }]
    } else {
        rebased.iter().map(|(_, m)| *m).collect()
    };
    Some(Plan {
        specs,
        slots,
        desktop,
    })
}

/// Plan for `settings` from GDK geometries, or `None` when the settings do not ask for
/// several monitors (`use multimon` / `span monitors`).
pub fn plan_for(settings: &ConnectionSettings, geos: &[Geometry], primary: usize) -> Option<Plan> {
    if !(settings.use_multimon || settings.span_monitors) {
        return None;
    }
    let selected = parse_selected(&settings.selected_monitors);
    let specs: Vec<(Option<usize>, MonitorSpec)> = physical_specs(geos, primary, &selected)
        .into_iter()
        .map(|(i, m)| (Some(i), m))
        .collect();
    plan_from_specs(&specs, !settings.use_multimon && settings.span_monitors)
}

thread_local! {
    /// Last monitor found under a toplevel window: the dialog is hidden by the time the
    /// session starts, so its monitor is remembered.
    static PRIMARY_HINT: Cell<Option<usize>> = const { Cell::new(None) };
}

/// GDK monitors as geometries.
pub fn geometries(display: &gdk::Display) -> Vec<Geometry> {
    let list = display.monitors();
    (0..list.n_items())
        .filter_map(|i| list.item(i)?.downcast::<gdk::Monitor>().ok())
        .map(|m| {
            let g = m.geometry();
            Geometry {
                x: g.x(),
                y: g.y(),
                w: g.width(),
                h: g.height(),
                scale: m.scale_factor().max(1),
            }
        })
        .collect()
}

/// Index of the monitor under the first toplevel window that has a surface (the dialog),
/// else the remembered one, else 0. GDK4 has no primary monitor flag.
pub fn primary_index(display: &gdk::Display) -> usize {
    let list = display.monitors();
    for w in gtk::Window::list_toplevels() {
        let Some(surface) = w.downcast_ref::<gtk::Window>().and_then(|w| w.surface()) else {
            continue;
        };
        let Some(m) = display.monitor_at_surface(&surface) else {
            continue;
        };
        if let Some(i) =
            (0..list.n_items()).find(|i| list.item(*i).as_ref() == Some(m.upcast_ref()))
        {
            PRIMARY_HINT.with(|h| h.set(Some(i as usize)));
            return i as usize;
        }
    }
    PRIMARY_HINT.with(Cell::get).unwrap_or(0)
}

/// Discover the local monitors and plan the session. `None` for the single window path.
pub fn discover(settings: &ConnectionSettings) -> Option<Plan> {
    if !(settings.use_multimon || settings.span_monitors) {
        return None;
    }
    let display = gdk::Display::default()?;
    let geos = geometries(&display);
    let mut plan = plan_for(settings, &geos, primary_index(&display))?;
    let list = display.monitors();
    for slot in &mut plan.slots {
        if let Some(i) = slot.index
            && let Some(m) = list
                .item(i as u32)
                .and_then(|o| o.downcast::<gdk::Monitor>().ok())
        {
            slot.connector = m.connector().map(|c| c.to_string());
            slot.monitor = Some(m);
        }
    }
    Some(plan)
}

/// The monitor for a slot: the stored object while it is valid, else the one with the same
/// connector name on `display`.
pub fn resolve_monitor(display: &gdk::Display, slot: &Slot) -> Option<gdk::Monitor> {
    if let Some(m) = slot.monitor.as_ref().filter(|m| m.is_valid()) {
        return Some(m.clone());
    }
    let name = slot.connector.as_deref()?;
    let list = display.monitors();
    (0..list.n_items())
        .filter_map(|i| list.item(i)?.downcast::<gdk::Monitor>().ok())
        .find(|m| m.connector().as_deref() == Some(name))
}

/// The monitor layout to give to `engine::spawn_with_monitors` (empty for one monitor mode).
pub fn engine_monitors(settings: &ConnectionSettings) -> Vec<MonitorSpec> {
    discover(settings).map(|p| p.specs).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn g(x: i32, y: i32, w: i32, h: i32, scale: i32) -> Geometry {
        Geometry { x, y, w, h, scale }
    }

    fn mm() -> ConnectionSettings {
        ConnectionSettings {
            use_multimon: true,
            ..ConnectionSettings::default()
        }
    }

    #[test]
    fn selected_parsing() {
        assert_eq!(parse_selected("1,0, 1;x"), vec![0, 1]);
        assert!(parse_selected("").is_empty());
    }

    #[test]
    fn two_monitors_side_by_side() {
        let geos = [g(0, 0, 1920, 1080, 1), g(1920, 0, 1280, 1024, 1)];
        let p = plan_for(&mm(), &geos, 0).unwrap();
        assert_eq!(p.specs.len(), 2);
        assert_eq!((p.specs[1].x, p.specs[1].y), (1920, 0));
        assert!(p.specs[0].is_primary && !p.specs[1].is_primary);
        assert_eq!(p.desktop, (3200, 1080));
        assert_eq!(
            p.slots[1].view,
            Rect {
                x: 1920,
                y: 0,
                w: 1280,
                h: 1024
            }
        );
    }

    #[test]
    fn primary_is_rebased_to_origin_and_views_follow_bounding_box() {
        // Primary is the right monitor; the left one gets a negative RDP coordinate but
        // its framebuffer view starts at 0.
        let geos = [g(0, 0, 1024, 768, 1), g(1024, 0, 1280, 1024, 1)];
        let p = plan_for(&mm(), &geos, 1).unwrap();
        let prim = p.specs.iter().find(|m| m.is_primary).unwrap();
        assert_eq!((prim.x, prim.y), (0, 0));
        assert_eq!(p.specs[0].x, -1024);
        assert_eq!(
            p.slots[0].view,
            Rect {
                x: 0,
                y: 0,
                w: 1024,
                h: 768
            }
        );
        assert_eq!(
            p.slots[1].view,
            Rect {
                x: 1024,
                y: 0,
                w: 1280,
                h: 1024
            }
        );
        assert!(p.slots[1].is_primary);
        assert_eq!(p.primary().index, Some(1));
        assert_eq!(p.desktop, (2304, 1024));
    }

    fn layout_ok(p: &Plan) -> bool {
        rdspan_core::engine::session::build_layout(&p.specs).is_some()
    }

    #[test]
    fn hidpi_is_physical() {
        // 2x monitor then a 1x monitor to its right: no multiplication of absolute x.
        let geos = [g(0, 0, 1280, 720, 2), g(1280, 0, 1920, 1080, 1)];
        let p = plan_for(&mm(), &geos, 0).unwrap();
        assert_eq!((p.specs[0].width, p.specs[0].height), (2560, 1440));
        assert_eq!(p.specs[0].scale_percent, 200);
        assert_eq!(
            p.specs[1].x, 2560,
            "starts where the 2x monitor ends physically"
        );
        assert_eq!(p.slots[0].scale, 2);
        assert_eq!(p.desktop, (4480, 1440));
        assert!(layout_ok(&p));
    }

    #[test]
    fn mixed_dpi_1x_then_2x_with_vertical_offset() {
        // 1x 1920x1080 primary; 2x monitor (logical 1280x720) to its right, 200 logical px lower.
        let geos = [g(0, 0, 1920, 1080, 1), g(1920, 200, 1280, 720, 2)];
        let p = plan_for(&mm(), &geos, 0).unwrap();
        assert_eq!((p.specs[1].x, p.specs[1].y), (1920, 200));
        assert_eq!((p.specs[1].width, p.specs[1].height), (2560, 1440));
        assert!(layout_ok(&p));
        // The other way round: the 2x monitor is the primary, the 1x one is 100 logical px
        // lower: the offset converts at the placed monitor's scale.
        let geos = [g(0, 0, 1280, 720, 2), g(1280, 100, 1920, 1080, 1)];
        let p = plan_for(&mm(), &geos, 0).unwrap();
        assert_eq!((p.specs[1].x, p.specs[1].y), (2560, 200));
        assert!(layout_ok(&p));
        // Neighbour on the left of a 2x primary.
        let geos = [g(0, 0, 1920, 1080, 1), g(1920, 0, 1280, 720, 2)];
        let p = plan_for(&mm(), &geos, 1).unwrap();
        assert_eq!(p.specs.iter().find(|m| !m.is_primary).unwrap().x, -1920);
        assert!(layout_ok(&p));
    }

    #[test]
    fn vertical_adjacency_chains() {
        let geos = [g(0, 0, 1000, 600, 1), g(0, 600, 1000, 600, 1)];
        let p = plan_for(&mm(), &geos, 0).unwrap();
        assert_eq!((p.specs[1].x, p.specs[1].y), (0, 600));
        assert!(layout_ok(&p));
    }

    #[test]
    fn odd_widths_become_even_and_shift_neighbours() {
        let geos = [g(0, 0, 1023, 768, 1), g(1023, 0, 1024, 768, 1)];
        let p = plan_for(&mm(), &geos, 0).unwrap();
        assert_eq!(p.specs[0].width, 1024);
        assert_eq!(p.specs[1].x, 1024);
        assert_eq!(p.desktop, (2048, 768));
        let span = plan_for(
            &ConnectionSettings {
                span_monitors: true,
                ..ConnectionSettings::default()
            },
            &geos,
            0,
        )
        .unwrap();
        assert_eq!(span.specs[0].width, 2048);
    }

    #[test]
    fn more_than_sixteen_keeps_primary_and_nearest() {
        let geos: Vec<Geometry> = (0..20).map(|i| g(i * 100, 0, 100, 100, 1)).collect();
        let p = plan_for(&mm(), &geos, 10).unwrap();
        assert_eq!(p.specs.len(), 16);
        assert!(p.slots.iter().any(|s| s.index == Some(10) && s.is_primary));
        assert!(!p.slots.iter().any(|s| s.index == Some(0)));
    }

    #[test]
    fn empty_selection_falls_back_to_all() {
        let geos = [g(0, 0, 1024, 768, 1), g(1024, 0, 1024, 768, 1)];
        let mut s = mm();
        s.selected_monitors = "7".into();
        assert_eq!(plan_for(&s, &geos, 0).unwrap().slots.len(), 2);
    }

    #[test]
    fn selection_filters_and_moves_primary() {
        let geos = [
            g(0, 0, 1000, 800, 1),
            g(1000, 0, 1000, 800, 1),
            g(2000, 0, 1000, 800, 1),
        ];
        let mut s = mm();
        s.selected_monitors = "1,2".into();
        let p = plan_for(&s, &geos, 0).unwrap();
        assert_eq!(p.slots.len(), 2);
        assert_eq!(p.slots[0].index, Some(1));
        assert!(p.slots[0].is_primary, "first selected becomes primary");
        assert_eq!(p.specs[0].x, 0);
        assert_eq!(p.specs[1].x, 1000);
        assert_eq!(p.desktop, (2000, 800));
    }

    #[test]
    fn span_sends_one_union_monitor_but_keeps_windows() {
        let geos = [g(0, 0, 1024, 768, 1), g(1024, 0, 1024, 768, 1)];
        let s = ConnectionSettings {
            span_monitors: true,
            ..ConnectionSettings::default()
        };
        let p = plan_for(&s, &geos, 0).unwrap();
        assert_eq!(p.specs.len(), 1);
        assert_eq!((p.specs[0].width, p.specs[0].height), (2048, 768));
        assert_eq!(p.slots.len(), 2);
    }

    #[test]
    fn single_monitor_mode_has_no_plan() {
        let geos = [g(0, 0, 1024, 768, 1)];
        assert!(plan_for(&ConnectionSettings::default(), &geos, 0).is_none());
        assert!(plan_for(&mm(), &[], 0).is_none());
    }

    #[test]
    fn views_are_clamped_after_a_smaller_desktop() {
        let geos = [g(0, 0, 1024, 768, 1), g(1024, 0, 1024, 768, 1)];
        let p = plan_for(&mm(), &geos, 0).unwrap();
        let v = p.views_for((1500, 768));
        assert_eq!(
            v[0],
            Rect {
                x: 0,
                y: 0,
                w: 1024,
                h: 768
            }
        );
        assert_eq!(
            v[1],
            Rect {
                x: 1024,
                y: 0,
                w: 476,
                h: 768
            }
        );
        let tiny = clamp_view(
            Rect {
                x: 5000,
                y: 0,
                w: 10,
                h: 10,
            },
            (100, 100),
        );
        assert_eq!((tiny.x, tiny.w), (99, 1));
    }
}
