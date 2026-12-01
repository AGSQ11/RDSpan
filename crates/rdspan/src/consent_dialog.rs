//! mstsc's "The publisher of this remote connection can't be identified"
//! dialog, shown before an unattended connect (.rdp file or `rdp://` URI)
//! that enables local resource redirection.

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{self as gtk};
use rdspan_core::app_state::{AppState, PersistencePolicy};
use rdspan_core::settings::{
    AudioCaptureMode, AuthenticationLevel, ConnectionSettings, RedirectDrives,
};

use crate::ui_util::{close_on_escape, hint_label, oneshot, section};

/// A local resource the remote computer may be allowed to reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resource {
    /// Disk drives.
    Drives,
    /// Clipboard.
    Clipboard,
    /// Printers.
    Printers,
    /// Smart cards.
    SmartCards,
    /// Serial ports.
    Ports,
    /// USB devices.
    Usb,
    /// Microphone.
    AudioCapture,
    /// Cameras.
    VideoCapture,
}

impl Resource {
    /// Check box label, as in mstsc.
    pub fn label(self) -> &'static str {
        match self {
            Self::Drives => "Drives",
            Self::Clipboard => "Clipboard",
            Self::Printers => "Printers",
            Self::SmartCards => "Smart cards",
            Self::Ports => "Ports",
            Self::Usb => "USB devices",
            Self::AudioCapture => "Audio capture (microphone)",
            Self::VideoCapture => "Video capture",
        }
    }

    const ALL: [Resource; 8] = [
        Self::Drives,
        Self::Clipboard,
        Self::Printers,
        Self::SmartCards,
        Self::Ports,
        Self::Usb,
        Self::AudioCapture,
        Self::VideoCapture,
    ];

    /// Whether the box starts ticked. Like mstsc: clipboard, printers and smart
    /// cards yes; drives, USB, microphone and camera no.
    pub fn default_on(self) -> bool {
        matches!(self, Self::Clipboard | Self::Printers | Self::SmartCards)
    }

    fn enabled(self, s: &ConnectionSettings) -> bool {
        match self {
            Self::Drives => s.drives_to_redirect != RedirectDrives::None,
            Self::Clipboard => s.redirect_clipboard,
            Self::Printers => s.redirect_printers,
            Self::SmartCards => s.redirect_smartcards,
            Self::Ports => s.redirect_comports,
            Self::Usb => !s.usb_devices_to_redirect.trim().is_empty(),
            Self::AudioCapture => s.audio_capture_mode == AudioCaptureMode::Enabled,
            Self::VideoCapture => !s.cameras_to_redirect.trim().is_empty(),
        }
    }

    fn disable(self, s: &mut ConnectionSettings) {
        match self {
            Self::Drives => s.drives_to_redirect = RedirectDrives::None,
            Self::Clipboard => s.redirect_clipboard = false,
            Self::Printers => s.redirect_printers = false,
            Self::SmartCards => s.redirect_smartcards = false,
            Self::Ports => s.redirect_comports = false,
            Self::Usb => s.usb_devices_to_redirect.clear(),
            Self::AudioCapture => s.audio_capture_mode = AudioCaptureMode::Disabled,
            Self::VideoCapture => s.cameras_to_redirect.clear(),
        }
    }
}

/// The redirections `settings` enables, in dialog order.
pub fn enabled_resources(settings: &ConnectionSettings) -> Vec<Resource> {
    Resource::ALL
        .into_iter()
        .filter(|r| r.enabled(settings))
        .collect()
}

/// Remove every redirection in `denied` from `settings`.
pub fn apply_denied(settings: &mut ConnectionSettings, denied: &[Resource]) {
    for r in denied {
        r.disable(settings);
    }
}

/// Where the connection settings came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// A `.rdp` file.
    File,
    /// An `rdp://` URI.
    Uri,
}

/// Program the server is asked to start (alternate shell or RemoteApp), if any.
pub fn program(s: &ConnectionSettings) -> Option<String> {
    if s.remote_application_mode && !s.remote_application_program.trim().is_empty() {
        return Some(format!(
            "RemoteApp: {}",
            s.remote_application_program.trim()
        ));
    }
    let sh = s.alternate_shell.trim();
    (!sh.is_empty()).then(|| format!("Shell: {sh}"))
}

/// RD Gateway host, if one is configured and used.
pub fn gateway(s: &ConnectionSettings) -> Option<&str> {
    let g = s.gateway_hostname.trim();
    (!g.is_empty()).then_some(g)
}

/// Whether the settings carry something the user should see before connecting
/// (a gateway, no server authentication, a program to start).
fn has_notable_target(s: &ConnectionSettings) -> bool {
    gateway(s).is_some()
        || s.authentication_level == AuthenticationLevel::ConnectWithoutWarning
        || program(s).is_some()
}

/// The `.rdp` file warning for authentication level 0, if it applies.
pub fn file_level0_warning(s: &ConnectionSettings, source: Source) -> Option<&'static str> {
    (source == Source::File && s.authentication_level == AuthenticationLevel::ConnectWithoutWarning)
        .then_some(
            "Warning: this file turns off server authentication (authentication level 0); \
             the computer's identity will not be checked.",
        )
}

/// "Don't ask again" key: `host:port`, so a trusted host on one port does not
/// cover another service on the same name.
pub fn trust_key(s: &ConnectionSettings) -> String {
    s.host_port()
}

/// Whether the dialog must be shown for `settings`.
pub fn needs_consent(settings: &ConnectionSettings, state: &AppState) -> bool {
    (!enabled_resources(settings).is_empty() || has_notable_target(settings))
        && !state.is_trusted_rdp_host(&trust_key(settings))
}

/// Run the consent flow. Returns the (possibly reduced) settings, or `None`
/// when the user cancels. Returns the settings untouched when no dialog is
/// needed. Stores "don't ask again" in `state`.
pub async fn review(
    app: &gtk::Application,
    settings: ConnectionSettings,
    source: Source,
    state: &Rc<RefCell<AppState>>,
) -> Option<ConnectionSettings> {
    if !needs_consent(&settings, &state.borrow()) {
        return Some(settings);
    }
    let _hold = app.hold();
    let host = settings.host_port();
    let resources = enabled_resources(&settings);
    let (tx, rx) = oneshot::<(Vec<Resource>, bool)>();
    let tx = Rc::new(RefCell::new(Some(tx)));

    let win = gtk::Window::builder()
        .application(app)
        .title("Remote Desktop Connection")
        .resizable(false)
        .build();
    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 12);
    vbox.set_margin_top(18);
    vbox.set_margin_bottom(18);
    vbox.set_margin_start(18);
    vbox.set_margin_end(18);
    let head = gtk::Label::new(None);
    head.set_markup(
        "<big><b>The publisher of this remote connection can't be identified. \
         Do you want to connect anyway?</b></big>",
    );
    head.set_wrap(true);
    head.set_max_width_chars(56);
    head.set_xalign(0.0);
    vbox.append(&head);
    vbox.append(&hint_label(
        "This remote connection could harm your local or remote computer. Do not connect \
         unless you know where this connection came from or have used it before.",
    ));
    let info = gtk::Grid::new();
    info.set_row_spacing(4);
    info.set_column_spacing(12);
    let mut rows: Vec<(&str, String)> = vec![
        ("Publisher:", "Unknown publisher".into()),
        ("Type:", "Remote Desktop Connection".into()),
        ("Remote computer:", host.clone()),
    ];
    if let Some(g) = gateway(&settings) {
        rows.push(("RD Gateway:", g.to_string()));
    }
    if settings.authentication_level == AuthenticationLevel::ConnectWithoutWarning {
        rows.push((
            "Authentication:",
            "level 0, no server authentication".into(),
        ));
    }
    if let Some(p) = program(&settings) {
        let (k, v) = p.split_once(": ").unwrap_or(("Program", &p));
        rows.push((
            if k == "Shell" { "Shell:" } else { "RemoteApp:" },
            v.to_string(),
        ));
    }
    for (i, (k, v)) in rows.iter().enumerate() {
        let key = gtk::Label::new(Some(k));
        key.set_xalign(0.0);
        key.set_yalign(0.0);
        info.attach(&key, 0, i as i32, 1, 1);
        let val = gtk::Label::new(Some(v));
        val.set_xalign(0.0);
        val.set_wrap(true);
        val.set_max_width_chars(44);
        val.set_selectable(true);
        info.attach(&val, 1, i as i32, 1, 1);
    }
    vbox.append(&info);
    if let Some(w) = file_level0_warning(&settings, source) {
        let l = hint_label(w);
        l.add_css_class("error");
        vbox.append(&l);
    }

    let (frame, body) =
        section("Allow the remote computer to access the following resources on my computer:");
    if let Some(l) = frame
        .label_widget()
        .and_then(|w| w.downcast::<gtk::Label>().ok())
    {
        l.set_wrap(true);
        l.set_max_width_chars(52);
    }
    let checks: Vec<(Resource, gtk::CheckButton)> = resources
        .iter()
        .map(|r| {
            let c = gtk::CheckButton::with_label(r.label());
            c.set_active(r.default_on());
            body.append(&c);
            (*r, c)
        })
        .collect();
    vbox.append(&frame);

    let again = gtk::CheckButton::with_label(
        "Don't ask me again for connections to this computer and port",
    );
    // Public mode never remembers anything.
    if !PersistencePolicy::new(settings.public_mode).allow_dont_ask_again() {
        again.set_sensitive(false);
        again.set_tooltip_text(Some("Not available in public mode"));
    }
    vbox.append(&again);

    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    buttons.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_mnemonic("_Cancel");
    let connect = gtk::Button::with_mnemonic("C_onnect");
    connect.add_css_class("suggested-action");
    buttons.append(&connect);
    buttons.append(&cancel);
    vbox.append(&buttons);
    win.set_child(Some(&vbox));
    win.set_default_widget(Some(&connect));

    {
        let (tx, win, again) = (tx.clone(), win.clone(), again.clone());
        connect.connect_clicked(move |_| {
            let denied = checks
                .iter()
                .filter(|(_, c)| !c.is_active())
                .map(|(r, _)| *r)
                .collect();
            if let Some(tx) = tx.borrow_mut().take() {
                tx.send((denied, again.is_active()));
            }
            win.close();
        });
    }
    {
        let win = win.clone();
        cancel.connect_clicked(move |_| win.close());
    }
    {
        let tx = tx.clone();
        win.connect_close_request(move |_| {
            tx.borrow_mut().take();
            gtk::glib::Propagation::Proceed
        });
    }
    close_on_escape(&win);
    win.present();
    connect.grab_focus();
    drop(tx);

    let (denied, ask_never) = rx.await?;
    let mut settings = settings;
    apply_denied(&mut settings, &denied);
    if ask_never && PersistencePolicy::new(settings.public_mode).allow_dont_ask_again() {
        let mut st = state.borrow_mut();
        st.trust_rdp_host(&host);
        if let Err(e) = st.save() {
            tracing::warn!("cannot save application state: {e}");
        }
    }
    Some(settings)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quiet() -> ConnectionSettings {
        ConnectionSettings {
            redirect_clipboard: false,
            redirect_printers: false,
            redirect_smartcards: false,
            ..Default::default()
        }
    }

    #[test]
    fn nothing_enabled_needs_no_consent() {
        let s = quiet();
        assert!(enabled_resources(&s).is_empty());
        assert!(!needs_consent(&s, &AppState::default()));
    }

    #[test]
    fn lists_and_removes_enabled_redirections() {
        let mut s = quiet();
        s.drives_to_redirect = RedirectDrives::All;
        s.redirect_smartcards = true;
        s.usb_devices_to_redirect = "*".into();
        s.audio_capture_mode = AudioCaptureMode::Enabled;
        assert_eq!(
            enabled_resources(&s),
            [
                Resource::Drives,
                Resource::SmartCards,
                Resource::Usb,
                Resource::AudioCapture
            ]
        );
        apply_denied(&mut s, &[Resource::Drives, Resource::Usb]);
        assert_eq!(
            enabled_resources(&s),
            [Resource::SmartCards, Resource::AudioCapture]
        );
    }

    #[test]
    fn trusted_host_skips_dialog() {
        let mut s = quiet();
        s.full_address = "Srv".into();
        s.redirect_comports = true;
        let mut st = AppState::default();
        assert!(needs_consent(&s, &st));
        st.trust_rdp_host(&trust_key(&s));
        assert_eq!(trust_key(&s), "Srv:3389");
        assert!(!needs_consent(&s, &st));
        // Another port is a different service.
        s.server_port = 3390;
        assert!(needs_consent(&s, &st));
    }

    #[test]
    fn defaults_follow_mstsc() {
        let on: Vec<_> = Resource::ALL
            .into_iter()
            .filter(|r| r.default_on())
            .collect();
        assert_eq!(
            on,
            [
                Resource::Clipboard,
                Resource::Printers,
                Resource::SmartCards
            ]
        );
    }

    #[test]
    fn notable_targets_need_consent_and_are_described() {
        let mut s = quiet();
        s.full_address = "srv".into();
        let st = AppState::default();
        assert!(!needs_consent(&s, &st));
        s.gateway_hostname = "gw.example".into();
        assert!(needs_consent(&s, &st));
        assert_eq!(gateway(&s), Some("gw.example"));
        s.gateway_hostname.clear();
        s.alternate_shell = "cmd.exe".into();
        assert!(needs_consent(&s, &st));
        assert_eq!(program(&s).as_deref(), Some("Shell: cmd.exe"));
        s.alternate_shell.clear();
        s.authentication_level = AuthenticationLevel::ConnectWithoutWarning;
        assert!(needs_consent(&s, &st));
        assert!(file_level0_warning(&s, Source::File).is_some());
        assert!(file_level0_warning(&s, Source::Uri).is_none());
    }
}
