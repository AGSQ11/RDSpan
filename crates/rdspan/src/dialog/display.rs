//! Display tab: size slider, multi-monitor, colors, connection bar.

use std::cell::Cell;
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{self as gtk, gdk};
use rdspan_core::settings::{ColorDepth, ConnectionSettings, ScreenMode};

use super::mapping::{SizeStep, step_index_for, step_text, steps_for_monitor};
use crate::ui_util::{check, dropdown, hint_label, page, section};

struct State {
    steps: Vec<SizeStep>,
    custom: Cell<Option<(u32, u32)>>,
    dirty: Cell<bool>,
    updating: Cell<bool>,
}

/// Widgets of the Display tab.
pub struct DisplayTab {
    /// The tab page.
    pub page: gtk::Box,
    scale: gtk::Scale,
    size_value: gtk::Label,
    multimon: gtk::CheckButton,
    colors: gtk::DropDown,
    conn_bar: gtk::CheckButton,
    state: Rc<State>,
}

/// Size of the first (primary) monitor in logical pixels.
pub fn primary_monitor_size() -> (u32, u32) {
    gdk::Display::default()
        .and_then(|d| d.monitors().item(0))
        .and_then(|m| m.downcast::<gdk::Monitor>().ok())
        .map(|m| {
            let g = m.geometry();
            (g.width().max(0) as u32, g.height().max(0) as u32)
        })
        .unwrap_or((1920, 1080))
}

const DEPTHS: [ColorDepth; 4] = [
    ColorDepth::Bpp15,
    ColorDepth::Bpp16,
    ColorDepth::Bpp24,
    ColorDepth::Bpp32,
];

impl DisplayTab {
    /// Build the tab for a primary monitor of the given size.
    pub fn new(monitor: (u32, u32)) -> Self {
        let steps = steps_for_monitor(monitor);
        let last = (steps.len() - 1) as f64;
        let state = Rc::new(State {
            steps,
            custom: Cell::new(None),
            dirty: Cell::new(false),
            updating: Cell::new(false),
        });

        let (disp_frame, disp) = section("Display configuration");
        disp.append(&hint_label(
            "Choose the size of your remote desktop. Drag the slider all the way to the right to use the full screen.",
        ));
        let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, last, 1.0);
        scale.set_draw_value(false);
        scale.set_round_digits(0);
        scale.set_hexpand(true);
        for i in 0..state.steps.len() {
            scale.add_mark(i as f64, gtk::PositionType::Bottom, None);
        }
        scale.update_property(&[gtk::accessible::Property::Label("Remote desktop size")]);
        let ends = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        let small = gtk::Label::new(Some("Small"));
        small.add_css_class("dim-label");
        let large = gtk::Label::new(Some("Large"));
        large.add_css_class("dim-label");
        large.set_hexpand(true);
        large.set_xalign(1.0);
        ends.append(&small);
        ends.append(&large);
        disp.append(&scale);
        disp.append(&ends);
        disp.append(&hint_label(
            "The remote session will use the following size:",
        ));
        let size_value = gtk::Label::new(None);
        size_value.set_xalign(0.0);
        size_value.add_css_class("heading");
        disp.append(&size_value);
        let multimon = check("_Use all my monitors for the remote session");
        disp.append(&multimon);

        let (col_frame, col) = section("Colors");
        col.append(&hint_label("Choose the color depth of the remote session."));
        let colors = dropdown(&[
            "High Color (15 bit)",
            "High Color (16 bit)",
            "True Color (24 bit)",
            "Highest Quality (32 bit)",
        ]);
        colors.update_property(&[gtk::accessible::Property::Label("Color depth")]);
        col.append(&colors);

        let conn_bar = check("Display the connection _bar when I use the full screen");

        let page = page();
        page.append(&disp_frame);
        page.append(&col_frame);
        page.append(&conn_bar);

        let st = state.clone();
        let label = size_value.clone();
        scale.connect_value_changed(move |s| {
            let i = s.value().round() as usize;
            if let Some(step) = st.steps.get(i) {
                label.set_text(&step_text(*step));
            }
            if !st.updating.get() {
                st.dirty.set(true);
            }
        });
        size_value.set_text(&step_text(SizeStep::FullScreen));

        Self {
            page,
            scale,
            size_value,
            multimon,
            colors,
            conn_bar,
            state,
        }
    }

    /// Load widget state from settings.
    pub fn apply(&self, s: &ConnectionSettings) {
        let st = &self.state;
        st.updating.set(true);
        let (i, custom) =
            step_index_for(&st.steps, s.screen_mode, s.desktop_width, s.desktop_height);
        self.scale.set_value(i as f64);
        st.custom.set(custom);
        st.dirty.set(false);
        st.updating.set(false);
        let text = match custom {
            Some((w, h)) => step_text(SizeStep::Size(w, h)),
            None => step_text(st.steps[i]),
        };
        self.size_value.set_text(&text);
        self.multimon.set_active(s.use_multimon);
        let di = DEPTHS.iter().position(|d| *d == s.session_bpp).unwrap_or(3);
        self.colors.set_selected(di as u32);
        self.conn_bar.set_active(s.display_connection_bar);
    }

    /// Write widget state into settings.
    pub fn write(&self, s: &mut ConnectionSettings) {
        let st = &self.state;
        match (st.custom.get(), st.dirty.get()) {
            (Some((w, h)), false) => {
                s.screen_mode = ScreenMode::Windowed;
                s.desktop_width = Some(w);
                s.desktop_height = Some(h);
            }
            _ => match st.steps.get(self.scale.value().round() as usize) {
                Some(SizeStep::Size(w, h)) => {
                    s.screen_mode = ScreenMode::Windowed;
                    s.desktop_width = Some(*w);
                    s.desktop_height = Some(*h);
                    s.desktop_size_id = None;
                }
                _ => s.screen_mode = ScreenMode::FullScreen,
            },
        }
        s.use_multimon = self.multimon.is_active();
        s.session_bpp = DEPTHS
            .get(self.colors.selected() as usize)
            .copied()
            .unwrap_or_default();
        s.display_connection_bar = self.conn_bar.is_active();
    }
}
