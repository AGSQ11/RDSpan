//! Session dialogs: certificate trust prompt, credentials prompt, disconnect notice.

use std::cell::Cell;
use std::rc::Rc;

use gtk4 as gtk;
use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use rdspan_core::settings::Credentials;

/// Format a SHA-256 fingerprint (hex, with or without separators) as `AA:BB:CC...`.
pub fn format_fingerprint(raw: &str) -> String {
    let hex: Vec<char> = raw
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    hex.chunks(2)
        .map(|p| p.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join(":")
}

/// The same fingerprint as lowercase hex without separators (trust store key).
pub fn fingerprint_hex(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_hexdigit())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Text of the "View certificate..." dialog.
pub fn certificate_summary(host: &str, der_len: usize, fingerprint: &str) -> String {
    format!(
        "Computer: {host}\nCertificate length: {der_len} bytes (DER)\nSHA-256 fingerprint:\n{}",
        format_fingerprint(fingerprint)
    )
}

/// Persist "don't ask me again" for a host and fingerprint.
fn remember_trust(host: &str, fingerprint: &str) {
    let store = rdspan_core::trust::TrustStore::open_default();
    match store.remember(host, &fingerprint_hex(fingerprint)) {
        Ok(()) => tracing::info!(host, "certificate fingerprint remembered"),
        Err(e) => tracing::warn!(host, error = %e, "could not remember certificate"),
    }
}

/// Everything the trust dialog shows.
pub struct TrustPrompt {
    /// Host (and port) being connected to.
    pub host: String,
    /// DER certificate.
    pub der: Vec<u8>,
    /// SHA-256 fingerprint as delivered by the engine.
    pub fingerprint: String,
    /// Why the certificate could not be verified.
    pub reason: String,
}

/// Show the mstsc style trust dialog. `decide(accept, remember)` is called exactly once.
pub fn show_trust_dialog(
    parent: &gtk::Window,
    prompt: TrustPrompt,
    decide: impl Fn(bool, bool) + 'static,
) {
    let decide = Rc::new(decide);
    let answered = Rc::new(Cell::new(false));
    let win = gtk::Window::builder()
        .transient_for(parent)
        .modal(true)
        .title("Remote Desktop Connection")
        .resizable(false)
        .build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 10);
    content.set_margin_top(18);
    content.set_margin_bottom(18);
    content.set_margin_start(20);
    content.set_margin_end(20);
    let heading = gtk::Label::new(Some(
        "The identity of the remote computer cannot be verified.\nDo you want to connect anyway?",
    ));
    heading.set_xalign(0.0);
    heading.add_css_class("title-4");
    content.append(&heading);
    let body = gtk::Label::new(Some(&format!(
        "The remote computer could not be authenticated due to problems with its security certificate. It may be unsafe to proceed.\n\nRemote computer: {}\nReason: {}\nSHA-256 fingerprint:\n{}",
        prompt.host,
        prompt.reason,
        format_fingerprint(&prompt.fingerprint)
    )));
    body.set_xalign(0.0);
    body.set_wrap(true);
    body.set_max_width_chars(60);
    content.append(&body);
    let remember =
        gtk::CheckButton::with_label("Don't ask me again for connections to this computer");
    content.append(&remember);

    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    buttons.set_halign(gtk::Align::End);
    buttons.set_margin_top(6);
    let view = gtk::Button::with_label("View certificate...");
    let yes = gtk::Button::with_label("Yes");
    yes.add_css_class("suggested-action");
    let no = gtk::Button::with_label("No");
    buttons.append(&view);
    buttons.append(&no);
    buttons.append(&yes);
    content.append(&buttons);
    win.set_child(Some(&content));
    win.set_default_widget(Some(&no));

    {
        let win = win.clone();
        let summary = certificate_summary(&prompt.host, prompt.der.len(), &prompt.fingerprint);
        view.connect_clicked(move |_| {
            let dlg = gtk::AlertDialog::builder()
                .message("Certificate")
                .detail(summary.as_str())
                .modal(true)
                .build();
            dlg.show(Some(&win));
        });
    }
    let finish = {
        let (win, answered, remember, decide) = (
            win.clone(),
            answered.clone(),
            remember.clone(),
            decide.clone(),
        );
        let host = prompt.host.clone();
        let fp = prompt.fingerprint.clone();
        Rc::new(move |accept: bool| {
            if answered.replace(true) {
                return;
            }
            let remember = accept && remember.is_active();
            if remember {
                remember_trust(&host, &fp);
            }
            decide(accept, remember);
            win.destroy();
        })
    };
    {
        let finish = finish.clone();
        yes.connect_clicked(move |_| finish(true));
    }
    {
        let finish = finish.clone();
        no.connect_clicked(move |_| finish(false));
    }
    win.connect_close_request(move |_| {
        finish(false);
        glib::Propagation::Proceed
    });
    win.present();
}

/// Show a simple user name / password prompt. `reply(None)` means cancelled.
pub fn show_credentials_dialog(
    parent: &gtk::Window,
    reason: &str,
    initial: &Credentials,
    reply: impl Fn(Option<Credentials>) + 'static,
) {
    let reply = Rc::new(reply);
    let answered = Rc::new(Cell::new(false));
    let win = gtk::Window::builder()
        .transient_for(parent)
        .modal(true)
        .title("Enter your credentials")
        .resizable(false)
        .build();
    let grid = gtk::Grid::builder()
        .row_spacing(8)
        .column_spacing(10)
        .margin_top(18)
        .margin_bottom(18)
        .margin_start(20)
        .margin_end(20)
        .build();
    let reason_label = gtk::Label::new(Some(reason));
    reason_label.set_xalign(0.0);
    reason_label.set_wrap(true);
    grid.attach(&reason_label, 0, 0, 2, 1);
    let user = gtk::Entry::new();
    user.set_text(&initial.username);
    let domain = gtk::Entry::new();
    domain.set_text(&initial.domain);
    let pass = gtk::PasswordEntry::new();
    pass.set_show_peek_icon(true);
    pass.set_activates_default(true);
    for (row, (label, widget)) in [
        ("User name:", user.upcast_ref::<gtk::Widget>()),
        ("Domain:", domain.upcast_ref()),
        ("Password:", pass.upcast_ref()),
    ]
    .into_iter()
    .enumerate()
    {
        let l = gtk::Label::new(Some(label));
        l.set_xalign(1.0);
        grid.attach(&l, 0, row as i32 + 1, 1, 1);
        widget.set_hexpand(true);
        grid.attach(widget, 1, row as i32 + 1, 1, 1);
    }
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    buttons.set_halign(gtk::Align::End);
    buttons.set_margin_top(8);
    let cancel = gtk::Button::with_label("Cancel");
    let ok = gtk::Button::with_label("OK");
    ok.add_css_class("suggested-action");
    buttons.append(&cancel);
    buttons.append(&ok);
    grid.attach(&buttons, 0, 4, 2, 1);
    win.set_child(Some(&grid));
    win.set_default_widget(Some(&ok));

    let finish = {
        let (win, answered, reply) = (win.clone(), answered.clone(), reply.clone());
        Rc::new(move |creds: Option<Credentials>| {
            if answered.replace(true) {
                return;
            }
            reply(creds);
            win.destroy();
        })
    };
    {
        let finish = finish.clone();
        ok.connect_clicked(move |_| {
            finish(Some(Credentials {
                username: user.text().to_string(),
                domain: domain.text().to_string(),
                password: Some(pass.text().to_string()),
                smartcard_pin: None,
            }));
        });
    }
    {
        let finish = finish.clone();
        cancel.connect_clicked(move |_| finish(None));
    }
    win.connect_close_request(move |_| {
        finish(None);
        glib::Propagation::Proceed
    });
    win.present();
}

/// Show the "disconnected" dialog. `reconnect` is true when the user chose Reconnect;
/// `done` runs after the dialog closes either way.
pub fn show_disconnected_dialog(
    parent: &gtk::Window,
    detail: &str,
    done: impl FnOnce(bool) + 'static,
) {
    let dialog = gtk::AlertDialog::builder()
        .message("Your remote session has ended")
        .detail(detail)
        .buttons(["Reconnect", "Close"])
        .default_button(0)
        .cancel_button(1)
        .modal(true)
        .build();
    dialog.choose(Some(parent), None::<&gio::Cancellable>, move |result| {
        done(matches!(result, Ok(0)));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_formats() {
        assert_eq!(format_fingerprint("aabbcc01"), "AA:BB:CC:01");
        assert_eq!(format_fingerprint("AA:bb:Cc:01"), "AA:BB:CC:01");
        assert_eq!(format_fingerprint(""), "");
        assert_eq!(fingerprint_hex("AA:BB:cc"), "aabbcc");
    }

    #[test]
    fn summary_mentions_length_and_fingerprint() {
        let s = certificate_summary("srv:3389", 1024, "0a0b");
        assert!(s.contains("1024 bytes"));
        assert!(s.contains("0A:0B"));
        assert!(s.contains("srv:3389"));
    }
}
