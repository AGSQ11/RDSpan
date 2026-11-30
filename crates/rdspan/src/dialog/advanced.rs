//! Advanced tab: server authentication and RD Gateway.

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{self as gtk};
use rdspan_core::settings::{AuthenticationLevel, ConnectionSettings};

use super::mapping::keep_or;
use super::sub;
use crate::ui_util::{dropdown, hint_label, page, parent_window, section};

/// Widgets of the Advanced tab.
pub struct AdvancedTab {
    /// The tab page.
    pub page: gtk::Box,
    auth: gtk::DropDown,
}

fn auth_index(a: AuthenticationLevel) -> u32 {
    match a {
        AuthenticationLevel::ConnectWithoutWarning => 0,
        AuthenticationLevel::Warn | AuthenticationLevel::NoRequirement => 1,
        AuthenticationLevel::DoNotConnect => 2,
    }
}

fn auth_from_index(i: u32) -> AuthenticationLevel {
    match i {
        0 => AuthenticationLevel::ConnectWithoutWarning,
        2 => AuthenticationLevel::DoNotConnect,
        _ => AuthenticationLevel::Warn,
    }
}

impl AdvancedTab {
    /// Build the tab. `state` holds the settings owned by the gateway dialog.
    pub fn new(state: Rc<RefCell<ConnectionSettings>>) -> Self {
        let (auth_frame, body) = section("Server authentication");
        body.append(&hint_label(
            "Server authentication verifies that you are connecting to the intended remote computer. The strength of the verification required to connect is determined by your system security policy.",
        ));
        body.append(&hint_label("If server authentication fails:"));
        let auth = dropdown(&["Connect and don't warn me", "Warn me", "Do not connect"]);
        auth.update_property(&[gtk::accessible::Property::Label(
            "If server authentication fails",
        )]);
        body.append(&auth);

        let (gw_frame, gw) = section("Connect from anywhere");
        gw.append(&hint_label(
            "Configure settings to connect through Remote Desktop Gateway when I am working remotely.",
        ));
        let btn = gtk::Button::with_mnemonic("Se_ttings...");
        btn.set_halign(gtk::Align::Start);
        gw.append(&btn);
        btn.connect_clicked(move |b| {
            if let Some(w) = parent_window(b) {
                sub::gateway_dialog(&w, state.clone());
            }
        });

        let page = page();
        page.append(&auth_frame);
        page.append(&gw_frame);
        Self { page, auth }
    }

    /// Load widget state from settings.
    pub fn apply(&self, s: &ConnectionSettings) {
        self.auth.set_selected(auth_index(s.authentication_level));
    }

    /// Write widget state into settings.
    pub fn write(&self, s: &mut ConnectionSettings) {
        s.authentication_level = keep_or(
            self.auth.selected(),
            s.authentication_level,
            auth_index,
            auth_from_index,
        );
    }
}
