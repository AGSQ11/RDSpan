//! "Enter your credentials" dialog, awaitable from async code.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{self as gtk};
use rdspan_core::credentials::{FileCredentialStore, StoreKind, default_store};
use rdspan_core::settings::Credentials;

use crate::dialog::mapping::split_user;
use crate::ui_util::{Sender, close_on_escape, mnemonic_label, oneshot};

thread_local! {
    static STORE_KIND: std::cell::Cell<Option<StoreKind>> = const { std::cell::Cell::new(None) };
}

/// Text under "Remember me" for the backend that will hold the password.
pub fn store_label(kind: StoreKind) -> String {
    let path = FileCredentialStore::at_default_path().map(|s| s.path().to_path_buf());
    store_label_for(kind, path.as_deref())
}

/// [`store_label`] with the credentials file location given (the real one
/// from `FileCredentialStore::at_default_path`: `~/.config/rdspan` on Linux,
/// under `%APPDATA%` on Windows).
fn store_label_for(kind: StoreKind, file: Option<&Path>) -> String {
    match kind {
        StoreKind::SecretService => "Stored in the system keyring".into(),
        StoreKind::File => match file {
            Some(p) => format!(
                "Stored base64-obfuscated in {} (no keyring found)",
                p.display()
            ),
            None => "Stored base64-obfuscated in a file in the config directory (no keyring found)"
                .into(),
        },
        StoreKind::Unavailable => "Password storage unavailable on this system".into(),
    }
}

/// The credential backend, probed once per app start off the main thread and cached.
/// (`default_store()` itself also caches its probe for the process.)
pub async fn store_kind() -> StoreKind {
    if let Some(k) = STORE_KIND.with(|c| c.get()) {
        return k;
    }
    let kind = gtk::gio::spawn_blocking(|| default_store().kind())
        .await
        .unwrap_or(StoreKind::File);
    STORE_KIND.with(|c| c.set(Some(kind)));
    kind
}

type SharedSender = Rc<RefCell<Option<Sender<(Credentials, bool)>>>>;

/// Ask for credentials. Returns the credentials and the "Remember me" flag, or
/// `None` when the user cancels or closes the dialog.
pub async fn prompt(
    parent: &impl IsA<gtk::Window>,
    host: &str,
    username: &str,
) -> Option<(Credentials, bool)> {
    prompt_titled(parent, "Enter your credentials", host, username).await
}

/// Like [`prompt`] with a custom heading (for example naming an RD Gateway server).
pub async fn prompt_titled(
    parent: &impl IsA<gtk::Window>,
    heading: &str,
    host: &str,
    username: &str,
) -> Option<(Credentials, bool)> {
    let (tx, rx) = oneshot::<(Credentials, bool)>();
    let tx: SharedSender = Rc::new(RefCell::new(Some(tx)));

    let win = gtk::Window::builder()
        .title("Windows Security")
        .transient_for(parent)
        .modal(true)
        .resizable(false)
        .build();
    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 12);
    vbox.set_margin_top(18);
    vbox.set_margin_bottom(18);
    vbox.set_margin_start(18);
    vbox.set_margin_end(18);
    let head = gtk::Label::new(None);
    head.set_markup(&format!(
        "<big><b>{}</b></big>",
        gtk::glib::markup_escape_text(heading)
    ));
    head.set_wrap(true);
    head.set_max_width_chars(48);
    head.set_xalign(0.0);
    vbox.append(&head);
    let note = gtk::Label::new(Some(&format!(
        "These credentials will be used to connect to {host}."
    )));
    note.set_xalign(0.0);
    note.set_wrap(true);
    note.set_max_width_chars(48);
    vbox.append(&note);

    let grid = gtk::Grid::builder()
        .column_spacing(12)
        .row_spacing(8)
        .build();
    let user = gtk::Entry::builder()
        .hexpand(true)
        .text(username)
        .activates_default(false)
        .build();
    let pass = gtk::PasswordEntry::builder()
        .hexpand(true)
        .show_peek_icon(true)
        .build();
    grid.attach(&mnemonic_label("_User name:", &user), 0, 0, 1, 1);
    grid.attach(&user, 1, 0, 1, 1);
    grid.attach(&mnemonic_label("_Password:", &pass), 0, 1, 1, 1);
    grid.attach(&pass, 1, 1, 1, 1);
    vbox.append(&grid);
    let remember = gtk::CheckButton::with_mnemonic("_Remember me");
    vbox.append(&remember);
    let store_note = gtk::Label::new(Some("Checking where passwords are stored..."));
    store_note.add_css_class("dim-label");
    store_note.set_xalign(0.0);
    store_note.set_wrap(true);
    store_note.set_max_width_chars(48);
    store_note.set_margin_start(24);
    vbox.append(&store_note);
    gtk::glib::spawn_future_local(async move {
        let kind = store_kind().await;
        store_note.set_text(&store_label(kind));
    });

    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    buttons.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_mnemonic("_Cancel");
    let ok = gtk::Button::with_mnemonic("_OK");
    ok.add_css_class("suggested-action");
    buttons.append(&cancel);
    buttons.append(&ok);
    vbox.append(&buttons);
    win.set_child(Some(&vbox));
    win.set_default_widget(Some(&ok));
    pass.set_activates_default(true);
    user.connect_activate({
        let pass = pass.clone();
        move |_| {
            pass.grab_focus();
        }
    });

    {
        let (tx, win, user, pass, remember) = (
            tx.clone(),
            win.clone(),
            user.clone(),
            pass.clone(),
            remember.clone(),
        );
        ok.connect_clicked(move |_| {
            let (domain, name) = split_user(&user.text());
            let creds = Credentials {
                username: name,
                domain,
                password: Some(pass.text().to_string()),
                smartcard_pin: None,
            };
            if let Some(tx) = tx.borrow_mut().take() {
                tx.send((creds, remember.is_active()));
            }
            win.close();
        });
    }
    {
        let win = win.clone();
        cancel.connect_clicked(move |_| win.close());
    }
    // Closing by any route without OK drops the sender, which resolves to None.
    {
        let tx = tx.clone();
        win.connect_close_request(move |_| {
            tx.borrow_mut().take();
            gtk4::glib::Propagation::Proceed
        });
    }
    close_on_escape(&win);
    win.present();
    if username.is_empty() {
        user.grab_focus();
    } else {
        pass.grab_focus();
    }
    drop(tx);
    rx.await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_label_shows_the_real_path() {
        let unix = Path::new("/home/u/.config/rdspan/credentials.json");
        assert!(
            store_label_for(StoreKind::File, Some(unix))
                .contains("/home/u/.config/rdspan/credentials.json")
        );
        let win = Path::new(r"C:\Users\u\AppData\Roaming\rdspan\credentials.json");
        let t = store_label_for(StoreKind::File, Some(win));
        assert!(t.contains("AppData") && !t.contains("~/.config"));
        assert!(!store_label_for(StoreKind::File, None).contains("~/.config"));
        assert_eq!(
            store_label_for(StoreKind::SecretService, Some(unix)),
            "Stored in the system keyring"
        );
    }
}
