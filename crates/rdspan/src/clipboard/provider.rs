//! Lazy `gdk::ContentProvider` for remote clipboard data: the data is requested from the
//! engine only when a local application reads one of the offered MIME types.

use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::time::Duration;

use gtk4::gdk;
use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use rdspan_core::engine::clipboard::ClipKind;

/// Fetch the remote data of a kind (neutral form, see [`ClipKind`]).
pub type Fetch = Rc<dyn Fn(ClipKind) -> Pin<Box<dyn Future<Output = Option<Vec<u8>>>>>>;

/// How long a local application may wait for plain data; file pastes download first.
const TIMEOUT: Duration = Duration::from_secs(30);
const FILES_TIMEOUT: Duration = Duration::from_secs(600);

/// MIME types offered for `kind`.
pub fn mime_types(kind: ClipKind) -> &'static [&'static str] {
    match kind {
        ClipKind::Text => &["text/plain;charset=utf-8", "text/plain"],
        ClipKind::Html => &["text/html"],
        ClipKind::Image => &["image/png"],
        ClipKind::Files => &["text/uri-list", "x-special/gnome-copied-files"],
    }
}

/// Kind served for `mime`.
pub fn kind_for_mime(mime: &str) -> Option<ClipKind> {
    [
        ClipKind::Text,
        ClipKind::Html,
        ClipKind::Image,
        ClipKind::Files,
    ]
    .into_iter()
    .find(|k| mime_types(*k).contains(&mime))
}

/// Adapt the neutral data of `kind` to the bytes of `mime`.
pub fn data_for_mime(mime: &str, data: Vec<u8>) -> Vec<u8> {
    if mime == "x-special/gnome-copied-files" {
        let text = String::from_utf8_lossy(&data);
        let uris: Vec<&str> = text.lines().filter(|l| !l.is_empty()).collect();
        return format!("copy\n{}", uris.join("\n")).into_bytes();
    }
    data
}

mod imp {
    use super::*;
    use gdk::subclass::prelude::*;

    #[derive(Default)]
    pub struct RemoteProvider {
        pub kinds: RefCell<Vec<ClipKind>>,
        pub fetch: RefCell<Option<Fetch>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for RemoteProvider {
        const NAME: &'static str = "RdspanRemoteClipboardProvider";
        type Type = super::RemoteProvider;
        type ParentType = gdk::ContentProvider;
    }

    impl ObjectImpl for RemoteProvider {}

    impl ContentProviderImpl for RemoteProvider {
        fn formats(&self) -> gdk::ContentFormats {
            let mut b = gdk::ContentFormats::builder();
            for k in self.kinds.borrow().iter() {
                for m in mime_types(*k) {
                    b = b.add_mime_type(*m);
                }
            }
            b.build()
        }

        fn write_mime_type_future(
            &self,
            mime_type: &str,
            stream: &gio::OutputStream,
            io_priority: glib::Priority,
        ) -> Pin<Box<dyn Future<Output = Result<(), glib::Error>> + 'static>> {
            let mime = mime_type.to_string();
            let stream = stream.clone();
            let fetch = self.fetch.borrow().clone();
            let kind = kind_for_mime(&mime);
            Box::pin(async move {
                let fail = |m: &str| Err(glib::Error::new(gio::IOErrorEnum::Failed, m));
                let (Some(kind), Some(fetch)) = (kind, fetch) else {
                    return fail("unsupported clipboard format");
                };
                let limit = if kind == ClipKind::Files {
                    FILES_TIMEOUT
                } else {
                    TIMEOUT
                };
                let data = match glib::future_with_timeout(limit, fetch(kind)).await {
                    Ok(Some(d)) => d,
                    Ok(None) => return fail("the remote computer could not provide the data"),
                    Err(_) => return fail("timed out waiting for the remote computer"),
                };
                let bytes = data_for_mime(&mime, data);
                match stream.write_all_future(bytes, io_priority).await {
                    Ok((_, _, None)) => Ok(()),
                    Ok((_, _, Some(e))) | Err((_, e)) => Err(e),
                }
            })
        }
    }
}

glib::wrapper! {
    /// Content provider backed by the remote clipboard.
    pub struct RemoteProvider(ObjectSubclass<imp::RemoteProvider>) @extends gdk::ContentProvider;
}

impl RemoteProvider {
    /// Provider offering `kinds`, fetching data through `fetch`.
    pub fn new(kinds: &[ClipKind], fetch: Fetch) -> Self {
        let p: Self = glib::Object::new();
        use gtk4::subclass::prelude::ObjectSubclassIsExt as _;
        let imp = p.imp();
        *imp.kinds.borrow_mut() = kinds.to_vec();
        *imp.fetch.borrow_mut() = Some(fetch);
        p
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mime_mapping() {
        assert_eq!(
            kind_for_mime("text/plain;charset=utf-8"),
            Some(ClipKind::Text)
        );
        assert_eq!(kind_for_mime("image/png"), Some(ClipKind::Image));
        assert_eq!(
            kind_for_mime("x-special/gnome-copied-files"),
            Some(ClipKind::Files)
        );
        assert_eq!(kind_for_mime("application/x-foo"), None);
        assert_eq!(
            data_for_mime(
                "x-special/gnome-copied-files",
                b"file:///a\r\nfile:///b\r\n".to_vec()
            ),
            b"copy\nfile:///a\nfile:///b".to_vec()
        );
        assert_eq!(data_for_mime("text/uri-list", b"x".to_vec()), b"x".to_vec());
    }
}
