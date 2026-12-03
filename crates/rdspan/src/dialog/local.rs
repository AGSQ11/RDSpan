//! Local Resources tab.

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{self as gtk};
use rdspan_core::engine::devices::{DeviceKind, UNSUPPORTED_TOOLTIP, unsupported_devices};
use rdspan_core::settings::{ConnectionSettings, KeyboardHook};

use super::mapping::keep_or;
use super::sub;
use crate::ui_util::{check, dropdown, hint_label, page, parent_window, section};

/// Widgets of the Local Resources tab.
pub struct LocalTab {
    /// The tab page.
    pub page: gtk::Box,
    keyboard: gtk::DropDown,
    printers: gtk::CheckButton,
    clipboard: gtk::CheckButton,
}

fn hook_index(h: KeyboardHook) -> u32 {
    match h {
        KeyboardHook::Local => 0,
        KeyboardHook::Remote => 1,
        KeyboardHook::FullScreenOnly | KeyboardHook::RemoteApp => 2,
    }
}

fn hook_from_index(i: u32) -> KeyboardHook {
    match i {
        0 => KeyboardHook::Local,
        1 => KeyboardHook::Remote,
        _ => KeyboardHook::FullScreenOnly,
    }
}

impl LocalTab {
    /// Build the tab. `state` holds the settings owned by the sub dialogs.
    pub fn new(state: Rc<RefCell<ConnectionSettings>>) -> Self {
        let (audio_frame, audio) = section("Remote audio");
        audio.append(&hint_label("Configure remote audio settings."));
        let audio_btn = gtk::Button::with_mnemonic("_Settings...");
        audio_btn.set_halign(gtk::Align::Start);
        audio.append(&audio_btn);

        let (kb_frame, kb) = section("Keyboard");
        kb.append(&hint_label("Apply Windows key combinations:"));
        let keyboard = dropdown(&[
            "On this computer",
            "On the remote computer",
            "Only when using the full screen",
        ]);
        kb.append(&keyboard);
        let ex = gtk::Label::new(Some("Example: ALT+TAB"));
        ex.set_xalign(0.0);
        ex.add_css_class("dim-label");
        kb.append(&ex);

        let (dev_frame, dev) = section("Local devices and resources");
        dev.append(&hint_label(
            "Choose the devices and resources that you want to use in your remote session.",
        ));
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        let printers = check("Prin_ters");
        let clipboard = check("C_lipboard");
        row.append(&printers);
        row.append(&clipboard);
        dev.append(&row);
        // Disabled (value kept, so saving changes nothing) where the platform cannot
        // redirect printers.
        if unsupported_devices().contains(&DeviceKind::Printers) {
            printers.set_sensitive(false);
            printers.set_tooltip_text(Some(UNSUPPORTED_TOOLTIP));
        }
        let more = gtk::Button::with_mnemonic("Mo_re...");
        more.set_halign(gtk::Align::Start);
        dev.append(&more);

        let page = page();
        page.append(&audio_frame);
        page.append(&kb_frame);
        page.append(&dev_frame);

        let st = state.clone();
        audio_btn.connect_clicked(move |b| {
            if let Some(w) = parent_window(b) {
                sub::audio_dialog(&w, st.clone());
            }
        });
        let st = state;
        more.connect_clicked(move |b| {
            if let Some(w) = parent_window(b) {
                sub::more_dialog(&w, st.clone());
            }
        });

        Self {
            page,
            keyboard,
            printers,
            clipboard,
        }
    }

    /// Load widget state from settings.
    pub fn apply(&self, s: &ConnectionSettings) {
        self.keyboard.set_selected(hook_index(s.keyboard_hook));
        self.printers.set_active(s.redirect_printers);
        self.clipboard.set_active(s.redirect_clipboard);
    }

    /// Write widget state into settings.
    pub fn write(&self, s: &mut ConnectionSettings) {
        s.keyboard_hook = keep_or(
            self.keyboard.selected(),
            s.keyboard_hook,
            hook_index,
            hook_from_index,
        );
        s.redirect_printers = self.printers.is_active();
        s.redirect_clipboard = self.clipboard.is_active();
    }
}
