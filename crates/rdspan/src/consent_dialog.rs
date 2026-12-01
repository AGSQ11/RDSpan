//! mstsc's "The publisher of this remote connection can't be identified"
//! dialog, shown before an unattended connect (.rdp file or `rdp://` URI)
//! that enables local resource redirection.

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{self as gtk};
use rdspan_core::app_state::AppState;
use rdspan_core::settings::{AudioCaptureMode, ConnectionSettings, RedirectDrives};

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

/// Whether the dialog must be shown for `settings`.
pub fn needs_consent(settings: &ConnectionSettings, state: &AppState) -> bool {
    !enabled_resources(settings).is_empty() && !state.is_trusted_rdp_host(settings.host())
}

/// Run the consent flow. Returns the (possibly reduced) settings, or `None`
/// when the user cancels. Returns the settings untouched when no dialog is
/// needed. Stores "don't ask again" in `state`.
pub async fn review(
    app: &gtk::Application,
    settings: ConnectionSettings,
    state: &Rc<RefCell<AppState>>,
) -> Option<ConnectionSettings> {
    if !needs_consent(&settings, &state.borrow()) {
        return Some(settings);
    }
    let _hold = app.hold();
    let host = settings.host().to_string();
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
    let host_label = gtk::Label::new(Some(&host));
    for (i, (k, v)) in [
        ("Publisher:", None),
        ("Type:", None),
        ("Remote computer:", Some(&host_label)),
    ]
    .into_iter()
    .enumerate()
    {
        let key = gtk::Label::new(Some(k));
        key.set_xalign(0.0);
        info.attach(&key, 0, i as i32, 1, 1);
        let val = match (v, i) {
            (Some(l), _) => l.clone(),
            (None, 0) => gtk::Label::new(Some("Unknown publisher")),
            _ => gtk::Label::new(Some("Remote Desktop Connection")),
        };
        val.set_xalign(0.0);
        info.attach(&val, 1, i as i32, 1, 1);
    }
    vbox.append(&info);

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
            c.set_active(true);
            body.append(&c);
            (*r, c)
        })
        .collect();
    vbox.append(&frame);

    let again = gtk::CheckButton::with_label("Don't ask me again for connections to this computer");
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
    if ask_never {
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
        st.trust_rdp_host("srv");
        assert!(!needs_consent(&s, &st));
    }
}
