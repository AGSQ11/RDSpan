//! The `rdp://` URI scheme (RDWeb, browsers). The query is a list of
//! `key=type:value` pairs, URL encoded, with the same keys as `.rdp` files:
//! `rdp://full%20address=s:srv:3390&username=s:bob&audiomode=i:2`.
//!
//! Only a subset of keys is honoured (display, redirection, credentials
//! prompt, experience). Others are reported and ignored, so a link cannot set
//! an alternate shell, the authentication level, an RD Gateway, a second
//! target (`alternate full address`) or the CredSSP/security-layer policy.

use rdspan_core::rdpfile::parse_rdp;
use rdspan_core::settings::ConnectionSettings;

/// `.rdp` keys a URI may set.
const ALLOWED: &[&str] = &[
    "full address",
    "server port",
    "username",
    "domain",
    "prompt for credentials",
    "administrative session",
    "connect to console",
    "screen mode id",
    "desktopwidth",
    "desktopheight",
    "session bpp",
    "smart sizing",
    "dynamic resolution",
    "use multimon",
    "span monitors",
    "selectedmonitors",
    "displayconnectionbar",
    "pinconnectionbar",
    "audiomode",
    "audiocapturemode",
    "audioqualitymode",
    "keyboardhook",
    "redirectclipboard",
    "redirectprinters",
    "redirectcomports",
    "redirectsmartcards",
    "redirectwebauthn",
    "redirectlocation",
    "drivestoredirect",
    "usbdevicestoredirect",
    "camerastoredirect",
    "connection type",
    "networkautodetect",
    "bandwidthautodetect",
    "compression",
    "videoplaybackmode",
    "bitmapcachepersistenable",
    "disable wallpaper",
    "allow font smoothing",
    "allow desktop composition",
    "disable full window drag",
    "disable menu anims",
    "disable themes",
    "autoreconnection enabled",
];

/// Whether `arg` looks like an `rdp:` URI.
pub fn is_rdp_uri(arg: &str) -> bool {
    arg.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("rdp:"))
}

/// Decode `%XX` escapes. Invalid escapes are kept literally.
fn percent_decode(s: &str) -> Result<String, String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push(h * 16 + l);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    let s = String::from_utf8(out).map_err(|_| "URI is not valid UTF-8".to_string())?;
    if s.chars().any(char::is_control) {
        return Err("URI contains a control character".into());
    }
    Ok(s)
}

fn hex(c: u8) -> Option<u8> {
    (c as char).to_digit(16).map(|d| d as u8)
}

/// Parse an `rdp:` URI into settings plus a list of ignored keys.
pub fn parse_uri(uri: &str) -> Result<(ConnectionSettings, Vec<String>), String> {
    if !is_rdp_uri(uri) {
        return Err("not an rdp: URI".into());
    }
    let mut rest = &uri[4..];
    rest = rest.strip_prefix("//").unwrap_or(rest);
    rest = rest.strip_prefix('?').unwrap_or(rest);
    let rest = rest.trim_end_matches('/');
    if rest.is_empty() {
        return Err("the URI names no computer".into());
    }
    // `rdp://host[:port]` shorthand.
    if !rest.contains('=') {
        let host = percent_decode(rest)?;
        let mut s = ConnectionSettings::default();
        s.set_full_address(&host, rdspan_core::settings::DEFAULT_PORT);
        return Ok((s, Vec::new()));
    }
    let mut text = String::new();
    let mut ignored = Vec::new();
    for pair in rest.split('&').filter(|p| !p.is_empty()) {
        let Some((k, v)) = pair.split_once('=') else {
            ignored.push(pair.to_string());
            continue;
        };
        let key = percent_decode(k)?.trim().to_ascii_lowercase();
        let value = percent_decode(v)?;
        // The value must be `t:data` with t one of s, i.
        let typed = matches!(value.split_once(':'), Some((t, _)) if t == "s" || t == "i");
        if !ALLOWED.contains(&key.as_str()) || !typed {
            ignored.push(key);
            continue;
        }
        text.push_str(&format!("{key}:{value}\r\n"));
    }
    let settings = parse_rdp(&text).map_err(|e| e.to_string())?;
    if settings.host().is_empty() {
        return Err("the URI names no computer (full address)".into());
    }
    Ok((settings, ignored))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdspan_core::settings::{AudioMode, ScreenMode};

    #[test]
    fn host_shorthand() {
        let (s, ig) = parse_uri("rdp://srv.example:3390/").unwrap();
        assert_eq!((s.host(), s.port()), ("srv.example", 3390));
        assert!(ig.is_empty());
        assert_eq!(parse_uri("RDP:host").unwrap().0.host(), "host");
    }

    #[test]
    fn key_value_pairs() {
        let (s, ig) = parse_uri(
            "rdp://full%20address=s:srv:3390&username=s:bob&audiomode=i:2&screen%20mode%20id=i:1\
             &desktopwidth=i:1024&drivestoredirect=s:*&alternate%20shell=s:cmd.exe",
        )
        .unwrap();
        assert_eq!((s.host(), s.port()), ("srv", 3390));
        assert_eq!(s.username, "bob");
        assert_eq!(s.audio_mode, AudioMode::DoNotPlay);
        assert_eq!(s.screen_mode, ScreenMode::Windowed);
        assert_eq!(s.desktop_width, Some(1024));
        assert_eq!(s.drives_to_redirect.to_rdp_value(), "*");
        assert_eq!(ig, ["alternate shell"]);
        assert!(s.alternate_shell.is_empty());
    }

    #[test]
    fn security_keys_are_not_settable_from_a_uri() {
        let (s, ig) = parse_uri(
            "rdp://full%20address=s:real&authentication%20level=i:0\
             &gatewayhostname=s:evil.example&gatewayusagemethod=i:1\
             &gatewaycredentialssource=i:4&gatewayprofileusagemethod=i:1\
             &promptcredentialonce=i:1&enablecredsspsupport=i:0\
             &negotiate%20security%20layer=i:0&alternate%20full%20address=s:other\
             &remoteapplicationprogram=s:calc",
        )
        .unwrap();
        assert_eq!(s.host(), "real");
        assert_eq!(s.gateway_hostname, "");
        assert_eq!(
            s.authentication_level,
            rdspan_core::settings::AuthenticationLevel::Warn
        );
        for k in [
            "authentication level",
            "gatewayhostname",
            "gatewayusagemethod",
            "gatewaycredentialssource",
            "gatewayprofileusagemethod",
            "promptcredentialonce",
            "enablecredsspsupport",
            "negotiate security layer",
            "alternate full address",
            "remoteapplicationprogram",
        ] {
            assert!(ig.iter().any(|i| i == k), "{k} must be ignored");
            assert!(!ALLOWED.contains(&k));
        }
    }

    #[test]
    fn rejects_bad_input() {
        assert!(parse_uri("rdp://").is_err());
        assert!(parse_uri("http://x").is_err());
        assert!(parse_uri("rdp://username=s:bob").is_err());
        // An encoded newline cannot smuggle a second line.
        assert!(parse_uri("rdp://full%20address=s:a%0Aalternate%20shell:s:x").is_err());
    }
}
