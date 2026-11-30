//! GDK side of clipboard redirection.
//!
//! [`attach`] binds the clipboard of a window's display to the engine's clipboard channel
//! (see `rdspan_core::engine::clipboard` for the protocol side):
//!
//! * remote copy: a lazy [`provider::RemoteProvider`] is set as clipboard content; the data
//!   is requested from the engine only when a local application reads it;
//! * local copy: `Clipboard::changed` maps the offered formats to [`ClipKind`]s and sends
//!   them; file managers' `text/uri-list` becomes a `LocalFiles` command;
//! * server request: the local clipboard is read asynchronously (text, `text/html`, texture
//!   as PNG) and answered with `FormatData`.
//!
//! The session event pump must call [`ClipboardBridge::handle_event`] for every
//! `EngineEvent::Clipboard`.

pub mod provider;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::pin::Pin;
use std::rc::{Rc, Weak};

use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use rdspan_core::engine::EngineCommand;
use rdspan_core::engine::clipboard::{ClipKind, ClipboardCommand, ClipboardEvent, files};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, warn};

use self::provider::RemoteProvider;

/// Largest local clipboard payload read for a server request (images, HTML).
const MAX_READ: usize = 256 * 1024 * 1024;

type Waiters = VecDeque<oneshot::Sender<Option<Vec<u8>>>>;

struct Inner {
    clipboard: gdk::Clipboard,
    commands: mpsc::UnboundedSender<EngineCommand>,
    /// Provider currently owning the clipboard on behalf of the remote side.
    provider: RefCell<Option<RemoteProvider>>,
    /// Data of the current remote copy already fetched, per kind.
    cache: RefCell<HashMap<ClipKind, Vec<u8>>>,
    /// Local pastes waiting for engine data, FIFO per kind.
    waiters: RefCell<HashMap<ClipKind, Waiters>>,
    /// Bumped on every local change so stale asynchronous reads are dropped.
    generation: Cell<u64>,
    ready: Cell<bool>,
    /// Set while this module changes the clipboard itself.
    setting: Cell<bool>,
}

/// Handle returned by [`attach`]; keep it alive for the session.
#[derive(Clone)]
pub struct ClipboardBridge {
    inner: Rc<Inner>,
}

/// Attach clipboard redirection to the display of `window`. Commands go to `commands`
/// (the session's engine command sender); feed engine events back through
/// [`ClipboardBridge::handle_event`].
pub fn attach(
    window: &gtk4::Window,
    commands: mpsc::UnboundedSender<EngineCommand>,
) -> ClipboardBridge {
    let clipboard = WidgetExt::display(window).clipboard();
    let inner = Rc::new(Inner {
        clipboard: clipboard.clone(),
        commands,
        provider: RefCell::new(None),
        cache: RefCell::new(HashMap::new()),
        waiters: RefCell::new(HashMap::new()),
        generation: Cell::new(0),
        ready: Cell::new(false),
        setting: Cell::new(false),
    });
    let weak = Rc::downgrade(&inner);
    clipboard.connect_changed(move |_| {
        if let Some(inner) = weak.upgrade() {
            Inner::on_local_changed(&inner);
        }
    });
    ClipboardBridge { inner }
}

impl ClipboardBridge {
    /// Process an event from the engine.
    pub fn handle_event(&self, ev: ClipboardEvent) {
        Inner::handle_event(&self.inner, ev);
    }
}

/// Map the formats offered by the local clipboard to the kinds the engine can export.
pub fn kinds_from_formats(formats: &gdk::ContentFormats) -> Vec<ClipKind> {
    let mut kinds = Vec::new();
    if formats.contain_mime_type("text/plain;charset=utf-8")
        || formats.contain_mime_type("text/plain")
        || formats.contains_type(glib::Type::STRING)
    {
        kinds.push(ClipKind::Text);
    }
    if formats.contain_mime_type("text/html") {
        kinds.push(ClipKind::Html);
    }
    if formats.contain_mime_type("image/png") || formats.contains_type(gdk::Texture::static_type())
    {
        kinds.push(ClipKind::Image);
    }
    kinds
}

/// Decode HTML bytes from a local application (UTF-8, or UTF-16 with or without BOM).
pub fn html_to_utf8(data: &[u8]) -> Vec<u8> {
    let utf16 = |b: &[u8], le: bool| {
        let units: Vec<u16> = b
            .chunks_exact(2)
            .map(|c| {
                if le {
                    u16::from_le_bytes([c[0], c[1]])
                } else {
                    u16::from_be_bytes([c[0], c[1]])
                }
            })
            .collect();
        String::from_utf16_lossy(&units).into_bytes()
    };
    match data {
        [0xFF, 0xFE, rest @ ..] => utf16(rest, true),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, false),
        [0xEF, 0xBB, 0xBF, rest @ ..] => rest.to_vec(),
        // `<\0h\0t\0...`: UTF-16LE without BOM, as offered by some browsers.
        [b'<', 0, ..] => utf16(data, true),
        _ => data.to_vec(),
    }
}

impl Inner {
    fn send(&self, cmd: ClipboardCommand) {
        let _ = self.commands.send(EngineCommand::Clipboard(cmd));
    }

    /// Whether the clipboard content is the provider we installed for the remote side.
    fn owned_by_us(&self) -> bool {
        match (self.clipboard.content(), self.provider.borrow().as_ref()) {
            (Some(c), Some(p)) => c.as_ptr() == p.upcast_ref::<gdk::ContentProvider>().as_ptr(),
            _ => false,
        }
    }

    fn handle_event(this: &Rc<Self>, ev: ClipboardEvent) {
        match ev {
            ClipboardEvent::Ready => {
                this.ready.set(true);
                Self::on_local_changed(this);
            }
            ClipboardEvent::RemoteCopy(kinds) => this.set_remote(this_weak(this), &kinds),
            ClipboardEvent::DataRequest(kind) => Self::read_local_for_server(this, kind),
            ClipboardEvent::Data { kind, data } => {
                this.cache.borrow_mut().insert(kind, data.clone());
                let w = this
                    .waiters
                    .borrow_mut()
                    .get_mut(&kind)
                    .and_then(VecDeque::pop_front);
                if let Some(w) = w {
                    let _ = w.send(Some(data));
                }
            }
            ClipboardEvent::DataFailed(kind) => {
                let w = this
                    .waiters
                    .borrow_mut()
                    .get_mut(&kind)
                    .and_then(VecDeque::pop_front);
                if let Some(w) = w {
                    let _ = w.send(None);
                }
            }
            ClipboardEvent::Error(e) => warn!("clipboard: {e}"),
        }
    }

    /// Install (or clear) the remote clipboard content.
    fn set_remote(&self, weak: Weak<Inner>, kinds: &[ClipKind]) {
        self.cache.borrow_mut().clear();
        self.generation.set(self.generation.get() + 1);
        // Fail pastes still waiting for the previous remote content.
        for (_, q) in self.waiters.borrow_mut().drain() {
            for w in q {
                let _ = w.send(None);
            }
        }
        self.setting.set(true);
        if kinds.is_empty() {
            if self.owned_by_us() {
                let _ = self.clipboard.set_content(None::<&gdk::ContentProvider>);
            }
            *self.provider.borrow_mut() = None;
        } else {
            let fetch: provider::Fetch = Rc::new(move |kind| {
                let weak = weak.clone();
                Box::pin(async move {
                    let inner = weak.upgrade()?;
                    Inner::fetch(&inner, kind).await
                }) as Pin<Box<dyn std::future::Future<Output = Option<Vec<u8>>>>>
            });
            let p = RemoteProvider::new(kinds, fetch);
            *self.provider.borrow_mut() = Some(p.clone());
            if let Err(e) = self.clipboard.set_content(Some(&p)) {
                warn!("cannot set clipboard content: {e}");
            }
        }
        self.setting.set(false);
    }

    /// Data of the current remote copy: from the cache or requested from the engine.
    async fn fetch(this: &Rc<Self>, kind: ClipKind) -> Option<Vec<u8>> {
        if let Some(d) = this.cache.borrow().get(&kind) {
            return Some(d.clone());
        }
        let (tx, rx) = oneshot::channel();
        this.waiters
            .borrow_mut()
            .entry(kind)
            .or_default()
            .push_back(tx);
        this.send(ClipboardCommand::Request(kind));
        rx.await.ok().flatten()
    }

    /// The local clipboard changed: report what it offers to the engine.
    fn on_local_changed(this: &Rc<Self>) {
        if this.setting.get() || this.owned_by_us() {
            return;
        }
        if !this.ready.get() {
            return;
        }
        let generation = this.generation.get() + 1;
        this.generation.set(generation);
        let formats = this.clipboard.formats();
        let kinds = kinds_from_formats(&formats);
        debug!(?kinds, formats = %formats.to_str(), "local clipboard changed");
        if formats.contain_mime_type("text/uri-list") {
            // Files from a file manager: read the list; fall back to the plain kinds.
            let this = Rc::clone(this);
            glib::spawn_future_local(async move {
                let list = read_mime(&this.clipboard, "text/uri-list").await;
                if this.generation.get() != generation {
                    return;
                }
                let paths = list
                    .map(|d| files::parse_uri_list(&String::from_utf8_lossy(&d)))
                    .unwrap_or_default();
                if paths.is_empty() {
                    this.send(ClipboardCommand::LocalFormats(kinds));
                } else {
                    this.send(ClipboardCommand::LocalFiles(paths));
                }
            });
        } else {
            this.send(ClipboardCommand::LocalFormats(kinds));
        }
    }

    /// The server wants `kind`: read it from the local clipboard and answer.
    fn read_local_for_server(this: &Rc<Self>, kind: ClipKind) {
        let this = Rc::clone(this);
        glib::spawn_future_local(async move {
            let data = if this.owned_by_us() {
                None
            } else {
                match kind {
                    ClipKind::Text => this
                        .clipboard
                        .read_text_future()
                        .await
                        .ok()
                        .flatten()
                        .map(|s| s.to_string().into_bytes()),
                    ClipKind::Html => read_mime(&this.clipboard, "text/html")
                        .await
                        .map(|d| html_to_utf8(&d)),
                    ClipKind::Image => match this.clipboard.read_texture_future().await {
                        Ok(Some(tex)) => Some(tex.save_to_png_bytes().to_vec()),
                        _ => read_mime(&this.clipboard, "image/png").await,
                    },
                    ClipKind::Files => None,
                }
            };
            match data {
                Some(data) => this.send(ClipboardCommand::FormatData { kind, data }),
                None => this.send(ClipboardCommand::FormatDataFailed(kind)),
            }
        });
    }
}

fn this_weak(this: &Rc<Inner>) -> Weak<Inner> {
    Rc::downgrade(this)
}

/// Read the whole clipboard content in `mime` (capped at [`MAX_READ`]).
async fn read_mime(clipboard: &gdk::Clipboard, mime: &str) -> Option<Vec<u8>> {
    let (stream, _) = clipboard
        .read_future(&[mime], glib::Priority::DEFAULT)
        .await
        .ok()?;
    let mut out = Vec::new();
    loop {
        match stream
            .read_future(vec![0u8; 64 * 1024], glib::Priority::DEFAULT)
            .await
        {
            Ok((_, 0)) => break,
            Ok((buf, n)) => {
                out.extend_from_slice(&buf[..n]);
                if out.len() > MAX_READ {
                    warn!("clipboard data for {mime} exceeds {MAX_READ} bytes");
                    return None;
                }
            }
            Err((_, e)) => {
                warn!("clipboard read of {mime} failed: {e}");
                return None;
            }
        }
    }
    let _ = stream.close_future(glib::Priority::DEFAULT).await;
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_decoding() {
        assert_eq!(html_to_utf8(b"<b>x</b>"), b"<b>x</b>");
        assert_eq!(html_to_utf8(b"\xEF\xBB\xBF<i>"), b"<i>");
        let le: Vec<u8> = "\u{FEFF}<p>é"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(html_to_utf8(&le), "<p>é".as_bytes());
        let nobom: Vec<u8> = "<p>".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(html_to_utf8(&nobom), b"<p>");
    }

    #[test]
    fn format_mapping() {
        let f = gdk::ContentFormats::new(&["text/plain;charset=utf-8", "text/html", "image/png"]);
        assert_eq!(
            kinds_from_formats(&f),
            vec![ClipKind::Text, ClipKind::Html, ClipKind::Image]
        );
        assert!(kinds_from_formats(&gdk::ContentFormats::new(&["application/x-foo"])).is_empty());
    }
}
