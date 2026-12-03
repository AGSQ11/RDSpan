//! Sub dialogs: remote audio, local devices ("More...") and RD Gateway.
//!
//! They edit the shared `state` (a [`ConnectionSettings`] owned by the main
//! dialog) only when OK is pressed.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{self as gtk};
use rdspan_core::engine::devices::{DeviceKind, UNSUPPORTED_TOOLTIP, unsupported_devices};
use rdspan_core::settings::{
    AudioCaptureMode, AudioMode, ConnectionSettings, GatewayCredentialsSource,
};

use super::mapping::{
    GatewayChoice, MountInfo, drives_from_selection, gateway_choice, gateway_settings, keep_or,
    selection_from_drives,
};
use crate::ui_util::{check, dropdown, hint_label, mnemonic_label, modal_dialog, section};

type State = Rc<RefCell<ConnectionSettings>>;

fn radio(text: &str, group: Option<&gtk::CheckButton>) -> gtk::CheckButton {
    let r = gtk::CheckButton::with_mnemonic(text);
    if let Some(g) = group {
        r.set_group(Some(g));
    }
    r
}

fn column(spacing: i32) -> gtk::Box {
    gtk::Box::new(gtk::Orientation::Vertical, spacing)
}

/// "Remote audio" settings dialog.
pub fn audio_dialog(parent: &gtk::Window, state: State) {
    let body = column(8);
    let (mode, cap) = {
        let s = state.borrow();
        (s.audio_mode, s.audio_capture_mode)
    };

    let head = gtk::Label::new(Some("Remote audio playback:"));
    head.set_xalign(0.0);
    body.append(&head);
    let local = radio("_Play on this computer", None);
    let none = radio("Do _not play", Some(&local));
    let remote = radio("Play on _remote computer", Some(&local));
    for (r, m) in [
        (&local, AudioMode::PlayLocal),
        (&none, AudioMode::DoNotPlay),
        (&remote, AudioMode::PlayRemote),
    ] {
        r.set_margin_start(12);
        r.set_active(m == mode);
        body.append(r);
    }

    let head = gtk::Label::new(Some("Remote audio recording:"));
    head.set_xalign(0.0);
    head.set_margin_top(8);
    body.append(&head);
    let rec = radio("Record _from this computer", None);
    let norec = radio("Do not r_ecord", Some(&rec));
    for r in [&rec, &norec] {
        r.set_margin_start(12);
        body.append(r);
    }
    rec.set_active(cap == AudioCaptureMode::Enabled);
    norec.set_active(cap != AudioCaptureMode::Enabled);

    modal_dialog(parent, "Remote audio", &body, move || {
        let mut s = state.borrow_mut();
        s.audio_mode = if none.is_active() {
            AudioMode::DoNotPlay
        } else if remote.is_active() {
            AudioMode::PlayRemote
        } else {
            AudioMode::PlayLocal
        };
        s.audio_capture_mode = if rec.is_active() {
            AudioCaptureMode::Enabled
        } else {
            AudioCaptureMode::Disabled
        };
        true
    });
}

/// Make `parent` mirror `children` (checked when all are, inconsistent when
/// some are) and toggle all of them when clicked.
fn link_parent(parent: &gtk::CheckButton, children: Vec<gtk::CheckButton>) {
    let guard = Rc::new(Cell::new(false));
    let refresh = {
        let (parent, children, guard) = (parent.clone(), children.clone(), guard.clone());
        move || {
            guard.set(true);
            let on = children.iter().filter(|c| c.is_active()).count();
            parent.set_inconsistent(on != 0 && on != children.len());
            parent.set_active(on == children.len() && on > 0);
            guard.set(false);
        }
    };
    for c in &children {
        let r = refresh.clone();
        let g = guard.clone();
        c.connect_toggled(move |_| {
            if !g.get() {
                r();
            }
        });
    }
    let (kids, g) = (children, guard);
    parent.connect_toggled(move |p| {
        if g.get() {
            return;
        }
        g.set(true);
        p.set_inconsistent(false);
        for c in &kids {
            c.set_active(p.is_active());
        }
        g.set(false);
    });
    refresh();
}

fn expander(parent: &gtk::CheckButton, children: &[&gtk::CheckButton]) -> gtk::Expander {
    let exp = gtk::Expander::new(None);
    exp.set_label_widget(Some(parent));
    exp.set_expanded(true);
    let inner = column(4);
    inner.set_margin_start(24);
    inner.set_margin_top(4);
    for c in children {
        inner.append(*c);
    }
    exp.set_child(Some(&inner));
    exp
}

fn mount_label(m: &MountInfo) -> String {
    if m.path == m.device || m.device.is_empty() {
        m.path.clone()
    } else {
        format!("{} ({})", m.path, m.device)
    }
}

/// Redirectable local storage: `/proc/mounts` on Linux.
#[cfg(target_os = "linux")]
fn local_mounts() -> Vec<MountInfo> {
    std::fs::read_to_string("/proc/mounts")
        .map(|c| super::mapping::parse_mounts(&c))
        .unwrap_or_default()
}

/// Redirectable local storage elsewhere: the existing drive letters `A:\` to `Z:\`
/// (Windows; on other systems nothing is found).
#[cfg(not(target_os = "linux"))]
fn local_mounts() -> Vec<MountInfo> {
    ('A'..='Z')
        .map(|l| format!("{l}:\\"))
        .filter(|p| std::fs::read_dir(p).is_ok())
        .map(|path| MountInfo {
            path,
            device: String::new(),
            fstype: String::new(),
        })
        .collect()
}

/// "Local devices and resources" detail dialog (the "More..." button).
pub fn more_dialog(parent: &gtk::Window, state: State) {
    let base = state.borrow().clone();
    let tree = column(6);

    let smart = check("S_mart cards or Windows Hello for Business");
    smart.set_active(base.redirect_smartcards);
    let ports = check("Po_rts");
    ports.set_active(base.redirect_comports);
    // Disabled (value kept, so saving changes nothing) where the platform cannot redirect
    // the device; the list is empty on Unix.
    let unsupported = unsupported_devices();
    for (kind, w) in [
        (DeviceKind::SmartCards, &smart),
        (DeviceKind::SerialPorts, &ports),
    ] {
        if unsupported.contains(&kind) {
            w.set_sensitive(false);
            w.set_tooltip_text(Some(UNSUPPORTED_TOOLTIP));
        }
    }
    tree.append(&smart);
    tree.append(&ports);

    // Drives: real mounts plus any configured path that is not mounted here.
    let (selected, dyn_drives, all) = selection_from_drives(&base.drives_to_redirect);
    let mut mounts = local_mounts();
    for p in &selected {
        if !mounts.iter().any(|m| &m.path == p) {
            mounts.push(MountInfo {
                path: p.clone(),
                device: String::new(),
                fstype: String::new(),
            });
        }
    }
    let drives_parent = check("_Drives");
    let mut drive_checks: Vec<(String, gtk::CheckButton)> = Vec::new();
    for m in &mounts {
        let c = gtk::CheckButton::with_label(&mount_label(m));
        c.set_active(all || selected.contains(&m.path));
        drive_checks.push((m.path.clone(), c));
    }
    let later_drives = check("Drives that I plug in _later");
    later_drives.set_active(dyn_drives);
    let mut kids: Vec<&gtk::CheckButton> = drive_checks.iter().map(|(_, c)| c).collect();
    kids.push(&later_drives);
    tree.append(&expander(&drives_parent, &kids));
    link_parent(&drives_parent, kids.iter().map(|c| (*c).clone()).collect());

    // Plug and Play devices.
    let pnp = check("Other supported _Plug and Play (PnP) devices");
    let cameras = check("_Video capture devices");
    cameras.set_active(!base.cameras_to_redirect.is_empty());
    let later_dev = check("Devices that I plug in lat_er");
    let base_dyn = base.devices_to_redirect.contains("DynamicDevices");
    later_dev.set_active(base_dyn);
    tree.append(&expander(&pnp, &[&cameras, &later_dev]));
    link_parent(&pnp, vec![cameras.clone(), later_dev.clone()]);

    let scroll = gtk::ScrolledWindow::builder()
        .child(&tree)
        .min_content_width(420)
        .min_content_height(300)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .build();
    let frame = gtk::Frame::new(None);
    frame.set_child(Some(&scroll));
    let content = column(8);
    content.append(&hint_label(
        "Choose the devices and resources on this computer that you want to use in your remote session.",
    ));
    content.append(&frame);

    modal_dialog(parent, "Local devices and resources", &content, move || {
        let mut s = state.borrow_mut();
        s.redirect_smartcards = smart.is_active();
        s.redirect_comports = ports.is_active();
        let chosen: Vec<String> = drive_checks
            .iter()
            .filter(|(_, c)| c.is_active())
            .map(|(p, _)| p.clone())
            .collect();
        s.drives_to_redirect =
            drives_from_selection(&chosen, drive_checks.len(), later_drives.is_active());
        if cameras.is_active() == s.cameras_to_redirect.is_empty() {
            s.cameras_to_redirect = if cameras.is_active() {
                "*".into()
            } else {
                String::new()
            };
        }
        if later_dev.is_active() != base_dyn {
            s.devices_to_redirect = if later_dev.is_active() {
                "DynamicDevices".into()
            } else {
                String::new()
            };
        }
        true
    });
}

fn cred_index(c: GatewayCredentialsSource) -> u32 {
    match c {
        GatewayCredentialsSource::NtlmPassword => 1,
        GatewayCredentialsSource::SmartCard => 2,
        _ => 0,
    }
}

fn cred_from_index(i: u32) -> GatewayCredentialsSource {
    match i {
        1 => GatewayCredentialsSource::NtlmPassword,
        2 => GatewayCredentialsSource::SmartCard,
        _ => GatewayCredentialsSource::AskLater,
    }
}

/// "RD Gateway Server Settings" dialog.
pub fn gateway_dialog(parent: &gtk::Window, state: State) {
    let base = state.borrow().clone();
    let choice = gateway_choice(base.gateway_profile_usage_method, base.gateway_usage_method);

    let (conn_frame, conn) = section("Connection settings");
    let auto = radio("_Automatically detect RD Gateway server settings", None);
    let these = radio("_Use these RD Gateway server settings:", Some(&auto));
    let never = radio("_Do not use an RD Gateway server", Some(&auto));

    let grid = gtk::Grid::builder()
        .column_spacing(12)
        .row_spacing(6)
        .margin_start(24)
        .build();
    let server = gtk::Entry::builder()
        .hexpand(true)
        .text(&base.gateway_hostname)
        .build();
    let method = dropdown(&[
        "Allow me to select later",
        "Ask for password (NTLM)",
        "Smart card",
    ]);
    method.set_selected(cred_index(base.gateway_credentials_source));
    grid.attach(&mnemonic_label("_Server name:", &server), 0, 0, 1, 1);
    grid.attach(&server, 1, 0, 1, 1);
    let server_err = gtk::Label::new(Some("Enter the RD Gateway server name."));
    server_err.set_xalign(0.0);
    server_err.add_css_class("error");
    server_err.set_visible(false);
    grid.attach(&server_err, 1, 3, 1, 1);
    grid.attach(&mnemonic_label("_Logon method:", &method), 0, 1, 1, 1);
    grid.attach(&method, 1, 1, 1, 1);
    let bypass = check("_Bypass RD Gateway server for local addresses");
    grid.attach(&bypass, 0, 2, 2, 1);

    match choice {
        GatewayChoice::Auto => auto.set_active(true),
        GatewayChoice::UseThese { bypass_local } => {
            these.set_active(true);
            bypass.set_active(bypass_local);
        }
        GatewayChoice::DoNotUse => never.set_active(true),
    }
    let details = [
        server.clone().upcast::<gtk::Widget>(),
        method.clone().upcast(),
        bypass.clone().upcast(),
    ];
    let sync = {
        let these = these.clone();
        move || {
            for w in &details {
                w.set_sensitive(these.is_active());
            }
        }
    };
    sync();
    these.connect_toggled(move |_| sync());

    conn.append(&auto);
    conn.append(&these);
    conn.append(&grid);
    conn.append(&never);

    let (logon_frame, logon) = section("Logon settings");
    let shown_user = if base.username.is_empty() {
        "None specified".to_string()
    } else {
        super::mapping::join_user(&base.domain, &base.username)
    };
    let user = gtk::Label::new(Some(&format!("User name: {shown_user}")));
    user.set_xalign(0.0);
    logon.append(&user);
    let once = check("Use my RD _Gateway credentials for the remote computer");
    once.set_active(base.prompt_credential_once);
    logon.append(&once);

    let err = server_err.clone();
    server.connect_changed(move |_| err.set_visible(false));
    let content = column(12);
    content.append(&conn_frame);
    content.append(&logon_frame);

    modal_dialog(parent, "RD Gateway Server Settings", &content, move || {
        let c = if never.is_active() {
            GatewayChoice::DoNotUse
        } else if these.is_active() {
            GatewayChoice::UseThese {
                bypass_local: bypass.is_active(),
            }
        } else {
            GatewayChoice::Auto
        };
        let host = server.text().trim().to_string();
        if matches!(c, GatewayChoice::UseThese { .. }) && host.is_empty() {
            server_err.set_visible(true);
            server.grab_focus();
            return false;
        }
        let mut s = state.borrow_mut();
        (s.gateway_usage_method, s.gateway_profile_usage_method) =
            gateway_settings(c, s.gateway_usage_method);
        s.gateway_hostname = host;
        s.gateway_credentials_source = keep_or(
            method.selected(),
            s.gateway_credentials_source,
            cred_index,
            cred_from_index,
        );
        s.prompt_credential_once = once.is_active();
        true
    });
}
