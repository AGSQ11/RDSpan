//! General tab: logon settings and saved connection settings.

use gtk4::prelude::*;
use gtk4::{self as gtk};
use rdspan_core::settings::{ConnectionSettings, DEFAULT_PORT};

use super::mapping::{join_user, split_user};
use crate::ui_util::{check, hint_label, mnemonic_label, page, section};

/// Widgets of the General tab.
pub struct GeneralTab {
    /// The tab page.
    pub page: gtk::Box,
    /// The "Logon settings" frame (moved into the banner area when options are hidden).
    pub logon_frame: gtk::Frame,
    /// Computer entry (host or host:port).
    pub computer: gtk::Entry,
    /// Inline validation error under the computer row.
    pub computer_error: gtk::Label,
    /// User name entry (`DOMAIN\user` or `user@domain`).
    pub username: gtk::Entry,
    /// "Always ask for credentials".
    pub ask_creds: gtk::CheckButton,
    /// Save button.
    pub save: gtk::Button,
    /// Save As button.
    pub save_as: gtk::Button,
    /// Open button.
    pub open: gtk::Button,
    mru_list: gtk::ListBox,
    mru_button: gtk::MenuButton,
}

impl GeneralTab {
    /// Build the tab.
    pub fn new() -> Self {
        let (logon_frame, logon) = section("Logon settings");
        logon.append(&hint_label("Enter the name of the remote computer."));

        let grid = gtk::Grid::builder()
            .column_spacing(12)
            .row_spacing(6)
            .build();
        let computer = gtk::Entry::builder()
            .hexpand(true)
            .activates_default(true)
            .build();
        let mru_button = gtk::MenuButton::new();
        mru_button.set_tooltip_text(Some("Recent computers"));
        let mru_list = gtk::ListBox::new();
        mru_list.set_selection_mode(gtk::SelectionMode::None);
        let pop = gtk::Popover::new();
        pop.set_child(Some(&mru_list));
        mru_button.set_popover(Some(&pop));
        let comp_box = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        comp_box.append(&computer);
        comp_box.append(&mru_button);
        grid.attach(&mnemonic_label("_Computer:", &computer), 0, 0, 1, 1);
        grid.attach(&comp_box, 1, 0, 1, 1);
        let computer_error = gtk::Label::new(None);
        computer_error.set_xalign(0.0);
        computer_error.add_css_class("error");
        computer_error.set_visible(false);
        grid.attach(&computer_error, 1, 1, 1, 1);
        let username = gtk::Entry::builder()
            .hexpand(true)
            .activates_default(true)
            .build();
        grid.attach(&mnemonic_label("_User name:", &username), 0, 2, 1, 1);
        grid.attach(&username, 1, 2, 1, 1);
        logon.append(&grid);
        logon.append(&hint_label(
            "You will be asked for credentials when you connect. To use saved credentials, clear the following check box.",
        ));
        let ask_creds = check("_Always ask for credentials");
        logon.append(&ask_creds);

        let (conn_frame, conn) = section("Connection settings");
        conn.append(&hint_label(
            "Save the current connection settings to an RDP file or open a saved connection.",
        ));
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let save = gtk::Button::with_mnemonic("_Save");
        let save_as = gtk::Button::with_mnemonic("Save _As...");
        let open = gtk::Button::with_mnemonic("_Open...");
        row.append(&save);
        row.append(&save_as);
        row.append(&open);
        conn.append(&row);

        let page = page();
        page.append(&logon_frame);
        page.append(&conn_frame);

        // Typing clears the inline error.
        let err = computer_error.clone();
        computer.connect_changed(move |_| err.set_visible(false));

        // Picking a recent computer fills the entry.
        let entry = computer.clone();
        let popover = pop.clone();
        mru_list.connect_row_activated(move |_, row| {
            if let Some(l) = row.child().and_downcast::<gtk::Label>() {
                entry.set_text(&l.text());
            }
            popover.popdown();
        });

        Self {
            page,
            logon_frame,
            computer,
            computer_error,
            username,
            ask_creds,
            save,
            save_as,
            open,
            mru_list,
            mru_button,
        }
    }

    /// Replace the recent computers list.
    pub fn set_mru(&self, items: &[String]) {
        while let Some(c) = self.mru_list.first_child() {
            self.mru_list.remove(&c);
        }
        for it in items {
            let l = gtk::Label::new(Some(it));
            l.set_xalign(0.0);
            l.set_margin_top(4);
            l.set_margin_bottom(4);
            l.set_margin_start(8);
            l.set_margin_end(8);
            self.mru_list.append(&l);
        }
        self.mru_button.set_sensitive(!items.is_empty());
    }

    /// Show an inline error under the computer field and focus it.
    pub fn show_computer_error(&self, text: &str) {
        self.computer_error.set_text(text);
        self.computer_error.set_visible(true);
        self.computer.grab_focus();
    }

    /// Load widget state from settings.
    pub fn apply(&self, s: &ConnectionSettings) {
        let shown = if s.port() != DEFAULT_PORT {
            s.host_port()
        } else {
            s.full_address.clone()
        };
        self.computer.set_text(&shown);
        self.username.set_text(&join_user(&s.domain, &s.username));
        self.ask_creds.set_active(s.prompt_for_credentials);
    }

    /// Write widget state into settings.
    pub fn write(&self, s: &mut ConnectionSettings) {
        s.set_full_address(self.computer.text().trim(), DEFAULT_PORT);
        let (domain, user) = split_user(&self.username.text());
        s.domain = domain;
        s.username = user;
        s.prompt_for_credentials = self.ask_creds.is_active();
    }
}
