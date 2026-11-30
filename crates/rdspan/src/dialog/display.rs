//! Display tab: size slider, multi-monitor, colors, connection bar.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{self as gtk, gdk};
use rdspan_core::settings::{ColorDepth, ConnectionSettings, ScreenMode};

use super::mapping::{SizeStep, keep_or, step_index_for, step_text, steps_for_monitor};
use crate::ui_util::{check, dropdown, hint_label, page, section};

struct State {
    steps: RefCell<Vec<SizeStep>>,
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

/// Size in physical pixels (geometry times scale factor) of `monitor`.
pub fn monitor_pixels(m: &gdk::Monitor) -> (u32, u32) {
    let g = m.geometry();
    let k = m.scale_factor().max(1);
    (
        (g.width() * k).max(0) as u32,
        (g.height() * k).max(0) as u32,
    )
}

/// Pixel size of the first monitor (used before a window exists).
pub fn primary_monitor_size() -> (u32, u32) {
    gdk::Display::default()
        .and_then(|d| d.monitors().item(0))
        .and_then(|m| m.downcast::<gdk::Monitor>().ok())
        .map(|m| monitor_pixels(&m))
        .unwrap_or((1920, 1080))
}

const DEPTHS: [ColorDepth; 4] = [
    ColorDepth::Bpp15,
    ColorDepth::Bpp16,
    ColorDepth::Bpp24,
    ColorDepth::Bpp32,
];

fn depth_index(d: ColorDepth) -> u32 {
    DEPTHS.iter().position(|x| *x == d).unwrap_or(3) as u32
}

fn depth_from_index(i: u32) -> ColorDepth {
    DEPTHS.get(i as usize).copied().unwrap_or_default()
}

impl DisplayTab {
    /// Build the tab for a primary monitor of the given size.
    pub fn new(monitor: (u32, u32)) -> Self {
        let steps = steps_for_monitor(monitor);
        let last = (steps.len() - 1) as f64;
        let count = steps.len();
        let state = Rc::new(State {
            steps: RefCell::new(steps),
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
        for i in 0..count {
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
            if let Some(step) = st.steps.borrow().get(i) {
                label.set_text(&step_text(*step));
            }
            if !st.updating.get() {
                st.dirty.set(true);
            }
        });
        size_value.set_text(&step_text(SizeStep::FullScreen));

        // A multi-monitor session always uses the full screen: grey the slider.
        let sc = scale.clone();
        multimon.connect_toggled(move |m| sc.set_sensitive(!m.is_active()));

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

    /// Re-filter the slider for a (new) monitor size, keeping the selection.
    pub fn set_monitor(&self, monitor: (u32, u32)) {
        let st = &self.state;
        let new = steps_for_monitor(monitor);
        if *st.steps.borrow() == new {
            return;
        }
        let old = st
            .steps
            .borrow()
            .get(self.scale.value().round() as usize)
            .copied();
        st.updating.set(true);
        self.scale.clear_marks();
        self.scale.set_range(0.0, (new.len() - 1) as f64);
        for i in 0..new.len() {
            self.scale
                .add_mark(i as f64, gtk::PositionType::Bottom, None);
        }
        let idx = match old {
            Some(SizeStep::Size(w, h)) => {
                step_index_for(&new, ScreenMode::Windowed, Some(w), Some(h)).0
            }
            _ => new.len() - 1,
        };
        *st.steps.borrow_mut() = new;
        self.scale.set_value(idx as f64);
        st.updating.set(false);
        if st.custom.get().is_none() {
            let step = st.steps.borrow()[idx];
            self.size_value.set_text(&step_text(step));
        }
    }

    /// Load widget state from settings.
    pub fn apply(&self, s: &ConnectionSettings) {
        let st = &self.state;
        st.updating.set(true);
        let steps = st.steps.borrow();
        let (i, custom) = step_index_for(&steps, s.screen_mode, s.desktop_width, s.desktop_height);
        self.scale.set_value(i as f64);
        st.custom.set(custom);
        st.dirty.set(false);
        st.updating.set(false);
        let text = match custom {
            Some((w, h)) => step_text(SizeStep::Size(w, h)),
            None => step_text(steps[i]),
        };
        self.size_value.set_text(&text);
        drop(steps);
        self.multimon.set_active(s.use_multimon);
        self.scale.set_sensitive(!s.use_multimon);
        self.colors.set_selected(depth_index(s.session_bpp));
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
            _ => match st.steps.borrow().get(self.scale.value().round() as usize) {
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
        s.session_bpp = keep_or(
            self.colors.selected(),
            s.session_bpp,
            depth_index,
            depth_from_index,
        );
        s.display_connection_bar = self.conn_bar.is_active();
    }
}
