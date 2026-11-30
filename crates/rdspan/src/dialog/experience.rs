//! Experience tab: connection speed presets and performance options.

use std::cell::Cell;
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{self as gtk};
use rdspan_core::settings::{ConnectionSettings, ConnectionType};

use super::mapping::{PerfFlags, connection_type_from_index, connection_type_index, preset_flags};
use crate::ui_util::{check, dropdown, hint_label, page, section};

/// The six preset-controlled check boxes.
#[derive(Clone)]
struct Checks {
    background: gtk::CheckButton,
    font: gtk::CheckButton,
    composition: gtk::CheckButton,
    drag: gtk::CheckButton,
    anims: gtk::CheckButton,
    themes: gtk::CheckButton,
}

impl Checks {
    fn set(&self, f: PerfFlags) {
        self.background.set_active(f.background);
        self.font.set_active(f.font_smoothing);
        self.composition.set_active(f.composition);
        self.drag.set_active(f.window_drag);
        self.anims.set_active(f.menu_anims);
        self.themes.set_active(f.themes);
    }

    fn get(&self) -> PerfFlags {
        PerfFlags {
            background: self.background.is_active(),
            font_smoothing: self.font.is_active(),
            composition: self.composition.is_active(),
            window_drag: self.drag.is_active(),
            menu_anims: self.anims.is_active(),
            themes: self.themes.is_active(),
        }
    }

    fn set_sensitive(&self, on: bool) {
        for c in [
            &self.background,
            &self.font,
            &self.composition,
            &self.drag,
            &self.anims,
            &self.themes,
        ] {
            c.set_sensitive(on);
        }
    }
}

/// Widgets of the Experience tab.
pub struct ExperienceTab {
    /// The tab page.
    pub page: gtk::Box,
    speed: gtk::DropDown,
    checks: Checks,
    bitmap_cache: gtk::CheckButton,
    reconnect: gtk::CheckButton,
    updating: Rc<Cell<bool>>,
}

impl ExperienceTab {
    /// Build the tab.
    pub fn new() -> Self {
        let (frame, body) = section("Performance");
        body.append(&hint_label(
            "Choose your connection speed to optimize performance.",
        ));
        let speed = dropdown(&[
            "Modem (56 kbps)",
            "Low-speed broadband (256 kbps - 2 Mbps)",
            "Satellite (2 Mbps - 16 Mbps with high latency)",
            "High-speed broadband (2 Mbps - 10 Mbps)",
            "WAN (10 Mbps or higher with high latency)",
            "LAN (10 Mbps or higher)",
            "Detect connection quality automatically",
        ]);
        speed.update_property(&[gtk::accessible::Property::Label("Connection speed")]);
        body.append(&speed);
        body.append(&hint_label("Allow the following:"));
        let checks = Checks {
            background: check("Desktop _background"),
            font: check("_Font smoothing"),
            composition: check("Deskto_p composition"),
            drag: check("Show _window contents while dragging"),
            anims: check("Menu and window _animation"),
            themes: check("_Visual styles"),
        };
        let bitmap_cache = check("Persistent bitmap _caching");
        for c in [
            &checks.background,
            &checks.font,
            &checks.composition,
            &checks.drag,
            &checks.anims,
            &checks.themes,
            &bitmap_cache,
        ] {
            body.append(c);
        }
        let reconnect = check("_Reconnect if the connection is dropped");

        let page = page();
        page.append(&frame);
        page.append(&reconnect);

        let updating = Rc::new(Cell::new(false));
        let (u, c) = (updating.clone(), checks.clone());
        speed.connect_selected_notify(move |d| {
            let t = connection_type_from_index(d.selected());
            c.set_sensitive(t != ConnectionType::AutoDetect);
            // Presets apply on user-driven changes only; auto detect keeps
            // the current boxes (greyed).
            if !u.get() && t != ConnectionType::AutoDetect {
                c.set(preset_flags(t));
            }
        });

        Self {
            page,
            speed,
            checks,
            bitmap_cache,
            reconnect,
            updating,
        }
    }

    /// Load widget state from settings.
    pub fn apply(&self, s: &ConnectionSettings) {
        self.updating.set(true);
        self.speed
            .set_selected(connection_type_index(s.connection_type));
        self.updating.set(false);
        self.checks
            .set_sensitive(s.connection_type != ConnectionType::AutoDetect);
        // Always the stored flags, also for auto detect (shown greyed).
        self.checks.set(PerfFlags {
            background: !s.disable_wallpaper,
            font_smoothing: s.allow_font_smoothing,
            composition: s.allow_desktop_composition,
            window_drag: !s.disable_full_window_drag,
            menu_anims: !s.disable_menu_anims,
            themes: !s.disable_themes,
        });
        self.bitmap_cache.set_active(s.bitmap_cache_persist_enable);
        self.reconnect.set_active(s.autoreconnection_enabled);
    }

    /// Write widget state into settings.
    pub fn write(&self, s: &mut ConnectionSettings) {
        s.connection_type = connection_type_from_index(self.speed.selected());
        let f = self.checks.get();
        s.disable_wallpaper = !f.background;
        s.allow_font_smoothing = f.font_smoothing;
        s.allow_desktop_composition = f.composition;
        s.disable_full_window_drag = !f.window_drag;
        s.disable_menu_anims = !f.menu_anims;
        s.disable_themes = !f.themes;
        s.bitmap_cache_persist_enable = self.bitmap_cache.is_active();
        s.autoreconnection_enabled = self.reconnect.is_active();
    }
}
