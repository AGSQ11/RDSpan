//! Pure data conversions between local (UTF-8, LF, PNG, plain HTML) and Windows
//! clipboard (UTF-16LE with CRLF, DIB, CF_HTML) representations, plus the loop guard.

use ironrdp_cliprdr_format::{bitmap, html};

use super::ClipKind;

/// Windows `CF_*` and private format ids used by this client.
pub mod ids {
    /// `CF_TEXT` (ANSI).
    pub const CF_TEXT: u32 = 1;
    /// `CF_DIB`.
    pub const CF_DIB: u32 = 8;
    /// `CF_UNICODETEXT`.
    pub const CF_UNICODETEXT: u32 = 13;
    /// `CF_DIBV5`.
    pub const CF_DIBV5: u32 = 17;
    /// Private id we assign to the registered format "PNG".
    pub const PNG: u32 = 0xC0A0;
    /// Private id we assign to the registered format "HTML Format".
    pub const HTML: u32 = 0xC0A1;
    /// Registered format name of PNG images.
    pub const PNG_NAME: &str = "PNG";
    /// Registered format name of CF_HTML.
    pub const HTML_NAME: &str = "HTML Format";
    /// Registered format name of the file list.
    pub const FILE_LIST_NAME: &str = "FileGroupDescriptorW";
}

/// Concrete wire representation behind a [`ClipKind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wire {
    /// `CF_UNICODETEXT`.
    UnicodeText,
    /// `CF_TEXT`.
    AnsiText,
    /// `CF_HTML`.
    Html,
    /// Registered "PNG".
    Png,
    /// `CF_DIB`.
    Dib,
    /// `CF_DIBV5`.
    DibV5,
    /// `FileGroupDescriptorW`.
    FileList,
}

impl Wire {
    /// The UI-level kind.
    pub fn kind(self) -> ClipKind {
        match self {
            Self::UnicodeText | Self::AnsiText => ClipKind::Text,
            Self::Html => ClipKind::Html,
            Self::Png | Self::Dib | Self::DibV5 => ClipKind::Image,
            Self::FileList => ClipKind::Files,
        }
    }

    /// Wire representation of a format we offered, from its id.
    pub fn from_local_id(id: u32) -> Option<Self> {
        match id {
            ids::CF_UNICODETEXT => Some(Self::UnicodeText),
            ids::CF_DIB => Some(Self::Dib),
            ids::CF_DIBV5 => Some(Self::DibV5),
            ids::PNG => Some(Self::Png),
            ids::HTML => Some(Self::Html),
            _ => None,
        }
    }
}

/// Remote formats (id and optional registered name) mapped, per kind, to the wire
/// representations that can be requested, best first (e.g. image: PNG, DIBV5, DIB; a server
/// may advertise a format and still fail to serve it, so callers fall back down the list).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteFormats {
    /// Text formats.
    pub text: Vec<(u32, Wire)>,
    /// `HTML Format`.
    pub html: Vec<(u32, Wire)>,
    /// Image formats.
    pub image: Vec<(u32, Wire)>,
    /// `FileGroupDescriptorW`.
    pub files: Vec<(u32, Wire)>,
}

fn rank(w: Wire) -> u8 {
    match w {
        Wire::Png => 0,
        Wire::DibV5 => 1,
        Wire::Dib => 2,
        Wire::UnicodeText => 0,
        Wire::AnsiText => 1,
        Wire::Html | Wire::FileList => 0,
    }
}

impl RemoteFormats {
    /// Map a remote format list `(id, name)`.
    pub fn from_list(list: &[(u32, Option<String>)]) -> Self {
        let mut r = Self::default();
        for (id, name) in list {
            let id = *id;
            match name.as_deref() {
                Some(ids::HTML_NAME) => r.html.push((id, Wire::Html)),
                Some(ids::PNG_NAME) | Some("image/png") => r.image.push((id, Wire::Png)),
                Some(ids::FILE_LIST_NAME) => r.files.push((id, Wire::FileList)),
                Some(_) => {}
                None => match id {
                    ids::CF_UNICODETEXT => r.text.push((id, Wire::UnicodeText)),
                    ids::CF_TEXT => r.text.push((id, Wire::AnsiText)),
                    ids::CF_DIBV5 => r.image.push((id, Wire::DibV5)),
                    ids::CF_DIB => r.image.push((id, Wire::Dib)),
                    _ => {}
                },
            }
        }
        r.text.sort_by_key(|(_, w)| rank(*w));
        r.image.sort_by_key(|(_, w)| rank(*w));
        r
    }

    /// Kinds that can be requested, in a stable order.
    pub fn kinds(&self) -> Vec<ClipKind> {
        let mut v = Vec::new();
        for (kind, list) in [
            (ClipKind::Files, &self.files),
            (ClipKind::Text, &self.text),
            (ClipKind::Html, &self.html),
            (ClipKind::Image, &self.image),
        ] {
            if !list.is_empty() {
                v.push(kind);
            }
        }
        v
    }

    /// Candidate formats to request for `kind`, best first.
    pub fn get(&self, kind: ClipKind) -> &[(u32, Wire)] {
        match kind {
            ClipKind::Text => &self.text,
            ClipKind::Html => &self.html,
            ClipKind::Image => &self.image,
            ClipKind::Files => &self.files,
        }
    }
}

/// Local kinds to the formats offered to the server `(id, registered name)`.
pub fn local_formats(kinds: &[ClipKind]) -> Vec<(u32, Option<&'static str>)> {
    let mut v = Vec::new();
    if kinds.contains(&ClipKind::Text) {
        v.push((ids::CF_UNICODETEXT, None));
    }
    if kinds.contains(&ClipKind::Html) {
        v.push((ids::HTML, Some(ids::HTML_NAME)));
    }
    if kinds.contains(&ClipKind::Image) {
        v.push((ids::PNG, Some(ids::PNG_NAME)));
        v.push((ids::CF_DIB, None));
        v.push((ids::CF_DIBV5, None));
    }
    v
}

/// UTF-8 text with LF to the `CF_UNICODETEXT` payload (UTF-16LE, CRLF, NUL terminated).
pub fn text_to_unicode(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() * 2 + 2);
    let mut prev_cr = false;
    let push = |u: u16, out: &mut Vec<u8>| out.extend_from_slice(&u.to_le_bytes());
    for ch in text.chars() {
        match ch {
            '\r' => {
                prev_cr = true;
                push(0x0D, &mut out);
            }
            '\n' => {
                if !prev_cr {
                    push(0x0D, &mut out);
                }
                prev_cr = false;
                push(0x0A, &mut out);
            }
            c => {
                prev_cr = false;
                let mut buf = [0u16; 2];
                for u in c.encode_utf16(&mut buf) {
                    push(*u, &mut out);
                }
            }
        }
    }
    push(0, &mut out);
    out
}

/// `CF_UNICODETEXT` payload to UTF-8 text with LF (stops at the first NUL).
pub fn unicode_to_text(data: &[u8]) -> String {
    let units: Vec<u16> = data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|u| *u != 0)
        .collect();
    String::from_utf16_lossy(&units).replace("\r\n", "\n")
}

/// Windows-1252 for 0x80..=0x9F (the undefined bytes map to the C1 controls).
const CP1252: [char; 32] = [
    '\u{20AC}', '\u{81}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{8D}', '\u{017D}', '\u{8F}',
    '\u{90}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{9D}', '\u{017E}', '\u{0178}',
];

/// `CF_TEXT` payload (ANSI, decoded as Windows-1252, the inverse of [`text_to_ansi`]) to
/// text with LF.
pub fn ansi_to_text(data: &[u8]) -> String {
    data.iter()
        .take_while(|b| **b != 0)
        .map(|b| match *b {
            0x80..=0x9F => CP1252[usize::from(*b - 0x80)],
            b => char::from(b),
        })
        .collect::<String>()
        .replace("\r\n", "\n")
}

/// UTF-8 text with LF to the `CF_TEXT` payload: Windows-1252, CRLF line ends (an existing
/// CRLF stays one), NUL terminated; characters that are not in the code page become `?`.
pub fn text_to_ansi(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() + 1);
    let mut prev_cr = false;
    for c in text.chars() {
        match c {
            '\r' => {
                prev_cr = true;
                out.push(b'\r');
                continue;
            }
            '\n' => {
                if !prev_cr {
                    out.push(b'\r');
                }
                out.push(b'\n');
            }
            c => out.push(match u32::from(c) {
                u @ (0..=0x7F | 0xA0..=0xFF) => u8::try_from(u).unwrap_or(b'?'),
                _ => CP1252
                    .iter()
                    .position(|t| *t == c)
                    .and_then(|i| u8::try_from(0x80 + i).ok())
                    .unwrap_or(b'?'),
            }),
        }
        prev_cr = false;
    }
    out.push(0);
    out
}

/// Conversion failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ConvertError(pub String);

/// Convert a payload received from the server into the neutral form for the UI
/// (text: UTF-8, html: plain HTML fragment, image: PNG).
pub fn from_wire(wire: Wire, data: &[u8]) -> Result<Vec<u8>, ConvertError> {
    let err = |what: &str, e: &dyn std::fmt::Display| ConvertError(format!("{what}: {e}"));
    match wire {
        Wire::UnicodeText => Ok(unicode_to_text(data).into_bytes()),
        Wire::AnsiText => Ok(ansi_to_text(data).into_bytes()),
        Wire::Html => html::cf_html_to_plain_html(data)
            .map(|s| s.as_bytes().to_vec())
            .map_err(|e| err("CF_HTML", &e)),
        Wire::Png => Ok(data.to_vec()),
        Wire::Dib => bitmap::dib_to_png(data).map_err(|e| err("CF_DIB", &e)),
        Wire::DibV5 => bitmap::dibv5_to_png(data).map_err(|e| err("CF_DIBV5", &e)),
        Wire::FileList => Err(ConvertError("file list is not a data format".into())),
    }
}

/// Convert neutral UI data (text: UTF-8, html: plain fragment, image: PNG) into the
/// payload for the requested wire format.
pub fn to_wire(wire: Wire, data: &[u8]) -> Result<Vec<u8>, ConvertError> {
    let err = |what: &str, e: &dyn std::fmt::Display| ConvertError(format!("{what}: {e}"));
    match wire {
        Wire::UnicodeText => Ok(text_to_unicode(&String::from_utf8_lossy(data))),
        Wire::AnsiText => Ok(text_to_ansi(&String::from_utf8_lossy(data))),
        Wire::Html => {
            let s = std::str::from_utf8(data).map_err(|e| err("html utf-8", &e))?;
            let mut v = html::plain_html_to_cf_html(s).into_bytes();
            v.push(0);
            Ok(v)
        }
        Wire::Png => Ok(data.to_vec()),
        Wire::Dib => bitmap::png_to_cf_dib(data).map_err(|e| err("png->dib", &e)),
        Wire::DibV5 => bitmap::png_to_cf_dibv5(data).map_err(|e| err("png->dibv5", &e)),
        Wire::FileList => Err(ConvertError("file list is not a data format".into())),
    }
}

/// Content fingerprint used to recognise our own clipboard data coming back: hash of the
/// first 4 KiB, the total length and the kind.
pub fn fingerprint(kind: ClipKind, data: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (kind as u8).hash(&mut h);
    data.len().hash(&mut h);
    data[..data.len().min(4096)].hash(&mut h);
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(id: u32, n: &str) -> (u32, Option<String>) {
        (id, Some(n.to_string()))
    }

    #[test]
    fn ansi_text_round_trips_and_keeps_crlf() {
        // Existing CRLF is not doubled; bare LF becomes CRLF.
        assert_eq!(text_to_ansi("a\r\nb\nc"), b"a\r\nb\r\nc\0");
        assert_eq!(text_to_ansi("a\r\n"), b"a\r\n\0");
        // cp1252 both ways, including 0x80..0x9F; unmappable becomes '?'.
        assert_eq!(
            text_to_ansi("\u{20AC}\u{201C}x\u{e9}"),
            [0x80, 0x93, b'x', 0xE9, 0]
        );
        assert_eq!(text_to_ansi("\u{4e2d}\u{1F600}"), b"??\0");
        // Line ends are the one intended difference (LF <-> CRLF).
        let all: Vec<u8> = (1..=255).filter(|b| *b != 10 && *b != 13).collect();
        let text = ansi_to_text(&all);
        assert_eq!(&text_to_ansi(&text)[..all.len()], all.as_slice());
        assert_eq!(
            from_wire(
                Wire::AnsiText,
                &to_wire(Wire::AnsiText, "h\u{e9}llo\n".as_bytes()).unwrap()
            )
            .unwrap(),
            "h\u{e9}llo\n".as_bytes()
        );
    }

    #[test]
    fn remote_mapping_prefers_best_formats() {
        let r = RemoteFormats::from_list(&[
            (ids::CF_TEXT, None),
            (ids::CF_UNICODETEXT, None),
            (ids::CF_DIB, None),
            (ids::CF_DIBV5, None),
            named(0xC123, "HTML Format"),
            named(0xC124, "FileGroupDescriptorW"),
        ]);
        assert_eq!(r.text, vec![(13, Wire::UnicodeText), (1, Wire::AnsiText)]);
        assert_eq!(r.image, vec![(17, Wire::DibV5), (8, Wire::Dib)]);
        assert_eq!(r.html, vec![(0xC123, Wire::Html)]);
        assert_eq!(r.files, vec![(0xC124, Wire::FileList)]);
        assert_eq!(
            r.kinds(),
            vec![
                ClipKind::Files,
                ClipKind::Text,
                ClipKind::Html,
                ClipKind::Image
            ]
        );
        let r = RemoteFormats::from_list(&[(ids::CF_DIB, None), named(0xC200, "PNG"), (1, None)]);
        assert_eq!(r.image, vec![(0xC200, Wire::Png), (8, Wire::Dib)]);
        assert_eq!(r.text, vec![(1, Wire::AnsiText)]);
        assert_eq!(r.get(ClipKind::Image)[0].1, Wire::Png);
        assert_eq!(
            RemoteFormats::from_list(&[(2, None), (15, None)]).kinds(),
            vec![]
        );
    }

    #[test]
    fn local_mapping() {
        let v = local_formats(&[ClipKind::Text, ClipKind::Image, ClipKind::Html]);
        let ids: Vec<u32> = v.iter().map(|f| f.0).collect();
        assert_eq!(ids, vec![13, ids::HTML, ids::PNG, 8, 17]);
        assert!(local_formats(&[]).is_empty());
        assert_eq!(Wire::from_local_id(8), Some(Wire::Dib));
        assert_eq!(Wire::from_local_id(99), None);
        assert_eq!(Wire::Dib.kind(), ClipKind::Image);
    }

    #[test]
    fn utf16_crlf() {
        let w = text_to_unicode("a\nb\r\nc\u{1F600}");
        let units: Vec<u16> = w
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(&units[..6], &[0x61, 0x0D, 0x0A, 0x62, 0x0D, 0x0A]);
        assert_eq!(*units.last().unwrap(), 0);
        assert_eq!(unicode_to_text(&w), "a\nb\nc\u{1F600}");
        assert_eq!(unicode_to_text(&[]), "");
        // Odd trailing byte and data after NUL are ignored.
        assert_eq!(unicode_to_text(&[0x61, 0, 0, 0, 0x62, 0, 0x63]), "a");
        assert_eq!(ansi_to_text(b"x\r\ny\0zz"), "x\ny");
    }

    #[test]
    fn html_round_trip() {
        let frag = "<b>bold</b> & <i>it</i>";
        let w = to_wire(Wire::Html, frag.as_bytes()).unwrap();
        assert!(w.starts_with(b"Version:0.9"));
        assert_eq!(from_wire(Wire::Html, &w).unwrap(), frag.as_bytes());
        assert!(from_wire(Wire::Html, b"garbage").is_err());
    }

    #[test]
    fn png_dib_round_trip() {
        // 2x1 RGBA PNG.
        let mut png = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png, 2, 1);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            w.write_image_data(&[255, 0, 0, 255, 0, 255, 0, 255])
                .unwrap();
        }
        for wire in [Wire::Dib, Wire::DibV5] {
            let dib = to_wire(wire, &png).unwrap();
            let back = from_wire(wire, &dib).unwrap();
            assert_eq!(&back[..8], b"\x89PNG\r\n\x1a\n");
        }
        assert!(to_wire(Wire::Dib, b"not a png").is_err());
        assert!(from_wire(Wire::Dib, b"short").is_err());
    }

    #[test]
    fn fingerprints() {
        let a = fingerprint(ClipKind::Text, b"hello");
        assert_eq!(a, fingerprint(ClipKind::Text, b"hello"));
        assert_ne!(a, fingerprint(ClipKind::Text, b"hellp"));
        assert_ne!(a, fingerprint(ClipKind::Html, b"hello"));
        assert_eq!(ansi_to_text(b"\x80\x93x\x94"), "\u{20AC}\u{201C}x\u{201D}");
    }
}
