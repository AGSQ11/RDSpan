//! `.rdp` file reading and writing.
//!
//! Reader: accepts UTF-16LE with BOM (what mstsc writes), UTF-16BE with BOM,
//! UTF-16LE without BOM (detected by a NUL high byte), and UTF-8 with or
//! without BOM; CRLF or LF; blank lines; and binary (`:b:`) lines such as
//! `password 51:b:...`, which are ignored. Keys are matched case-insensitively
//! (mstsc does the same). Unknown keys are preserved in
//! [`ConnectionSettings::extra`] with their original spelling.
//!
//! Tolerance policy: mstsc ignores lines it cannot parse. [`parse_rdp`] and
//! [`load_rdp`] therefore skip bad lines, log each with `tracing::warn!`, and
//! return `Ok`. Callers that want to report them use [`parse_rdp_report`]
//! (returns the bad lines next to the settings) or [`parse_rdp_strict`]
//! (returns [`RdpFileError::Parse`]).
//!
//! Writer: UTF-16LE with BOM and CRLF line endings. Keys appear in the order of
//! mstsc's `Default.rdp`, then the remaining keys alphabetically. A key is
//! written when it is part of the `Default.rdp` key set or differs from its
//! default, so reading back always reproduces the settings exactly. Passwords
//! are never written (and a `password` key found in a file is discarded).
//! Like mstsc, a port other than 3389 is written inside `full address:s:`
//! (`host:3390`, `[::1]:3390`) and no `server port:i:` line is emitted; both
//! forms are read, and an embedded port wins over `server port`. Keys
//! `signature` and `signscope` are dropped on write (a rewritten file would
//! carry a stale signature), `winposstr` is written only when non-empty, and
//! the file is saved atomically (temporary file, then rename).
//!
//! Limitation: binary (`:b:`) lines are ignored when reading and therefore not
//! preserved when the file is saved again.
//!
//! Input is normalised before parsing: line endings (CRLF, LF, lone CR, CR CR LF)
//! are unified, keys, type tags and integer values are trimmed, and a key that
//! repeats an earlier key in another letter case is folded onto the first
//! spelling (last value wins). A no-BOM file that is not valid UTF-8 is decoded as Latin-1.

use std::collections::HashMap;
use std::path::Path;

use ironrdp_propertyset::{PropertySet, Value};

use crate::settings::{
    AudioCaptureMode, AudioMode, AudioQualityMode, AuthenticationLevel, ColorDepth,
    ConnectionSettings, ConnectionType, DEFAULT_PORT, GatewayCredentialsSource, GatewayUsageMethod,
    KeyboardHook, RedirectDrives, ScreenMode, VideoCaptureQuality, VideoPlaybackMode,
    split_host_port,
};

/// Errors from reading or writing `.rdp` files.
#[derive(Debug, thiserror::Error)]
pub enum RdpFileError {
    /// File system error.
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    /// The bytes are not valid text in a supported encoding.
    #[error("encoding error: {0}")]
    Encoding(String),
    /// Lines that could not be parsed (each entry is `line N: <text>`).
    #[error("malformed lines: {0:?}")]
    Parse(Vec<String>),
}

/// Key order of a stock Windows `Default.rdp`; other keys follow alphabetically.
const KEY_ORDER: &[&str] = &[
    "screen mode id",
    "use multimon",
    "desktopwidth",
    "desktopheight",
    "session bpp",
    "winposstr",
    "compression",
    "keyboardhook",
    "audiocapturemode",
    "videoplaybackmode",
    "connection type",
    "networkautodetect",
    "bandwidthautodetect",
    "displayconnectionbar",
    "enableworkspacereconnect",
    "disable wallpaper",
    "allow font smoothing",
    "allow desktop composition",
    "disable full window drag",
    "disable menu anims",
    "disable themes",
    "disable cursor setting",
    "bitmapcachepersistenable",
    "full address",
    "audiomode",
    "redirectprinters",
    "redirectlocation",
    "redirectcomports",
    "redirectsmartcards",
    "redirectwebauthn",
    "redirectclipboard",
    "redirectposdevices",
    "autoreconnection enabled",
    "authentication level",
    "prompt for credentials",
    "negotiate security layer",
    "remoteapplicationmode",
    "alternate shell",
    "shell working directory",
    "gatewayhostname",
    "gatewayusagemethod",
    "gatewaycredentialssource",
    "gatewayprofileusagemethod",
    "promptcredentialonce",
    "gatewaybrokeringtype",
    "use redirection server name",
    "rdgiskdcproxy",
    "kdcproxyname",
    "enablerdsaadauth",
    "drivestoredirect",
];

fn is_default_key(key: &str) -> bool {
    KEY_ORDER.iter().any(|k| k.eq_ignore_ascii_case(key))
}

// ---------------------------------------------------------------------------
// Decoding
// ---------------------------------------------------------------------------

fn decode_utf16(bytes: &[u8], little_endian: bool) -> Result<String, RdpFileError> {
    if !bytes.len().is_multiple_of(2) {
        return Err(RdpFileError::Encoding(
            "odd number of bytes in UTF-16 data".into(),
        ));
    }
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| {
            if little_endian {
                u16::from_le_bytes([c[0], c[1]])
            } else {
                u16::from_be_bytes([c[0], c[1]])
            }
        })
        .collect();
    String::from_utf16(&units).map_err(|e| RdpFileError::Encoding(format!("invalid UTF-16: {e}")))
}

/// Decodes the raw bytes of a `.rdp` file to text (BOM removed).
pub fn decode_rdp_bytes(bytes: &[u8]) -> Result<String, RdpFileError> {
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return decode_utf16(rest, true);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return decode_utf16(rest, false);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8(rest.to_vec())
            .map_err(|e| RdpFileError::Encoding(format!("invalid UTF-8: {e}")));
    }
    // UTF-16LE without BOM: ASCII-range text has a zero high byte.
    if bytes.len() >= 2 && bytes[0] != 0 && bytes[1] == 0 {
        return decode_utf16(bytes, true);
    }
    // No BOM: UTF-8, or Latin-1 when the bytes are not valid UTF-8 (hand-edited
    // files from legacy tools).
    match std::str::from_utf8(bytes) {
        Ok(t) => Ok(t.to_owned()),
        Err(e) => {
            tracing::warn!("`.rdp` file is not valid UTF-8 ({e}); decoding as Latin-1");
            Ok(bytes.iter().map(|&b| b as char).collect())
        }
    }
}

/// Canonicalises line endings: `\r\n`, lone `\r` and `\r\r\n` all become `\n`
/// (a doubled `\r` yields one extra blank line, which is skipped later).
fn canonical_eol(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Trims keys, type tags and integer values on every line (mstsc tolerates
/// `screen mode id:i:1 `). Line count is preserved so error line numbers stay
/// valid. String values are kept verbatim. A key that repeats an earlier key
/// with different letter case is rewritten to the first spelling, so the
/// property set sees one key and the last value wins deterministically; unknown
/// keys therefore keep the spelling of their first occurrence.
fn normalize_lines(text: &str) -> String {
    let mut first_spelling: HashMap<String, String> = HashMap::new();
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let mut parts = line.splitn(3, ':');
        match (parts.next(), parts.next(), parts.next()) {
            (Some(k), Some(ty), Some(v)) => {
                let ty = ty.trim();
                let k = k.trim();
                let k = first_spelling
                    .entry(k.to_ascii_lowercase())
                    .or_insert_with(|| k.to_owned());
                out.push_str(k);
                out.push(':');
                out.push_str(ty);
                out.push(':');
                out.push_str(if ty == "i" { v.trim() } else { v });
            }
            _ => out.push_str(line),
        }
        out.push('\n');
    }
    out
}

/// Loads a `.rdp` file (see the module docs for accepted encodings and the
/// tolerance policy).
pub fn load_rdp(path: &Path) -> Result<ConnectionSettings, RdpFileError> {
    let bytes = std::fs::read(path)?;
    let text = decode_rdp_bytes(&bytes)?;
    parse_rdp(&text)
}

/// Parses `.rdp` text, ignoring (and logging) bad lines.
pub fn parse_rdp(text: &str) -> Result<ConnectionSettings, RdpFileError> {
    let (settings, bad) = parse_rdp_report(text);
    for line in &bad {
        tracing::warn!("ignoring malformed .rdp line: {line}");
    }
    Ok(settings)
}

/// Like [`parse_rdp`] but fails with [`RdpFileError::Parse`] if any line was bad.
pub fn parse_rdp_strict(text: &str) -> Result<ConnectionSettings, RdpFileError> {
    let (settings, bad) = parse_rdp_report(text);
    if bad.is_empty() {
        Ok(settings)
    } else {
        Err(RdpFileError::Parse(bad))
    }
}

/// Parses `.rdp` text and returns the settings together with the description
/// (`line N: <text>`) of every line that was skipped. Blank lines and binary
/// (`:b:`) lines are not reported.
pub fn parse_rdp_report(text: &str) -> (ConnectionSettings, Vec<String>) {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let text = canonical_eol(text);
    let parsed = ironrdp_rdpfile::parse(&normalize_lines(&text));
    let lines: Vec<&str> = text.lines().collect();
    let mut bad = Vec::new();
    for err in &parsed.errors {
        let raw = lines.get(err.line.wrapping_sub(1)).copied().unwrap_or("");
        if raw.trim().is_empty() {
            continue;
        }
        if let ironrdp_rdpfile::ErrorKind::UnknownType { ty, .. } = &err.kind
            && ty == "b"
        {
            continue;
        }
        bad.push(format!("line {}: {}", err.line, raw));
    }
    (settings_from_properties(parsed.properties), bad)
}

// ---------------------------------------------------------------------------
// Properties -> settings
// ---------------------------------------------------------------------------

struct Reader {
    /// lowercase key -> (original key, value)
    map: HashMap<String, (String, Value)>,
}

impl Reader {
    fn new(props: PropertySet) -> Self {
        let mut map = HashMap::new();
        for (k, v) in props {
            map.insert(k.to_ascii_lowercase(), (k.into_owned(), v));
        }
        Self { map }
    }

    fn int(&mut self, key: &str) -> Option<i64> {
        match self.map.get(key) {
            Some((_, Value::Int(i))) => {
                let i = *i;
                self.map.remove(key);
                Some(i)
            }
            Some((_, Value::Str(_))) => {
                tracing::warn!("ignoring .rdp key '{key}': expected integer");
                self.map.remove(key);
                None
            }
            None => None,
        }
    }

    fn string(&mut self, key: &str) -> Option<String> {
        match self.map.get(key) {
            Some((_, Value::Str(s))) => {
                let s = s.clone();
                self.map.remove(key);
                Some(s)
            }
            Some((_, Value::Int(i))) => {
                // mstsc tolerates a number where a string is expected.
                let s = i.to_string();
                self.map.remove(key);
                Some(s)
            }
            None => None,
        }
    }

    fn bool(&mut self, key: &str, dst: &mut bool) {
        if let Some(i) = self.int(key) {
            *dst = i != 0;
        }
    }

    fn num<T: TryFrom<i64>>(&mut self, key: &str, dst: &mut T) {
        if let Some(i) = self.int(key) {
            match T::try_from(i) {
                Ok(v) => *dst = v,
                Err(_) => tracing::warn!("ignoring .rdp key '{key}': value {i} out of range"),
            }
        }
    }

    fn opt<T: TryFrom<i64>>(&mut self, key: &str, dst: &mut Option<T>) {
        if let Some(i) = self.int(key) {
            match T::try_from(i) {
                Ok(v) => *dst = Some(v),
                Err(_) => tracing::warn!("ignoring .rdp key '{key}': value {i} out of range"),
            }
        }
    }

    fn str(&mut self, key: &str, dst: &mut String) {
        if let Some(s) = self.string(key) {
            *dst = s;
        }
    }

    fn en<E>(&mut self, key: &str, dst: &mut E, conv: fn(i64) -> Option<E>) {
        if let Some(i) = self.int(key) {
            match conv(i) {
                Some(v) => *dst = v,
                None => tracing::warn!("ignoring .rdp key '{key}': unknown value {i}"),
            }
        }
    }
}

macro_rules! conv {
    ($name:ident, $ty:ty, [$($v:ident),+]) => {
        fn $name(i: i64) -> Option<$ty> {
            $( if i == <$ty>::$v as i64 { return Some(<$ty>::$v); } )+
            None
        }
    };
}

conv!(c_screen_mode, ScreenMode, [Windowed, FullScreen]);
conv!(c_depth, ColorDepth, [Bpp15, Bpp16, Bpp24, Bpp32]);
conv!(c_audio_mode, AudioMode, [PlayLocal, PlayRemote, DoNotPlay]);
conv!(c_audio_capture, AudioCaptureMode, [Disabled, Enabled]);
conv!(c_audio_quality, AudioQualityMode, [Dynamic, Medium, High]);
conv!(
    c_kbd_hook,
    KeyboardHook,
    [Local, Remote, FullScreenOnly, RemoteApp]
);
conv!(
    c_conn_type,
    ConnectionType,
    [
        Modem,
        LowSpeedBroadband,
        Satellite,
        HighSpeedBroadband,
        Wan,
        Lan,
        AutoDetect
    ]
);
conv!(
    c_auth_level,
    AuthenticationLevel,
    [ConnectWithoutWarning, DoNotConnect, Warn, NoRequirement]
);
conv!(
    c_gw_usage,
    GatewayUsageMethod,
    [Never, Always, AutoDetect, DefaultSettings, BypassLocal]
);
conv!(
    c_gw_cred,
    GatewayCredentialsSource,
    [
        NtlmPassword,
        SmartCard,
        CurrentUser,
        Prompt,
        AskLater,
        Cookie
    ]
);
conv!(c_video_playback, VideoPlaybackMode, [Disabled, Enabled]);
conv!(
    c_video_quality,
    VideoCaptureQuality,
    [HighCompression, Medium, HighQuality]
);

fn settings_from_properties(props: PropertySet) -> ConnectionSettings {
    let mut s = ConnectionSettings::default();
    let mut r = Reader::new(props);

    // General / connection
    r.str("full address", &mut s.full_address);
    r.str("alternate full address", &mut s.alternate_full_address);
    r.num("server port", &mut s.server_port);
    // `connect to console` is the legacy name of `administrative session`.
    r.bool("connect to console", &mut s.administrative_session);
    r.str("username", &mut s.username);
    r.str("domain", &mut s.domain);
    r.bool("prompt for credentials", &mut s.prompt_for_credentials);
    r.bool(
        "prompt for credentials on client",
        &mut s.prompt_for_credentials_on_client,
    );
    r.bool("promptcredentialonce", &mut s.prompt_credential_once);
    r.en(
        "authentication level",
        &mut s.authentication_level,
        c_auth_level,
    );
    r.bool("enablecredsspsupport", &mut s.enable_credssp_support);
    r.bool("negotiate security layer", &mut s.negotiate_security_layer);
    r.bool("enablerdsaadauth", &mut s.enable_rds_aad_auth);
    r.bool("targetisaadjoined", &mut s.target_is_aad_joined);
    r.str("kdcproxyname", &mut s.kdc_proxy_name);
    r.bool("rdgiskdcproxy", &mut s.rdg_is_kdc_proxy);
    r.bool("administrative session", &mut s.administrative_session);
    r.bool("restrictedadmin", &mut s.restricted_admin);
    r.bool("remoteguard", &mut s.remote_guard);
    r.bool("public mode", &mut s.public_mode);
    r.str("loadbalanceinfo", &mut s.load_balance_info);
    r.bool(
        "use redirection server name",
        &mut s.use_redirection_server_name,
    );
    r.str("alternate shell", &mut s.alternate_shell);
    r.str("shell working directory", &mut s.shell_working_directory);
    r.bool(
        "disableconnectionsharing",
        &mut s.disable_connection_sharing,
    );
    r.bool("autoreconnection enabled", &mut s.autoreconnection_enabled);
    r.num(
        "autoreconnect max retries",
        &mut s.autoreconnect_max_retries,
    );
    r.bool(
        "enableworkspacereconnect",
        &mut s.enable_workspace_reconnect,
    );
    r.bool("disable ctrl+alt+del", &mut s.disable_ctrl_alt_del);

    // Gateway
    r.str("gatewayhostname", &mut s.gateway_hostname);
    r.en(
        "gatewayusagemethod",
        &mut s.gateway_usage_method,
        c_gw_usage,
    );
    r.en(
        "gatewaycredentialssource",
        &mut s.gateway_credentials_source,
        c_gw_cred,
    );
    r.num(
        "gatewayprofileusagemethod",
        &mut s.gateway_profile_usage_method,
    );
    r.num("gatewaybrokeringtype", &mut s.gateway_brokering_type);

    // Display
    r.en("screen mode id", &mut s.screen_mode, c_screen_mode);
    r.opt("desktopwidth", &mut s.desktop_width);
    r.opt("desktopheight", &mut s.desktop_height);
    r.opt("desktop size id", &mut s.desktop_size_id);
    r.opt("desktopscalefactor", &mut s.desktop_scale_factor);
    r.en("session bpp", &mut s.session_bpp, c_depth);
    r.bool("smart sizing", &mut s.smart_sizing);
    r.bool("dynamic resolution", &mut s.dynamic_resolution);
    r.bool("use multimon", &mut s.use_multimon);
    r.bool("span monitors", &mut s.span_monitors);
    r.str("selectedmonitors", &mut s.selected_monitors);
    r.bool(
        "maximizetocurrentdisplays",
        &mut s.maximize_to_current_displays,
    );
    r.bool(
        "singlemoninwindowedmode",
        &mut s.single_mon_in_windowed_mode,
    );
    r.bool("displayconnectionbar", &mut s.display_connection_bar);
    r.bool("pinconnectionbar", &mut s.pin_connection_bar);
    r.str("winposstr", &mut s.winposstr);

    // Local resources
    r.en("audiomode", &mut s.audio_mode, c_audio_mode);
    r.en(
        "audiocapturemode",
        &mut s.audio_capture_mode,
        c_audio_capture,
    );
    r.en(
        "audioqualitymode",
        &mut s.audio_quality_mode,
        c_audio_quality,
    );
    r.en("keyboardhook", &mut s.keyboard_hook, c_kbd_hook);
    r.bool("redirectclipboard", &mut s.redirect_clipboard);
    r.bool("redirectprinters", &mut s.redirect_printers);
    r.bool("redirectcomports", &mut s.redirect_comports);
    r.bool("redirectsmartcards", &mut s.redirect_smartcards);
    r.bool("redirectwebauthn", &mut s.redirect_webauthn);
    r.bool("redirectlocation", &mut s.redirect_location);
    r.bool("redirectposdevices", &mut s.redirect_pos_devices);
    r.bool("redirectdirectx", &mut s.redirect_directx);
    if let Some(v) = r.string("drivestoredirect") {
        s.drives_to_redirect = RedirectDrives::parse(&v);
    }
    r.str("devicestoredirect", &mut s.devices_to_redirect);
    r.str("camerastoredirect", &mut s.cameras_to_redirect);
    r.str("usbdevicestoredirect", &mut s.usb_devices_to_redirect);
    r.bool(
        "encode redirected video capture",
        &mut s.encode_redirected_video_capture,
    );
    r.en(
        "redirected video capture encoding quality",
        &mut s.redirected_video_capture_quality,
        c_video_quality,
    );
    r.str("smartrawprinters", &mut s.smart_raw_printers);

    // Experience
    r.en("connection type", &mut s.connection_type, c_conn_type);
    r.bool("networkautodetect", &mut s.network_auto_detect);
    r.bool("bandwidthautodetect", &mut s.bandwidth_auto_detect);
    r.bool("compression", &mut s.compression);
    r.en(
        "videoplaybackmode",
        &mut s.video_playback_mode,
        c_video_playback,
    );
    r.bool(
        "bitmapcachepersistenable",
        &mut s.bitmap_cache_persist_enable,
    );
    r.opt("bitmapcachesize", &mut s.bitmap_cache_size);
    r.bool("disable wallpaper", &mut s.disable_wallpaper);
    r.bool("allow font smoothing", &mut s.allow_font_smoothing);
    r.bool(
        "allow desktop composition",
        &mut s.allow_desktop_composition,
    );
    r.bool("disable full window drag", &mut s.disable_full_window_drag);
    r.bool("disable menu anims", &mut s.disable_menu_anims);
    r.bool("disable themes", &mut s.disable_themes);
    r.bool("disable cursor setting", &mut s.disable_cursor_setting);

    // RemoteApp
    r.bool("remoteapplicationmode", &mut s.remote_application_mode);
    r.str("remoteapplicationname", &mut s.remote_application_name);
    r.str(
        "remoteapplicationprogram",
        &mut s.remote_application_program,
    );
    r.str("remoteapplicationappid", &mut s.remote_application_appid);
    r.str(
        "remoteapplicationcmdline",
        &mut s.remote_application_cmdline,
    );
    r.str("remoteapplicationfile", &mut s.remote_application_file);
    r.str("remoteapplicationguid", &mut s.remote_application_guid);
    r.str("remoteapplicationicon", &mut s.remote_application_icon);
    r.bool(
        "remoteapplicationexpandcmdline",
        &mut s.remote_application_expand_cmdline,
    );
    r.bool(
        "remoteapplicationexpandworkingdir",
        &mut s.remote_application_expand_workingdir,
    );
    r.bool(
        "disableremoteappcapscheck",
        &mut s.disable_remote_app_caps_check,
    );

    // Passwords are never loaded.
    r.map.remove("password");

    // Normalise an embedded port in `full address`.
    let (host, port) = split_host_port(&s.full_address);
    if let Some(p) = port {
        s.server_port = p;
        s.full_address = host.to_owned();
    } else {
        s.full_address = s.full_address.trim().to_owned();
    }

    // Everything left is preserved verbatim.
    let mut rest: Vec<(String, Value)> = r.map.into_values().collect();
    rest.sort_by(|a, b| a.0.cmp(&b.0));
    for (k, v) in rest {
        s.extra.insert(k, v);
    }
    s
}

// ---------------------------------------------------------------------------
// Settings -> text
// ---------------------------------------------------------------------------

struct Entry {
    key: String,
    val: Value,
    /// Value to omit the key at (unless it is a `Default.rdp` key).
    def: Option<Value>,
}

struct Writer {
    entries: Vec<Entry>,
}

impl Writer {
    fn int(&mut self, key: &str, val: i64, def: i64) {
        self.entries.push(Entry {
            key: key.into(),
            val: Value::Int(val),
            def: Some(Value::Int(def)),
        });
    }

    fn string(&mut self, key: &str, val: &str, def: &str) {
        self.entries.push(Entry {
            key: key.into(),
            val: Value::Str(val.into()),
            def: Some(Value::Str(def.into())),
        });
    }

    fn opt(&mut self, key: &str, val: Option<i64>) {
        if let Some(v) = val {
            self.entries.push(Entry {
                key: key.into(),
                val: Value::Int(v),
                def: None,
            });
        }
    }
}

fn sanitize(s: &str) -> String {
    s.replace(['\r', '\n'], " ")
}

/// Renders settings as `.rdp` text without BOM, with CRLF line endings (the
/// text [`save_rdp`] encodes to UTF-16LE). Passwords are never included.
pub fn to_rdp_string(settings: &ConnectionSettings) -> String {
    let s = settings;
    let d = ConnectionSettings::default();
    let mut w = Writer {
        entries: Vec::new(),
    };

    macro_rules! b {
        ($key:expr, $f:ident) => {
            w.int($key, i64::from(s.$f), i64::from(d.$f))
        };
    }
    macro_rules! e {
        ($key:expr, $f:ident) => {
            w.int($key, s.$f as i64, d.$f as i64)
        };
    }
    macro_rules! t {
        ($key:expr, $f:ident) => {
            w.string($key, &s.$f, &d.$f)
        };
    }

    // Address: host only, port separate.
    // mstsc writes the port inside `full address` and no `server port` line.
    let (host, embedded) = split_host_port(&s.full_address);
    let port = embedded.unwrap_or(s.server_port);
    let address = if port == DEFAULT_PORT {
        host.to_owned()
    } else if host.contains(':') && !host.starts_with('[') {
        // Bare IPv6 literal: `::1:3390` would be ambiguous.
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    w.string("full address", &address, "");
    t!("alternate full address", alternate_full_address);
    t!("username", username);
    t!("domain", domain);
    b!("prompt for credentials", prompt_for_credentials);
    b!(
        "prompt for credentials on client",
        prompt_for_credentials_on_client
    );
    b!("promptcredentialonce", prompt_credential_once);
    e!("authentication level", authentication_level);
    b!("enablecredsspsupport", enable_credssp_support);
    b!("negotiate security layer", negotiate_security_layer);
    b!("enablerdsaadauth", enable_rds_aad_auth);
    b!("targetisaadjoined", target_is_aad_joined);
    t!("kdcproxyname", kdc_proxy_name);
    b!("rdgiskdcproxy", rdg_is_kdc_proxy);
    b!("administrative session", administrative_session);
    b!("restrictedadmin", restricted_admin);
    b!("remoteguard", remote_guard);
    b!("public mode", public_mode);
    t!("loadbalanceinfo", load_balance_info);
    b!("use redirection server name", use_redirection_server_name);
    t!("alternate shell", alternate_shell);
    t!("shell working directory", shell_working_directory);
    b!("disableconnectionsharing", disable_connection_sharing);
    b!("autoreconnection enabled", autoreconnection_enabled);
    b!("autoreconnect max retries", autoreconnect_max_retries);
    b!("enableworkspacereconnect", enable_workspace_reconnect);
    b!("disable ctrl+alt+del", disable_ctrl_alt_del);

    t!("gatewayhostname", gateway_hostname);
    e!("gatewayusagemethod", gateway_usage_method);
    e!("gatewaycredentialssource", gateway_credentials_source);
    b!("gatewayprofileusagemethod", gateway_profile_usage_method);
    b!("gatewaybrokeringtype", gateway_brokering_type);

    e!("screen mode id", screen_mode);
    w.opt("desktopwidth", s.desktop_width.map(i64::from));
    w.opt("desktopheight", s.desktop_height.map(i64::from));
    w.opt("desktop size id", s.desktop_size_id.map(i64::from));
    w.opt("desktopscalefactor", s.desktop_scale_factor.map(i64::from));
    e!("session bpp", session_bpp);
    b!("smart sizing", smart_sizing);
    b!("dynamic resolution", dynamic_resolution);
    b!("use multimon", use_multimon);
    b!("span monitors", span_monitors);
    t!("selectedmonitors", selected_monitors);
    b!("maximizetocurrentdisplays", maximize_to_current_displays);
    b!("singlemoninwindowedmode", single_mon_in_windowed_mode);
    b!("displayconnectionbar", display_connection_bar);
    b!("pinconnectionbar", pin_connection_bar);
    t!("winposstr", winposstr);

    e!("audiomode", audio_mode);
    e!("audiocapturemode", audio_capture_mode);
    e!("audioqualitymode", audio_quality_mode);
    e!("keyboardhook", keyboard_hook);
    b!("redirectclipboard", redirect_clipboard);
    b!("redirectprinters", redirect_printers);
    b!("redirectcomports", redirect_comports);
    b!("redirectsmartcards", redirect_smartcards);
    b!("redirectwebauthn", redirect_webauthn);
    b!("redirectlocation", redirect_location);
    b!("redirectposdevices", redirect_pos_devices);
    b!("redirectdirectx", redirect_directx);
    w.string(
        "drivestoredirect",
        &s.drives_to_redirect.to_rdp_value(),
        &d.drives_to_redirect.to_rdp_value(),
    );
    t!("devicestoredirect", devices_to_redirect);
    t!("camerastoredirect", cameras_to_redirect);
    t!("usbdevicestoredirect", usb_devices_to_redirect);
    b!(
        "encode redirected video capture",
        encode_redirected_video_capture
    );
    e!(
        "redirected video capture encoding quality",
        redirected_video_capture_quality
    );
    t!("SmartRawPrinters", smart_raw_printers);

    e!("connection type", connection_type);
    b!("networkautodetect", network_auto_detect);
    b!("bandwidthautodetect", bandwidth_auto_detect);
    b!("compression", compression);
    e!("videoplaybackmode", video_playback_mode);
    b!("bitmapcachepersistenable", bitmap_cache_persist_enable);
    w.opt("bitmapcachesize", s.bitmap_cache_size.map(i64::from));
    b!("disable wallpaper", disable_wallpaper);
    b!("allow font smoothing", allow_font_smoothing);
    b!("allow desktop composition", allow_desktop_composition);
    b!("disable full window drag", disable_full_window_drag);
    b!("disable menu anims", disable_menu_anims);
    b!("disable themes", disable_themes);
    b!("disable cursor setting", disable_cursor_setting);

    b!("remoteapplicationmode", remote_application_mode);
    t!("remoteapplicationname", remote_application_name);
    t!("remoteapplicationprogram", remote_application_program);
    t!("remoteapplicationappid", remote_application_appid);
    t!("remoteapplicationcmdline", remote_application_cmdline);
    t!("remoteapplicationfile", remote_application_file);
    t!("remoteapplicationguid", remote_application_guid);
    t!("remoteapplicationicon", remote_application_icon);
    b!(
        "remoteapplicationexpandcmdline",
        remote_application_expand_cmdline
    );
    b!(
        "remoteapplicationexpandworkingdir",
        remote_application_expand_workingdir
    );
    b!("disableremoteappcapscheck", disable_remote_app_caps_check);

    // Unknown keys, always written (never a password).
    for (k, v) in s.extra.iter() {
        if k.eq_ignore_ascii_case("password") {
            continue;
        }
        w.entries.push(Entry {
            key: k.to_string(),
            val: v.clone(),
            def: None,
        });
    }

    // Keys are case-insensitive for mstsc: keep the first entry per key (known
    // settings are pushed before `extra`, so they win).
    let mut seen = std::collections::HashSet::new();
    let mut entries: Vec<Entry> = w
        .entries
        .into_iter()
        .filter(|e| {
            let lower = e.key.to_ascii_lowercase();
            if !seen.insert(lower.clone()) {
                return false;
            }
            // A rewritten file would carry a stale signature: drop it.
            if lower == "signature" || lower == "signscope" {
                return false;
            }
            if lower == "winposstr" && e.val == Value::Str(String::new()) {
                return false;
            }
            is_default_key(&e.key) || e.def.as_ref() != Some(&e.val)
        })
        .collect();
    entries.sort_by_key(|e| {
        let lower = e.key.to_ascii_lowercase();
        let idx = KEY_ORDER
            .iter()
            .position(|k| *k == lower)
            .unwrap_or(usize::MAX);
        (idx, lower)
    });

    let mut out = String::new();
    for e in entries {
        out.push_str(&e.key);
        match &e.val {
            Value::Int(i) => {
                out.push_str(":i:");
                out.push_str(&i.to_string());
            }
            Value::Str(v) => {
                out.push_str(":s:");
                out.push_str(&sanitize(v));
            }
        }
        out.push_str("\r\n");
    }
    out
}

/// Encodes text as UTF-16LE with a BOM.
fn encode_utf16le_bom(text: &str) -> Vec<u8> {
    let mut bytes = vec![0xFF, 0xFE];
    for u in text.encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    bytes
}

/// Saves settings as a `.rdp` file (UTF-16LE with BOM, CRLF). Never writes a password.
pub fn save_rdp(settings: &ConnectionSettings, path: &Path) -> Result<(), RdpFileError> {
    let bytes = encode_utf16le_bom(&to_rdp_string(settings));
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(format!(".tmp.{}", std::process::id()));
    let tmp = path.with_file_name(name);
    let result = std::fs::write(&tmp, &bytes).and_then(|()| std::fs::rename(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(result?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16le(text: &str) -> Vec<u8> {
        encode_utf16le_bom(text)
    }

    #[test]
    fn default_round_trip_and_order() {
        let d = ConnectionSettings::default();
        let text = to_rdp_string(&d);
        assert!(text.starts_with("screen mode id:i:2\r\nuse multimon:i:0\r\n"));
        assert!(text.contains("\r\nfull address:s:\r\n"));
        assert!(!text.contains("winposstr"));
        assert!(!text.contains("server port"));
        assert!(text.contains("drivestoredirect:s:\r\n"));
        let back = parse_rdp(&text).unwrap();
        assert_eq!(back, d);
    }

    #[test]
    fn modified_round_trip_through_file() {
        let mut s = ConnectionSettings::default();
        s.set_full_address("srv.example.com", 3390);
        s.username = "bob".into();
        s.keyboard_hook = KeyboardHook::Remote;
        s.desktop_width = Some(1920);
        s.desktop_height = Some(1080);
        s.drives_to_redirect = RedirectDrives::List(vec!["C:\\".into(), "E:\\".into()]);
        s.gateway_usage_method = GatewayUsageMethod::Always;
        s.gateway_hostname = "gw.example.com".into();
        s.public_mode = true;
        s.extra.insert("zzz custom".to_owned(), Value::Int(5));
        let dir = std::env::temp_dir().join(format!("rdspan-rdp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.rdp");
        save_rdp(&s, &p).unwrap();
        let raw = std::fs::read(&p).unwrap();
        assert_eq!(&raw[..2], &[0xFF, 0xFE]);
        let back = load_rdp(&p).unwrap();
        assert_eq!(back, s);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn parses_utf16le_bytes() {
        // "full address:s:srv\r\nscreen mode id:i:1\r\n" built byte for byte.
        let src = "full address:s:srv\r\nscreen mode id:i:1\r\n";
        let mut bytes = vec![0xFF, 0xFE];
        for ch in src.bytes() {
            bytes.push(ch);
            bytes.push(0x00);
        }
        let text = decode_rdp_bytes(&bytes).unwrap();
        let s = parse_rdp(&text).unwrap();
        assert_eq!(s.full_address, "srv");
        assert_eq!(s.screen_mode, ScreenMode::Windowed);
        assert_eq!(utf16le(src), bytes);
    }

    #[test]
    fn parses_utf16be_utf8_and_bomless() {
        let src = "username:s:al\u{e9}\nsession bpp:i:16\n";
        let mut be = vec![0xFE, 0xFF];
        for u in src.encode_utf16() {
            be.extend_from_slice(&u.to_be_bytes());
        }
        let s = parse_rdp(&decode_rdp_bytes(&be).unwrap()).unwrap();
        assert_eq!(s.username, "al\u{e9}");
        assert_eq!(s.session_bpp, ColorDepth::Bpp16);

        let mut u8b = vec![0xEF, 0xBB, 0xBF];
        u8b.extend_from_slice(src.as_bytes());
        assert_eq!(
            parse_rdp(&decode_rdp_bytes(&u8b).unwrap())
                .unwrap()
                .username,
            "al\u{e9}"
        );
        assert_eq!(
            parse_rdp(&decode_rdp_bytes(src.as_bytes()).unwrap())
                .unwrap()
                .username,
            "al\u{e9}"
        );

        let le_nobom: Vec<u8> = src.encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(
            parse_rdp(&decode_rdp_bytes(&le_nobom).unwrap())
                .unwrap()
                .username,
            "al\u{e9}"
        );
        assert!(matches!(
            decode_rdp_bytes(&[0xFF, 0xFE, 0x41]),
            Err(RdpFileError::Encoding(_))
        ));
        assert!(matches!(
            decode_rdp_bytes(&[0xEF, 0xBB, 0xBF, 0xC3, 0x28]),
            Err(RdpFileError::Encoding(_))
        ));
    }

    #[test]
    fn binary_blank_and_bad_lines() {
        let text = "full address:s:h\r\n\r\npassword 51:b:01000000D08C9DDF\r\nthis is garbage\r\nfoo:x:1\r\nuse multimon:i:abc\r\nuse multimon:i:1\r\n";
        let (s, bad) = parse_rdp_report(text);
        assert_eq!(s.full_address, "h");
        assert!(s.use_multimon, "good line after bad one still applies");
        assert_eq!(bad.len(), 3, "{bad:?}");
        assert!(bad[0].contains("garbage"));
        assert!(parse_rdp(text).is_ok());
        match parse_rdp_strict(text) {
            Err(RdpFileError::Parse(v)) => assert_eq!(v.len(), 3),
            other => panic!("unexpected {other:?}"),
        }
        assert!(s.extra.iter().next().is_none(), "password must not be kept");
    }

    #[test]
    fn unknown_keys_preserved_and_case_insensitive() {
        let text = "Full Address:s:h\nsome new key:i:7\nanother:s:val ue:with colons\nSmartRawPrinters:s:*\n";
        let s = parse_rdp(text).unwrap();
        assert_eq!(s.full_address, "h");
        assert_eq!(s.smart_raw_printers, "*");
        assert_eq!(s.extra.get::<i64>("some new key"), Some(7));
        assert_eq!(s.extra.get::<&str>("another"), Some("val ue:with colons"));
        let out = to_rdp_string(&s);
        assert!(out.contains("some new key:i:7\r\n"));
        assert!(out.contains("another:s:val ue:with colons\r\n"));
        assert_eq!(parse_rdp(&out).unwrap(), s);
    }

    #[test]
    fn drive_variants() {
        for (v, want) in [
            ("", RedirectDrives::None),
            ("*", RedirectDrives::All),
            ("DynamicDrives", RedirectDrives::DynamicDrives),
            (
                "C:\\;E:\\;",
                RedirectDrives::List(vec!["C:\\".into(), "E:\\".into()]),
            ),
            (
                "C:;D:;DynamicDrives",
                RedirectDrives::List(vec!["C:".into(), "D:".into(), "DynamicDrives".into()]),
            ),
        ] {
            let s = parse_rdp(&format!("drivestoredirect:s:{v}\n")).unwrap();
            assert_eq!(s.drives_to_redirect, want, "{v}");
            let back = parse_rdp(&to_rdp_string(&s)).unwrap();
            assert_eq!(back.drives_to_redirect, want, "round trip {v}");
        }
    }

    #[test]
    fn ipv6_and_port_forms() {
        let s = parse_rdp("full address:s:[2001:db8::1]:3390\n").unwrap();
        assert_eq!(
            (s.host(), s.port(), s.server_port),
            ("2001:db8::1", 3390, 3390)
        );
        let out = to_rdp_string(&s);
        assert!(out.contains("full address:s:[2001:db8::1]:3390\r\n"));
        assert!(!out.contains("server port"));
        assert_eq!(parse_rdp(&out).unwrap(), s);

        let s = parse_rdp("full address:s:host:3390\n").unwrap();
        assert_eq!((s.full_address.as_str(), s.server_port), ("host", 3390));

        let s = parse_rdp("full address:s:host\nserver port:i:3391\n").unwrap();
        assert_eq!(s.port(), 3391);

        let s = parse_rdp("full address:s:2001:db8::1\n").unwrap();
        assert_eq!(s.full_address, "2001:db8::1");
        assert_eq!(s.port(), 3389);
    }

    #[test]
    fn latin1_fallback_without_bom() {
        let bytes = b"username:s:Jos\xe9\r\n";
        let text = decode_rdp_bytes(bytes).unwrap();
        assert_eq!(parse_rdp(&text).unwrap().username, "Jos\u{e9}");
    }

    #[test]
    fn port_written_inside_full_address() {
        let mut s = ConnectionSettings::default();
        s.set_full_address("srv", 3390);
        let out = to_rdp_string(&s);
        assert!(out.contains("full address:s:srv:3390\r\n"));
        assert!(!out.contains("server port"));
        assert_eq!(parse_rdp(&out).unwrap(), s);
        let both = parse_rdp("full address:s:srv:4000\nserver port:i:5000\n").unwrap();
        assert_eq!(both.port(), 4000);
    }

    #[test]
    fn whitespace_tolerance() {
        let s =
            parse_rdp(" screen mode id :i: 1 \r\nuse multimon:i:1 \r\n weird key :s:v \n").unwrap();
        assert_eq!(s.screen_mode, ScreenMode::Windowed);
        assert!(s.use_multimon);
        assert_eq!(s.extra.get::<&str>("weird key"), Some("v "));
    }

    #[test]
    fn signature_dropped_on_write() {
        let s =
            parse_rdp("full address:s:h\nsignscope:s:Full Address\nsignature:s:AAAA\nother:i:1\n")
                .unwrap();
        assert!(s.extra.get::<&str>("signature").is_some());
        let out = to_rdp_string(&s);
        assert!(!out.contains("signature") && !out.contains("signscope"));
        assert!(out.contains("other:i:1"));
    }

    #[test]
    fn never_writes_password() {
        let mut s = ConnectionSettings::default();
        s.extra.insert("password".to_owned(), "x");
        let out = to_rdp_string(&s);
        assert!(!out.to_ascii_lowercase().contains("password"));
    }

    #[test]
    fn out_of_range_values_fall_back() {
        let s = parse_rdp("keyboardhook:i:9\nserver port:i:99999\nsession bpp:i:8\n").unwrap();
        assert_eq!(s.keyboard_hook, KeyboardHook::FullScreenOnly);
        assert_eq!(s.server_port, 3389);
        assert_eq!(s.session_bpp, ColorDepth::Bpp32);
    }
}
