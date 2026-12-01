//! Mapping of [`ConnectionSettings`] to the connector [`Config`].
//!
//! Every pure helper here is unit tested; system lookups (hostname, time zone,
//! keyboard layout) live in [`ConfigOptions::detect`] so tests can inject values.

use ironrdp_connector::{BitmapConfig, Config, Credentials as RdpCredentials, DesktopSize};
use ironrdp_pdu::gcc::{ConnectionType as RdpConnectionType, KeyboardType};
use ironrdp_pdu::nego::NegoRequestData;
use ironrdp_pdu::rdp::capability_sets::{
    BitmapCodecs, MajorPlatformType, RailSupportLevel, client_codecs_capabilities,
};
use ironrdp_pdu::rdp::client_info::{
    CompressionType, OptionalSystemTime, PerformanceFlags, TimezoneInfo,
};

use crate::keymap;
use crate::settings::{
    AudioCaptureMode, AudioMode, ColorDepth, ConnectionSettings, ConnectionType, Credentials,
    MonitorSpec,
};

/// Smallest and largest desktop dimension the protocol accepts.
pub const MIN_DESKTOP: u32 = 200;
/// See [`MIN_DESKTOP`].
pub const MAX_DESKTOP: u32 = 8192;

/// Clamp a desktop size to 200..=8192 and make the width even (Display Control and GCC
/// both require it).
pub fn clamp_desktop(width: u32, height: u32) -> (u16, u16) {
    let w = width.clamp(MIN_DESKTOP, MAX_DESKTOP) & !1;
    let h = height.clamp(MIN_DESKTOP, MAX_DESKTOP);
    (
        u16::try_from(w).unwrap_or(8192),
        u16::try_from(h).unwrap_or(8192),
    )
}

/// Security protocol policy: `(enable_tls, enable_credssp)`.
///
/// * default (`negotiate_security_layer` true): offer TLS and, when
///   `enable_credssp_support` is set, also NLA (HYBRID/HYBRID_EX). The server picks;
///   a server without NLA (xrdp) simply selects TLS. There is no client side retry.
/// * strict (`enable_credssp_support` true and `negotiate_security_layer` false): offer
///   NLA only. A server that selects TLS makes the connection fail loudly instead of
///   silently downgrading.
///
/// Derived from the settings only, so reconnects and redirections always use the same policy.
pub fn security_policy(s: &ConnectionSettings) -> (bool, bool) {
    let strict = s.enable_credssp_support && !s.negotiate_security_layer;
    (!strict, s.enable_credssp_support)
}

/// Placeholder desktop size when the settings carry none (the UI normally passes one).
pub const DEFAULT_DESKTOP: (u16, u16) = (1024, 768);

/// Why a [`Config`] could not be built.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// Smart card logon is not implemented yet.
    #[error("smart card authentication is not supported yet")]
    SmartCardUnsupported,
    /// `full_address` is empty.
    #[error("no server address given")]
    NoAddress,
    /// Codec table could not be built.
    #[error("codec setup failed: {0}")]
    Codecs(String),
}

/// Inputs that depend on the machine rather than the settings.
#[derive(Debug, Clone)]
pub struct ConfigOptions {
    /// Requested desktop size.
    pub desktop: (u16, u16),
    /// EGFX client attached: sets `support_dyn_vc_gfx_protocol`.
    pub egfx: bool,
    /// Local time zone.
    pub timezone: TimezoneInfo,
    /// Client computer name (at most 15 characters are sent).
    pub client_name: String,
    /// Windows keyboard layout id.
    pub keyboard_layout: u32,
    /// Local monitors for the initial GCC layout (used only for multimon / span).
    pub monitors: Vec<MonitorSpec>,
}

impl ConfigOptions {
    /// Gather hostname, time zone and keyboard layout from the running system.
    pub fn detect(_settings: &ConnectionSettings, desktop: (u16, u16), egfx: bool) -> Self {
        Self {
            desktop,
            egfx,
            timezone: local_timezone_info(),
            client_name: client_name(),
            keyboard_layout: keyboard_layout_or_default(),
            monitors: Vec::new(),
        }
    }
}

/// Whether the settings ask for a multi monitor session (`use multimon` / `span monitors`).
pub fn wants_monitors(settings: &ConnectionSettings) -> bool {
    settings.use_multimon || settings.span_monitors
}

/// The GCC Client Monitor Data for `specs` and the bounding virtual desktop size.
///
/// The primary monitor (or the first) is moved to 0,0 and the others keep their relative
/// positions. Returns `None` for no monitors. A layout of more than 16 is cut to the
/// primary and its 15 nearest neighbours, and one wider or taller than [`MAX_DESKTOP`] is
/// clipped to it (see [`fit_layout`]), so the monitors always lie inside the returned size.
pub fn initial_monitor_layout(
    specs: &[MonitorSpec],
) -> Option<(ironrdp_pdu::gcc::ClientMonitorData, (u16, u16))> {
    use ironrdp_pdu::gcc::{ClientMonitorData, Monitor, MonitorFlags};
    if specs.is_empty() {
        return None;
    }
    let pi = specs.iter().position(|m| m.is_primary).unwrap_or(0);
    // At most 16 monitors: the primary and the nearest ones.
    let truncated: Vec<MonitorSpec>;
    let (specs, pi) = if specs.len() > 16 {
        tracing::warn!(
            monitors = specs.len(),
            "more than 16 monitors: keeping the primary and the 15 nearest"
        );
        let d = |m: &MonitorSpec| {
            (i64::from(m.x) - i64::from(specs[pi].x)).pow(2)
                + (i64::from(m.y) - i64::from(specs[pi].y)).pow(2)
        };
        let mut idx: Vec<usize> = (0..specs.len()).filter(|i| *i != pi).collect();
        idx.sort_by_key(|i| d(&specs[*i]));
        idx.truncate(15);
        idx.push(pi);
        idx.sort_unstable();
        truncated = idx.iter().map(|i| specs[*i]).collect();
        let npi = idx.iter().position(|i| *i == pi).unwrap_or(0);
        (&truncated[..], npi)
    } else {
        (specs, pi)
    };
    let (ox, oy) = (specs[pi].x, specs[pi].y);
    let edge = |v: u32| i32::try_from(v).unwrap_or(i32::MAX);
    let mut monitors: Vec<Monitor> = specs
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let (l, t) = (m.x.saturating_sub(ox), m.y.saturating_sub(oy));
            Monitor {
                left: l,
                top: t,
                right: l.saturating_add(edge(m.width.max(1)).saturating_sub(1)),
                bottom: t.saturating_add(edge(m.height.max(1)).saturating_sub(1)),
                flags: if i == pi {
                    MonitorFlags::PRIMARY
                } else {
                    MonitorFlags::empty()
                },
            }
        })
        .collect();
    let primary = monitors.remove(pi);
    monitors.insert(0, primary);
    fit_layout(monitors).map(|(monitors, size)| (ClientMonitorData { monitors }, size))
}

/// Bounding box `(left, top, right, bottom)` of `monitors`.
fn bounds(monitors: &[ironrdp_pdu::gcc::Monitor]) -> Option<(i64, i64, i64, i64)> {
    let l = monitors.iter().map(|m| i64::from(m.left)).min()?;
    let t = monitors.iter().map(|m| i64::from(m.top)).min()?;
    let r = monitors.iter().map(|m| i64::from(m.right)).max()?;
    let b = monitors.iter().map(|m| i64::from(m.bottom)).max()?;
    Some((l, t, r, b))
}

/// Make the monitor list and the desktop size agree. The desktop cannot exceed
/// [`MAX_DESKTOP`] per axis (anchored so the primary, at index 0, stays inside), so
/// monitors beyond it are shrunk, or dropped when less than [`MIN_DESKTOP`] would remain.
/// An odd bounding width is made even by trimming the right edge. The size returned is the
/// bounding box of the final layout.
fn fit_layout(
    mut monitors: Vec<ironrdp_pdu::gcc::Monitor>,
) -> Option<(Vec<ironrdp_pdu::gcc::Monitor>, (u16, u16))> {
    let max = i64::from(MAX_DESKTOP);
    let min = i64::from(MIN_DESKTOP);
    let (minx, miny, maxx, maxy) = bounds(&monitors)?;
    let (prim_right, prim_bottom) = (monitors[0].right, monitors[0].bottom);
    let ox = if maxx - minx + 1 > max {
        minx.max(i64::from(prim_right) - (max - 1))
    } else {
        minx
    };
    let oy = if maxy - miny + 1 > max {
        miny.max(i64::from(prim_bottom) - (max - 1))
    } else {
        miny
    };
    let (x1, y1) = (ox + max - 1, oy + max - 1);
    let clip = |v: i64| i32::try_from(v).unwrap_or(i32::MAX);
    let mut kept = Vec::with_capacity(monitors.len());
    for (i, m) in monitors.iter().enumerate() {
        let (l, t) = (i64::from(m.left).max(ox), i64::from(m.top).max(oy));
        let (r, b) = (i64::from(m.right).min(x1), i64::from(m.bottom).min(y1));
        if l > r || t > b {
            continue;
        }
        let clipped = l != i64::from(m.left)
            || t != i64::from(m.top)
            || r != i64::from(m.right)
            || b != i64::from(m.bottom);
        if i != 0 && clipped && (r - l + 1 < min || b - t + 1 < min) {
            tracing::warn!("monitor {i} lies outside the maximum desktop size: dropped");
            continue;
        }
        if clipped {
            tracing::warn!("monitor {i} exceeds the maximum desktop size: shrunk");
        }
        let mut c = m.clone();
        (c.left, c.top, c.right, c.bottom) = (clip(l), clip(t), clip(r), clip(b));
        kept.push(c);
    }
    monitors = kept;
    let mut grow = 0;
    loop {
        let (l, _, r, _) = bounds(&monitors)?;
        if (r - l + 1) % 2 == 0 {
            break;
        }
        // Trim the right edge by one pixel; a lone one pixel primary widens the desktop.
        if monitors[0].left == monitors[0].right && i64::from(monitors[0].right) == r {
            grow = 1;
            break;
        }
        monitors.retain_mut(|m| {
            if i64::from(m.right) == r {
                m.right -= 1;
            }
            m.right >= m.left
        });
    }
    let (l, t, r, b) = bounds(&monitors)?;
    let w = u32::try_from(r - l + 1 + grow).ok()?;
    let h = u32::try_from(b - t + 1).ok()?;
    Some((monitors, clamp_desktop(w, h)))
}

fn keyboard_layout_or_default() -> u32 {
    keymap::detect_keyboard_layout()
}

/// Local host name truncated to 15 characters (NetBIOS limit), `RDSPAN` if unavailable.
pub fn client_name() -> String {
    let name = gethostname::gethostname().to_string_lossy().into_owned();
    truncate_client_name(&name)
}

/// Truncate to 15 characters, falling back to `RDSPAN` for an empty name.
pub fn truncate_client_name(name: &str) -> String {
    let n: String = name.chars().take(15).collect();
    if n.is_empty() { "RDSPAN".to_owned() } else { n }
}

/// Split `full_address` into host and port. Understands `host`, `host:port`,
/// `[v6]`, `[v6]:port` and bare IPv6 literals; `default_port` applies when no port is given.
pub fn parse_address(full_address: &str, default_port: u16) -> (String, u16) {
    let s = full_address.trim();
    if let Some(rest) = s.strip_prefix('[')
        && let Some((host, tail)) = rest.split_once(']')
    {
        let port = tail
            .strip_prefix(':')
            .and_then(|p| p.parse().ok())
            .unwrap_or(default_port);
        return (host.to_owned(), port);
    }
    if s.matches(':').count() == 1
        && let Some((host, port)) = s.split_once(':')
    {
        return (host.to_owned(), port.parse().unwrap_or(default_port));
    }
    (s.to_owned(), default_port)
}

/// `performance_flags` from the experience checkboxes.
pub fn performance_flags(s: &ConnectionSettings) -> PerformanceFlags {
    let mut f = PerformanceFlags::empty();
    f.set(PerformanceFlags::DISABLE_WALLPAPER, s.disable_wallpaper);
    f.set(
        PerformanceFlags::ENABLE_FONT_SMOOTHING,
        s.allow_font_smoothing,
    );
    f.set(
        PerformanceFlags::ENABLE_DESKTOP_COMPOSITION,
        s.allow_desktop_composition,
    );
    f.set(
        PerformanceFlags::DISABLE_FULLWINDOWDRAG,
        s.disable_full_window_drag,
    );
    f.set(
        PerformanceFlags::DISABLE_MENUANIMATIONS,
        s.disable_menu_anims,
    );
    f.set(PerformanceFlags::DISABLE_THEMING, s.disable_themes);
    f.set(
        PerformanceFlags::DISABLE_CURSORSETTINGS,
        s.disable_cursor_setting,
    );
    f
}

/// mstsc connection type to the GCC connection type (7 -> Autodetect).
pub fn connection_type(c: ConnectionType) -> RdpConnectionType {
    match c {
        ConnectionType::Modem => RdpConnectionType::Modem,
        ConnectionType::LowSpeedBroadband => RdpConnectionType::BroadbandLow,
        ConnectionType::Satellite => RdpConnectionType::Satellite,
        ConnectionType::HighSpeedBroadband => RdpConnectionType::BroadbandHigh,
        ConnectionType::Wan => RdpConnectionType::Wan,
        ConnectionType::Lan => RdpConnectionType::Lan,
        ConnectionType::AutoDetect => RdpConnectionType::Autodetect,
    }
}

/// Lossy bitmap compression is requested on the slower profiles (modem, low/high
/// broadband, satellite); LAN, WAN and auto-detect keep it off.
pub fn lossy_compression(c: ConnectionType) -> bool {
    matches!(
        c,
        ConnectionType::Modem
            | ConnectionType::LowSpeedBroadband
            | ConnectionType::Satellite
            | ConnectionType::HighSpeedBroadband
    )
}

/// How the X.224 request carries routing information.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestData {
    /// No routing data.
    None,
    /// `Cookie: mstshash=<user>`.
    Cookie(String),
    /// Opaque load balance info, sent with `ClientConnector::with_load_balance_info`.
    LoadBalance(String),
}

/// `Cookie(username)` when `load_balance_info` is empty (and a user is known), else the load balance token.
pub fn request_data(load_balance_info: &str, username: &str) -> RequestData {
    if !load_balance_info.is_empty() {
        RequestData::LoadBalance(load_balance_info.to_owned())
    } else if !username.is_empty() {
        RequestData::Cookie(username.to_owned())
    } else {
        RequestData::None
    }
}

/// Build a TimezoneInfo from the local UTC offset (seconds east of UTC) and a zone name.
/// Daylight saving transition dates are not described (both `None`); the server only
/// needs the current bias.
pub fn timezone_from_offset(utc_offset_secs: i32, name: &str) -> TimezoneInfo {
    let name = &truncate_utf16(name, 31);
    TimezoneInfo {
        bias: -(utc_offset_secs / 60),
        standard_name: name.to_owned(),
        standard_date: OptionalSystemTime(None),
        standard_bias: 0,
        daylight_name: name.to_owned(),
        daylight_date: OptionalSystemTime(None),
        daylight_bias: 0,
    }
}

/// Truncate `s` to at most `max` UTF-16 code units without splitting a character
/// (the TS_TIME_ZONE_INFORMATION names are 32 units including the terminator).
fn truncate_utf16(s: &str, max: usize) -> String {
    let mut units = 0;
    s.chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= max
        })
        .collect()
}

/// Zone name from a `TZ` value: a leading `:` and a zoneinfo path prefix such as
/// `/usr/share/zoneinfo/` are removed (`:/usr/share/zoneinfo/Europe/Paris` gives
/// `Europe/Paris`); empty gives `UTC`. Not truncated here.
fn tz_name(tz: &str) -> String {
    let t = tz.trim().trim_start_matches(':');
    let t = t
        .find("zoneinfo/")
        .map_or(t, |i| &t[i + "zoneinfo/".len()..]);
    if t.is_empty() {
        "UTC".to_owned()
    } else {
        t.to_owned()
    }
}

/// Local time zone: Windows zone name, base bias and DST rules from the system zoneinfo
/// (see `crate::timezone`); when that cannot be resolved, bias from `localtime_r`, name from `TZ` (leading `:` and zoneinfo
/// path prefix stripped, at most 31 UTF-16 units) or `UTC`.
pub fn local_timezone_info() -> TimezoneInfo {
    // Preferred: Windows zone name + DST rules like mstsc (`RDSPAN_TIMEZONE` overrides).
    if let Some(tz) = crate::timezone::local_windows_timezone() {
        return tz.to_timezone_info();
    }
    // Fallback: current bias only, IANA name.
    let name = std::env::var("TZ")
        .ok()
        .map_or_else(|| "UTC".to_owned(), |t| tz_name(&t));
    timezone_from_offset(local_utc_offset_secs(), &name)
}

#[cfg(windows)]
fn local_utc_offset_secs() -> i32 {
    use windows_sys::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};
    // SAFETY: GetTimeZoneInformation fills the zeroed, correctly sized struct we pass.
    let (id, tzi) = unsafe {
        let mut tzi: TIME_ZONE_INFORMATION = std::mem::zeroed();
        (GetTimeZoneInformation(&raw mut tzi), tzi)
    };
    // UTC = local + bias (minutes); the active standard/daylight bias is added on top.
    // Return codes: 0 unknown, 1 standard, 2 daylight, u32::MAX failure.
    let active = match id {
        1 => tzi.StandardBias,
        2 => tzi.DaylightBias,
        0 => 0,
        _ => return 0,
    };
    -(tzi.Bias + active) * 60
}

#[cfg(not(windows))]
fn local_utc_offset_secs() -> i32 {
    // SAFETY: `time` accepts a null pointer; `localtime_r` writes into our zeroed tm.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&now, &mut tm).is_null() {
            return 0;
        }
        i32::try_from(tm.tm_gmtoff).unwrap_or(0)
    }
}

/// Credentials for the connector: the explicit ones, falling back to the settings'
/// username/domain. Returns the connector credentials and domain.
pub fn connector_credentials(
    settings: &ConnectionSettings,
    creds: &Credentials,
) -> Result<(RdpCredentials, Option<String>), ConfigError> {
    if creds.password.is_none() && creds.smartcard_pin.is_some() {
        return Err(ConfigError::SmartCardUnsupported);
    }
    let username = if creds.username.is_empty() {
        settings.username.clone()
    } else {
        creds.username.clone()
    };
    let domain = if creds.domain.is_empty() {
        settings.domain.clone()
    } else {
        creds.domain.clone()
    };
    let domain = (!domain.is_empty()).then_some(domain);
    Ok((
        RdpCredentials::UsernamePassword {
            username,
            password: creds.password.clone().unwrap_or_default(),
        },
        domain,
    ))
}

/// Build the connector configuration. See the table in the module docs of `engine` for
/// the field-by-field mapping.
pub fn build_config(
    settings: &ConnectionSettings,
    creds: &Credentials,
    opts: &ConfigOptions,
) -> Result<Config, ConfigError> {
    let (credentials, domain) = connector_credentials(settings, creds)?;
    let username = match &credentials {
        RdpCredentials::UsernamePassword { username, .. } => username.clone(),
        RdpCredentials::SmartCard { .. } => String::new(),
    };

    let (enable_tls, enable_credssp) = security_policy(settings);
    let bpp = settings.session_bpp;
    // RemoteFX is only advertised for 32 bpp sessions; NSCodec is never advertised
    // because the session decoder does not implement it for surface commands.
    let codecs = if bpp == ColorDepth::Bpp32 {
        client_codecs_capabilities(&["remotefx"]).map_err(ConfigError::Codecs)?
    } else {
        BitmapCodecs(Vec::new())
    };

    // In RemoteApp mode the connector sends empty shell data; the program goes over the
    // RAIL channel (`rail::ExecRequest`).
    let alternate_shell = settings.alternate_shell.clone();

    let autologon =
        !settings.prompt_for_credentials && (!username.is_empty() || creds.password.is_some());

    let request = match request_data(&settings.load_balance_info, &username) {
        RequestData::Cookie(u) => Some(NegoRequestData::cookie(u)),
        // Load balance info is applied through ClientConnector::with_load_balance_info.
        RequestData::LoadBalance(_) | RequestData::None => None,
    };

    let layout = wants_monitors(settings)
        .then(|| initial_monitor_layout(&opts.monitors))
        .flatten();
    Ok(Config {
        desktop_size: {
            let (width, height) = match &layout {
                Some((_, size)) => *size,
                None => clamp_desktop(u32::from(opts.desktop.0), u32::from(opts.desktop.1)),
            };
            DesktopSize { width, height }
        },
        monitor_layout: layout.map(|(l, _)| l),
        desktop_scale_factor: settings.desktop_scale_factor.unwrap_or(100),
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: None,
        monitor_extended_layout: None,
        relative_mouse_input: false,
        enable_tls,
        enable_credssp,
        enable_standard_rdp_security: false,
        credentials,
        domain,
        client_build: 0,
        client_name: truncate_client_name(&opts.client_name),
        keyboard_type: KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        keyboard_functional_keys_count: 12,
        keyboard_layout: opts.keyboard_layout,
        connection_type: connection_type(settings.connection_type),
        ime_file_name: String::new(),
        bitmap: Some(BitmapConfig {
            lossy_compression: lossy_compression(settings.connection_type),
            color_depth: u32::from(bpp as u8),
            codecs,
        }),
        dig_product_id: String::new(),
        client_dir: "C:\\Windows\\System32\\mstscax.dll".to_owned(),
        alternate_shell,
        work_dir: settings.shell_working_directory.clone(),
        // RemoteApp: the connector sends the RAIL client info flag and capability; the
        // launch data goes over the RAIL channel (`rail::RailProcessor`).
        remote_application_mode: settings.remote_application_mode,
        rail_support_level: if settings.remote_application_mode {
            RailSupportLevel::SUPPORTED
                | RailSupportLevel::WINDOW_CLOAKING_SUPPORTED
                | RailSupportLevel::HANDSHAKE_EX_SUPPORTED
        } else {
            RailSupportLevel::empty()
        },
        platform: MajorPlatformType::UNIX,
        hardware_id: None,
        request_data: request,
        autologon,
        // mstsc: mode 0 and 1 leave INFO_NOAUDIOPLAYBACK clear; mode 1 adds
        // INFO_REMOTECONSOLEAUDIO (vendored connector patch); mode 2 sets NOAUDIOPLAYBACK.
        enable_audio_playback: settings.audio_mode != AudioMode::DoNotPlay,
        remote_console_audio: settings.audio_mode == AudioMode::PlayRemote,
        enable_audio_capture: settings.audio_capture_mode == AudioCaptureMode::Enabled,
        performance_flags: performance_flags(settings),
        license_cache: None,
        timezone_info: opts.timezone.clone(),
        compression_type: settings.compression.then_some(CompressionType::Rdp61),
        enable_server_pointer: true,
        pointer_software_rendering: false,
        multitransport_flags: None,
        support_dyn_vc_gfx_protocol: opts.egfx,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> ConfigOptions {
        ConfigOptions {
            desktop: (1280, 720),
            egfx: false,
            timezone: TimezoneInfo::default(),
            client_name: "a-very-long-hostname-indeed".into(),
            keyboard_layout: 0x0409,
            monitors: Vec::new(),
        }
    }

    fn ms(x: i32, y: i32, w: u32, h: u32, primary: bool) -> MonitorSpec {
        MonitorSpec {
            x,
            y,
            width: w,
            height: h,
            scale_percent: 100,
            is_primary: primary,
        }
    }

    #[test]
    fn initial_layout_rebases_primary_and_bounds() {
        // Primary is the right monitor; the left one ends up at negative x.
        let (l, size) =
            initial_monitor_layout(&[ms(0, 0, 1024, 768, false), ms(1024, 0, 1280, 1024, true)])
                .unwrap();
        assert_eq!(l.monitors.len(), 2);
        assert_eq!((l.monitors[0].left, l.monitors[0].top), (0, 0));
        assert!(
            l.monitors[0]
                .flags
                .contains(ironrdp_pdu::gcc::MonitorFlags::PRIMARY)
        );
        assert_eq!((l.monitors[0].right, l.monitors[0].bottom), (1279, 1023));
        assert_eq!(l.monitors[1].left, -1024);
        assert_eq!(size, (2304, 1024));
        assert!(initial_monitor_layout(&[]).is_none());
        let many: Vec<MonitorSpec> = (0..20).map(|i| ms(i * 100, 0, 100, 100, i == 10)).collect();
        let (l, _) = initial_monitor_layout(&many).unwrap();
        assert_eq!(l.monitors.len(), 16);
    }

    fn inside(l: &ironrdp_pdu::gcc::ClientMonitorData, size: (u16, u16)) -> bool {
        let minx = l.monitors.iter().map(|m| m.left).min().unwrap();
        let miny = l.monitors.iter().map(|m| m.top).min().unwrap();
        l.monitors
            .iter()
            .all(|m| m.right - minx < i32::from(size.0) && m.bottom - miny < i32::from(size.1))
    }

    #[test]
    fn three_4k_monitors_are_clipped_to_the_maximum_desktop() {
        let (l, size) = initial_monitor_layout(&[
            ms(0, 0, 3840, 2160, true),
            ms(3840, 0, 3840, 2160, false),
            ms(7680, 0, 3840, 2160, false),
        ])
        .unwrap();
        assert_eq!(size, (8192, 2160));
        assert!(inside(&l, size));
        assert_eq!(l.monitors.len(), 3);
        assert_eq!(l.monitors[2].right, 8191);
        // A monitor left with a sliver is dropped instead.
        let (l, size) = initial_monitor_layout(&[
            ms(0, 0, 4096, 2160, true),
            ms(4096, 0, 4096, 2160, false),
            ms(8192, 0, 1920, 1080, false),
        ])
        .unwrap();
        assert_eq!((l.monitors.len(), size), (2, (8192, 2160)));
        assert!(inside(&l, size));
    }

    #[test]
    fn odd_width_layout_is_trimmed_to_an_even_desktop() {
        let (l, size) = initial_monitor_layout(&[ms(0, 0, 1025, 768, true)]).unwrap();
        assert_eq!(size, (1024, 768));
        assert_eq!(l.monitors[0].right, 1023);
        assert!(inside(&l, size));
        let (l, size) =
            initial_monitor_layout(&[ms(0, 0, 1024, 768, true), ms(1024, 0, 1025, 768, false)])
                .unwrap();
        assert_eq!(size.0 % 2, 0);
        assert!(inside(&l, size));
    }

    #[test]
    fn timezone_names_are_normalised_and_truncated() {
        assert_eq!(tz_name(":/usr/share/zoneinfo/Europe/Paris"), "Europe/Paris");
        assert_eq!(tz_name("/usr/share/zoneinfo/UTC"), "UTC");
        assert_eq!(tz_name(":America/New_York"), "America/New_York");
        assert_eq!(tz_name(":"), "UTC");
        let long = "x".repeat(40);
        assert_eq!(timezone_from_offset(0, &long).standard_name.len(), 31);
        // Astral characters count as two UTF-16 units and are never split.
        let astral = "\u{1F600}".repeat(20);
        let n = timezone_from_offset(0, &astral).standard_name;
        assert_eq!(n.encode_utf16().count(), 30);
    }

    #[test]
    fn config_uses_layout_only_for_multimon() {
        let mut o = opts();
        o.monitors = vec![ms(0, 0, 1024, 768, true), ms(1024, 0, 1024, 768, false)];
        let mut s = ConnectionSettings {
            full_address: "h".into(),
            ..Default::default()
        };
        let c = build_config(&s, &creds(), &o).unwrap();
        assert!(c.monitor_layout.is_none());
        assert_eq!((c.desktop_size.width, c.desktop_size.height), (1280, 720));
        s.use_multimon = true;
        let c = build_config(&s, &creds(), &o).unwrap();
        assert_eq!(c.monitor_layout.unwrap().monitors.len(), 2);
        assert_eq!((c.desktop_size.width, c.desktop_size.height), (2048, 768));
    }

    fn creds() -> Credentials {
        Credentials {
            username: "bob".into(),
            domain: "CORP".into(),
            password: Some("pw".into()),
            smartcard_pin: None,
        }
    }

    #[test]
    fn address_parsing() {
        assert_eq!(parse_address("host", 3389), ("host".into(), 3389));
        assert_eq!(parse_address("host:3390", 3389), ("host".into(), 3390));
        assert_eq!(parse_address("[::1]:3391", 3389), ("::1".into(), 3391));
        assert_eq!(parse_address("[fe80::1]", 3389), ("fe80::1".into(), 3389));
        assert_eq!(parse_address("fe80::1", 3389), ("fe80::1".into(), 3389));
        assert_eq!(parse_address(" 10.0.0.1 ", 4000), ("10.0.0.1".into(), 4000));
        assert_eq!(parse_address("host:bad", 3389), ("host".into(), 3389));
    }

    #[test]
    fn client_name_truncated() {
        assert_eq!(
            truncate_client_name("abcdefghijklmnopqrstuvwxyz"),
            "abcdefghijklmno"
        );
        assert_eq!(truncate_client_name(""), "RDSPAN");
        assert_eq!(
            build_config(&ConnectionSettings::default(), &creds(), &opts())
                .unwrap()
                .client_name
                .len(),
            15
        );
    }

    #[test]
    fn performance_flag_mapping() {
        let mut s = ConnectionSettings {
            disable_wallpaper: false,
            allow_font_smoothing: false,
            allow_desktop_composition: false,
            disable_full_window_drag: false,
            disable_menu_anims: false,
            disable_themes: false,
            disable_cursor_setting: false,
            ..ConnectionSettings::default()
        };
        assert_eq!(performance_flags(&s), PerformanceFlags::empty());
        s.disable_wallpaper = true;
        s.allow_font_smoothing = true;
        s.disable_themes = true;
        let f = performance_flags(&s);
        assert!(f.contains(PerformanceFlags::DISABLE_WALLPAPER));
        assert!(f.contains(PerformanceFlags::ENABLE_FONT_SMOOTHING));
        assert!(f.contains(PerformanceFlags::DISABLE_THEMING));
        assert!(!f.contains(PerformanceFlags::DISABLE_MENUANIMATIONS));
        s.allow_desktop_composition = true;
        s.disable_full_window_drag = true;
        s.disable_menu_anims = true;
        s.disable_cursor_setting = true;
        let f = performance_flags(&s);
        assert!(f.contains(PerformanceFlags::ENABLE_DESKTOP_COMPOSITION));
        assert!(f.contains(PerformanceFlags::DISABLE_FULLWINDOWDRAG));
        assert!(f.contains(PerformanceFlags::DISABLE_MENUANIMATIONS));
        assert!(f.contains(PerformanceFlags::DISABLE_CURSORSETTINGS));
    }

    #[test]
    fn connection_type_mapping() {
        assert_eq!(
            connection_type(ConnectionType::AutoDetect),
            RdpConnectionType::Autodetect
        );
        assert_eq!(
            connection_type(ConnectionType::Modem),
            RdpConnectionType::Modem
        );
        assert_eq!(connection_type(ConnectionType::Lan), RdpConnectionType::Lan);
        assert!(lossy_compression(ConnectionType::Modem));
        assert!(!lossy_compression(ConnectionType::Lan));
        assert!(!lossy_compression(ConnectionType::AutoDetect));
    }

    #[test]
    fn request_data_choice() {
        assert_eq!(request_data("", "bob"), RequestData::Cookie("bob".into()));
        assert_eq!(request_data("", ""), RequestData::None);
        assert_eq!(
            request_data("tsv://MS Terminal Services Plugin.1.Farm", "bob"),
            RequestData::LoadBalance("tsv://MS Terminal Services Plugin.1.Farm".into())
        );
    }

    #[test]
    fn timezone_bias_sign() {
        // UTC+2 -> bias -120 (minutes UTC minus local)
        assert_eq!(timezone_from_offset(7200, "X").bias, -120);
        assert_eq!(timezone_from_offset(-18000, "X").bias, 300);
        assert_eq!(timezone_from_offset(0, "UTC").bias, 0);
    }

    #[test]
    fn audio_mode_maps_to_client_info_flags() {
        let flags = |mode| {
            let s = ConnectionSettings {
                audio_mode: mode,
                ..ConnectionSettings::default()
            };
            let c = build_config(&s, &creds(), &opts()).unwrap();
            (c.enable_audio_playback, c.remote_console_audio)
        };
        use ironrdp_connector::client_info_flags;
        use ironrdp_pdu::rdp::client_info::ClientInfoFlags as F;
        let wire = |mode| {
            let s = ConnectionSettings {
                audio_mode: mode,
                ..ConnectionSettings::default()
            };
            let c = build_config(&s, &creds(), &opts()).unwrap();
            client_info_flags(&c)
        };
        let (m0, m1, m2) = (
            wire(AudioMode::PlayLocal),
            wire(AudioMode::PlayRemote),
            wire(AudioMode::DoNotPlay),
        );
        assert!(!m0.contains(F::REMOTE_CONSOLE_AUDIO) && !m0.contains(F::NO_AUDIO_PLAYBACK));
        assert!(m1.contains(F::REMOTE_CONSOLE_AUDIO) && !m1.contains(F::NO_AUDIO_PLAYBACK));
        assert!(!m2.contains(F::REMOTE_CONSOLE_AUDIO) && m2.contains(F::NO_AUDIO_PLAYBACK));
        assert_eq!(flags(AudioMode::PlayLocal), (true, false));
        assert_eq!(flags(AudioMode::PlayRemote), (true, true));
        assert_eq!(flags(AudioMode::DoNotPlay), (false, false));
    }

    #[test]
    fn defaults_map_as_documented() {
        let s = ConnectionSettings::default();
        let c = build_config(&s, &creds(), &opts()).unwrap();
        assert_eq!((c.desktop_size.width, c.desktop_size.height), (1280, 720));
        assert!(c.enable_tls && c.enable_credssp && !c.enable_standard_rdp_security);
        assert_eq!(c.domain.as_deref(), Some("CORP"));
        assert_eq!(c.keyboard_type, KeyboardType::IBM_ENHANCED);
        assert_eq!(c.keyboard_functional_keys_count, 12);
        assert_eq!(c.client_dir, "C:\\Windows\\System32\\mstscax.dll");
        assert!(c.autologon);
        assert!(c.enable_audio_playback && !c.enable_audio_capture && !c.remote_console_audio);
        assert_eq!(c.compression_type, Some(CompressionType::Rdp61));
        assert!(c.enable_server_pointer && !c.pointer_software_rendering);
        assert!(!c.support_dyn_vc_gfx_protocol);
        assert!(!c.remote_application_mode);
        let b = c.bitmap.unwrap();
        assert_eq!(b.color_depth, 32);
        assert_eq!(b.codecs.0.len(), 1, "remotefx only");
        assert!(c.request_data.is_some());
    }

    #[test]
    fn low_depth_has_no_codecs_and_no_compression() {
        let s = ConnectionSettings {
            session_bpp: ColorDepth::Bpp16,
            compression: false,
            ..ConnectionSettings::default()
        };
        let c = build_config(&s, &creds(), &opts()).unwrap();
        let b = c.bitmap.unwrap();
        assert_eq!(b.color_depth, 16);
        assert!(b.codecs.0.is_empty());
        assert_eq!(c.compression_type, None);
    }

    #[test]
    fn credentials_fallbacks_and_errors() {
        let s = ConnectionSettings {
            username: "alice".into(),
            domain: "D".into(),
            ..ConnectionSettings::default()
        };
        let c = Credentials {
            password: Some("x".into()),
            ..Credentials::default()
        };
        let cfg = build_config(&s, &c, &opts()).unwrap();
        assert!(
            matches!(cfg.credentials, RdpCredentials::UsernamePassword { ref username, .. } if username == "alice")
        );
        assert_eq!(cfg.domain.as_deref(), Some("D"));

        let sc = Credentials {
            smartcard_pin: Some("1234".into()),
            ..Credentials::default()
        };
        assert_eq!(
            build_config(&s, &sc, &opts()).unwrap_err(),
            ConfigError::SmartCardUnsupported
        );
    }

    #[test]
    fn autologon_and_prompt() {
        let s = ConnectionSettings {
            prompt_for_credentials: true,
            ..ConnectionSettings::default()
        };
        assert!(!build_config(&s, &creds(), &opts()).unwrap().autologon);
    }

    #[test]
    fn remote_app_mode_enables_rail() {
        let s = ConnectionSettings {
            remote_application_mode: true,
            remote_application_program: "notepad".into(),
            shell_working_directory: "C:\\w".into(),
            ..ConnectionSettings::default()
        };
        let c = build_config(&s, &creds(), &opts()).unwrap();
        assert!(c.alternate_shell.is_empty());
        assert_eq!(c.work_dir, "C:\\w");
        assert!(c.remote_application_mode);
        assert!(c.rail_support_level.contains(RailSupportLevel::SUPPORTED));
        assert!(
            c.rail_support_level
                .contains(RailSupportLevel::HANDSHAKE_EX_SUPPORTED)
        );
        let alias = ConnectionSettings {
            remote_application_mode: true,
            remote_application_program: "||calc".into(),
            ..ConnectionSettings::default()
        };
        let c = build_config(&alias, &creds(), &opts()).unwrap();
        assert!(c.alternate_shell.is_empty());
        let off = build_config(&ConnectionSettings::default(), &creds(), &opts()).unwrap();
        assert!(!off.remote_application_mode);
        assert!(off.rail_support_level.is_empty());
    }

    #[test]
    fn load_balance_info_drops_cookie() {
        let s = ConnectionSettings {
            load_balance_info: "tsv://x".into(),
            ..ConnectionSettings::default()
        };
        assert!(
            build_config(&s, &creds(), &opts())
                .unwrap()
                .request_data
                .is_none()
        );
    }

    #[test]
    fn audio_and_egfx() {
        let s = ConnectionSettings {
            audio_mode: AudioMode::DoNotPlay,
            audio_capture_mode: AudioCaptureMode::Enabled,
            ..ConnectionSettings::default()
        };
        let mut o = opts();
        o.egfx = true;
        let c = build_config(&s, &creds(), &o).unwrap();
        assert!(
            !c.enable_audio_playback && c.enable_audio_capture && c.support_dyn_vc_gfx_protocol
        );
    }

    #[test]
    fn security_modes() {
        let mut s = ConnectionSettings::default();
        assert_eq!(security_policy(&s), (true, true), "negotiate: TLS + NLA");
        s.negotiate_security_layer = false;
        assert_eq!(
            security_policy(&s),
            (false, true),
            "strict NLA: no TLS-only offer"
        );
        let c = build_config(&s, &creds(), &opts()).unwrap();
        assert!(!c.enable_tls && c.enable_credssp);
        s.enable_credssp_support = false;
        assert_eq!(security_policy(&s), (true, false), "no NLA: TLS only");
        s.negotiate_security_layer = true;
        assert_eq!(security_policy(&s), (true, false));
    }

    #[test]
    fn desktop_clamp() {
        assert_eq!(clamp_desktop(1, 1), (200, 200));
        assert_eq!(clamp_desktop(1025, 768), (1024, 768));
        assert_eq!(clamp_desktop(100_000, 100_000), (8192, 8192));
        let mut o = opts();
        o.desktop = (50, 9000);
        let c = build_config(&ConnectionSettings::default(), &creds(), &o).unwrap();
        assert_eq!((c.desktop_size.width, c.desktop_size.height), (200, 8192));
    }

    #[test]
    fn detect_runs() {
        let s = ConnectionSettings::default();
        let o = ConfigOptions::detect(&s, DEFAULT_DESKTOP, true);
        assert!(!o.client_name.is_empty() && o.client_name.chars().count() <= 15);
    }
}
