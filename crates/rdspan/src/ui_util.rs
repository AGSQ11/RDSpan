//! Small GTK helpers shared by the dialogs.

use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use gtk4::prelude::*;
use gtk4::{self as gtk, gdk, glib};

struct Inner<T> {
    value: Option<Option<T>>,
    waker: Option<Waker>,
}

/// Sending half of a single-threaded one-shot channel.
pub struct Sender<T> {
    inner: Rc<RefCell<Inner<T>>>,
}

/// Receiving half: a future yielding `None` when the sender was dropped unsent.
pub struct Receiver<T> {
    inner: Rc<RefCell<Inner<T>>>,
}

/// Create a one-shot channel for use on the GTK main thread.
pub fn oneshot<T>() -> (Sender<T>, Receiver<T>) {
    let inner = Rc::new(RefCell::new(Inner {
        value: None,
        waker: None,
    }));
    (
        Sender {
            inner: inner.clone(),
        },
        Receiver { inner },
    )
}

impl<T> Sender<T> {
    /// Deliver the value and wake the receiver.
    pub fn send(self, value: T) {
        self.finish(Some(value));
    }

    fn finish(&self, v: Option<T>) {
        let mut i = self.inner.borrow_mut();
        if i.value.is_none() {
            i.value = Some(v);
        }
        if let Some(w) = i.waker.take() {
            w.wake();
        }
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        self.finish(None);
    }
}

impl<T> Future for Receiver<T> {
    type Output = Option<T>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<T>> {
        let mut i = self.inner.borrow_mut();
        match i.value.take() {
            Some(v) => Poll::Ready(v),
            None => {
                i.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

/// A left aligned label with a mnemonic targeting `target`.
pub fn mnemonic_label(text: &str, target: &impl IsA<gtk::Widget>) -> gtk::Label {
    let l = gtk::Label::with_mnemonic(text);
    l.set_xalign(0.0);
    l.set_mnemonic_widget(Some(target));
    l
}

/// A wrapping, left aligned explanatory label.
pub fn hint_label(text: &str) -> gtk::Label {
    let l = gtk::Label::new(Some(text));
    l.set_xalign(0.0);
    l.set_wrap(true);
    l.set_max_width_chars(56);
    l.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
    l
}

/// A group box like the ones in mstsc: bold title, padded vertical content.
pub fn section(title: &str) -> (gtk::Frame, gtk::Box) {
    let title_label = gtk::Label::new(None);
    title_label.set_markup(&format!("<b>{}</b>", glib::markup_escape_text(title)));
    let frame = gtk::Frame::new(None);
    frame.set_label_widget(Some(&title_label));
    let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
    body.set_margin_top(10);
    body.set_margin_bottom(12);
    body.set_margin_start(12);
    body.set_margin_end(12);
    frame.set_child(Some(&body));
    (frame, body)
}

/// A page of a notebook: vertical box with HIG margins.
pub fn page() -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Vertical, 12);
    b.set_margin_top(12);
    b.set_margin_bottom(12);
    b.set_margin_start(12);
    b.set_margin_end(12);
    b
}

/// A check button with a mnemonic label.
pub fn check(text: &str) -> gtk::CheckButton {
    gtk::CheckButton::with_mnemonic(text)
}

/// A drop down over fixed strings.
pub fn dropdown(items: &[&str]) -> gtk::DropDown {
    gtk::DropDown::from_strings(items)
}

/// The toplevel window containing `w`, if any.
pub fn parent_window(w: &impl IsA<gtk::Widget>) -> Option<gtk::Window> {
    w.root().and_then(|r| r.downcast::<gtk::Window>().ok())
}

/// Close `win` when Escape is pressed.
pub fn close_on_escape(win: &gtk::Window) {
    let key = gtk::EventControllerKey::new();
    let w = win.downgrade();
    key.connect_key_pressed(move |_, k, _, _| {
        if k == gdk::Key::Escape {
            if let Some(w) = w.upgrade() {
                w.close();
            }
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    win.add_controller(key);
}

/// Show a modal dialog with `content`, Cancel and OK buttons. `on_ok` runs when
/// OK is pressed and returns whether to close the window (false keeps it
/// open, e.g. after showing a validation error). Escape closes (cancels).
pub fn modal_dialog(
    parent: &gtk::Window,
    title: &str,
    content: &impl IsA<gtk::Widget>,
    on_ok: impl Fn() -> bool + 'static,
) -> gtk::Window {
    let win = gtk::Window::builder()
        .title(title)
        .transient_for(parent)
        .modal(true)
        .resizable(false)
        .build();
    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 12);
    vbox.set_margin_top(12);
    vbox.set_margin_bottom(12);
    vbox.set_margin_start(12);
    vbox.set_margin_end(12);
    vbox.append(content);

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

    let w = win.clone();
    cancel.connect_clicked(move |_| w.close());
    let w = win.clone();
    ok.connect_clicked(move |_| {
        if on_ok() {
            w.close();
        }
    });
    close_on_escape(&win);
    win.present();
    win
}

/// Modal message box with the given buttons. `done` receives the index of the button
/// pressed; Esc or closing the window counts as button `cancel`. `default` is activated by
/// Enter.
///
/// `gtk::MessageDialog` is deprecated since GTK 4.10 (`AlertDialog` replaces it), but the
/// replacement needs GTK 4.10 and the AppImage targets Ubuntu 22.04 (GTK 4.6).
#[allow(deprecated)]
pub fn alert(
    parent: Option<&gtk::Window>,
    text: &str,
    detail: &str,
    buttons: &[&str],
    default: usize,
    cancel: usize,
    done: impl FnOnce(usize) + 'static,
) {
    let d = gtk::MessageDialog::builder()
        .modal(true)
        .message_type(gtk::MessageType::Other)
        .buttons(gtk::ButtonsType::None)
        .text(text)
        .secondary_text(detail)
        .build();
    d.set_transient_for(parent);
    for (i, b) in buttons.iter().enumerate() {
        d.add_button(b, gtk::ResponseType::Other(i as u16));
    }
    d.set_default_response(gtk::ResponseType::Other(default as u16));
    let done = RefCell::new(Some(done));
    d.connect_response(move |d, r| {
        let idx = match r {
            gtk::ResponseType::Other(i) => usize::from(i),
            _ => cancel,
        };
        d.destroy();
        if let Some(f) = done.borrow_mut().take() {
            f(idx);
        }
    });
    d.present();
}

/// Show a simple message with an OK button.
pub fn message(parent: Option<&gtk::Window>, text: &str, detail: &str) {
    alert(parent, text, detail, &["OK"], 0, 0, |_| {});
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropped_sender_yields_none() {
        let (tx, rx) = oneshot::<u8>();
        drop(tx);
        let ctx = glib::MainContext::new();
        let r = ctx.block_on(rx);
        assert_eq!(r, None);
    }

    #[test]
    fn value_is_delivered() {
        let (tx, rx) = oneshot::<u8>();
        tx.send(7);
        let ctx = glib::MainContext::new();
        assert_eq!(ctx.block_on(rx), Some(7));
    }
}
