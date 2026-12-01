//! Session dialogs: certificate trust prompt, credentials prompt, disconnect notice.

use std::cell::Cell;
use std::rc::Rc;

use gtk4 as gtk;
use gtk4::gdk;
use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use rdspan_core::credentials::{credential_key, default_store};
use rdspan_core::settings::{ConnectionSettings, Credentials};

use crate::dialog::mapping::{apply_typed_user, join_user};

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

/// Text of the "View certificate..." dialog.
pub fn certificate_summary(host: &str, der_len: usize, fingerprint: &str) -> String {
    format!(
        "Computer: {host}\nCertificate length: {der_len} bytes (DER)\nSHA-256 fingerprint:\n{}",
        format_fingerprint(fingerprint)
    )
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

/// Split an engine reason into the lines starting with `WARNING:` and the rest.
pub fn split_reason(reason: &str) -> (Vec<String>, String) {
    let (warn, rest): (Vec<&str>, Vec<&str>) = reason
        .lines()
        .partition(|l| l.trim_start().starts_with("WARNING:"));
    (
        warn.into_iter().map(|l| l.trim().to_string()).collect(),
        rest.join("\n"),
    )
}

/// Show the mstsc style trust dialog and return its window. `decide(accept, remember)`
/// is called exactly once (closing the window answers "No"). The engine persists the
/// pin when `remember` is true. In public mode "Don't ask me again" is disabled (a pin the
/// connection cannot proceed without stays required).
pub fn show_trust_dialog_for(
    parent: &gtk::Window,
    prompt: TrustPrompt,
    public: bool,
    decide: impl Fn(bool, bool) + 'static,
) -> gtk::Window {
    let decide = Rc::new(decide);
    let answered = Rc::new(Cell::new(false));
    let win = gtk::Window::builder()
        .transient_for(parent)
        .modal(true)
        .destroy_with_parent(true)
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
    let (warnings, reason) = split_reason(&prompt.reason);
    let body = gtk::Label::new(Some(&format!(
        "The remote computer could not be authenticated due to problems with its security certificate. It may be unsafe to proceed.\n\nRemote computer: {}\nReason: {}\nSHA-256 fingerprint:\n{}",
        prompt.host,
        reason,
        format_fingerprint(&prompt.fingerprint)
    )));
    body.set_xalign(0.0);
    body.set_wrap(true);
    body.set_max_width_chars(60);
    content.append(&body);
    for w in &warnings {
        let l = gtk::Label::new(Some(w));
        l.add_css_class("rdspan-warn");
        l.set_xalign(0.0);
        l.set_wrap(true);
        l.set_max_width_chars(60);
        content.append(&l);
    }
    // Authentication level 1, never pinned: the engine proceeds only on Yes + remember.
    let pin = prompt
        .reason
        .starts_with(rdspan_core::trust::PIN_REASON_PREFIX);
    let remember = gtk::CheckButton::with_label(if pin {
        "Pin this certificate for this computer (required to connect)"
    } else {
        "Don't ask me again for connections to this computer"
    });
    if pin {
        remember.set_active(true);
        remember.set_sensitive(false);
    }
    if public && !pin {
        remember.set_sensitive(false);
        remember.set_tooltip_text(Some("Not available in public mode"));
    }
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
    GtkWindowExt::set_focus(&win, Some(&no));

    {
        let win = win.clone();
        let summary = certificate_summary(&prompt.host, prompt.der.len(), &prompt.fingerprint);
        view.connect_clicked(move |_| {
            crate::ui_util::message(Some(&win), "Certificate", summary.as_str());
        });
    }
    let finish = {
        let (win, answered, remember, decide) = (
            win.clone(),
            answered.clone(),
            remember.clone(),
            decide.clone(),
        );
        Rc::new(move |accept: bool| {
            if answered.replace(true) {
                return;
            }
            let remember = accept && remember.is_active();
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
    {
        // Escape answers "No".
        let finish = finish.clone();
        let keys = gtk::EventControllerKey::new();
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Escape {
                finish(false);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        win.add_controller(keys);
    }
    win.connect_close_request(move |_| {
        finish(false);
        glib::Propagation::Proceed
    });
    win.present();
    win
}

/// Ask for credentials with the shared "Windows Security" dialog and answer the
/// engine. `reply(None)` means cancelled. A "Remember me" tick stores the
/// password under the same key the connection dialog uses.
pub fn show_credentials_dialog(
    parent: &gtk::Window,
    settings: &ConnectionSettings,
    gateway: Option<&str>,
    initial: &Credentials,
    reply: impl Fn(Option<Credentials>) + 'static,
) {
    let parent = parent.clone();
    let settings = settings.clone();
    let shown = join_user(&initial.domain, &initial.username);
    let gateway = gateway.map(str::to_string);
    glib::spawn_future_local(async move {
        let answer = match &gateway {
            Some(gw) => {
                crate::credentials_dialog::prompt_titled(
                    &parent,
                    &format!("Enter your credentials for RD Gateway server {gw}"),
                    gw,
                    &shown,
                )
                .await
            }
            None => crate::credentials_dialog::prompt(&parent, settings.host(), &shown).await,
        };
        match answer {
            Some((creds, remember)) => {
                if rdspan_core::app_state::PersistencePolicy::new(settings.public_mode)
                    .store_credentials(remember)
                    && gateway.is_none()
                    && let Some(pw) = creds.password.clone()
                {
                    let mut s = settings;
                    apply_typed_user(&mut s, &join_user(&creds.domain, &creds.username));
                    let (host, user) = credential_key(&s);
                    glib::spawn_future_local(async move {
                        let res = gio::spawn_blocking(move || {
                            default_store()
                                .set(&host, &user, &pw)
                                .map_err(|e| e.to_string())
                        })
                        .await;
                        match res {
                            Ok(Ok(())) => tracing::debug!("saved credentials stored"),
                            Ok(Err(e)) => tracing::warn!("cannot store credentials: {e}"),
                            Err(_) => tracing::warn!("credential store thread panicked"),
                        }
                    });
                }
                reply(Some(creds));
            }
            None => reply(None),
        }
    });
}

/// Show the "disconnected" dialog. `reconnect` is true when the user chose Reconnect;
/// `done` runs after the dialog closes either way.
pub fn show_disconnected_dialog(
    parent: &gtk::Window,
    detail: &str,
    done: impl FnOnce(bool) + 'static,
) {
    crate::ui_util::alert(
        Some(parent),
        "Your remote session has ended",
        detail,
        &["Reconnect", "Close"],
        0,
        1,
        move |choice| done(choice == 0),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_formats() {
        assert_eq!(format_fingerprint("aabbcc01"), "AA:BB:CC:01");
        assert_eq!(format_fingerprint("AA:bb:Cc:01"), "AA:BB:CC:01");
        assert_eq!(format_fingerprint(""), "");
        let (w, rest) = split_reason("not trusted\nWARNING: fingerprint changed\nmore");
        assert_eq!(w, vec!["WARNING: fingerprint changed".to_string()]);
        assert_eq!(rest, "not trusted\nmore");
    }

    #[test]
    fn summary_mentions_length_and_fingerprint() {
        let s = certificate_summary("srv:3389", 1024, "0a0b");
        assert!(s.contains("1024 bytes"));
        assert!(s.contains("0A:0B"));
        assert!(s.contains("srv:3389"));
    }
}
