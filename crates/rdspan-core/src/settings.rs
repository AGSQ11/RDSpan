//! Connection settings: every mstsc.exe option and `.rdp` file property.
//!
//! Field docs name the `.rdp` key and type (`:i` integer, `:s` string) and the
//! default mstsc.exe shows for a fresh `Default.rdp`. Where the Microsoft docs
//! (Remote Desktop "Supported RDP properties" page, learn.microsoft.com
//! `azure/virtual-desktop/rdp-properties`, which `windows-server/remote/
//! remote-desktop-services/clients/rdp-files` now redirects to) state a
//! different default than the mstsc UI uses, both are noted. Booleans map
//! 0 -> false, 1 -> true.
//!
//! Provenance tags used in docs: **MS** = confirmed by the Microsoft RDP
//! properties page; **FreeRDP** = confirmed by FreeRDP `client/common/file.c`
//! and `settings_types.h` (key names and value ranges); **ASSUMED** = from
//! memory of mstsc behaviour, not confirmed by either source.

use std::fmt;

use ironrdp_propertyset::PropertySet;

/// Default RDP TCP port.
pub const DEFAULT_PORT: u16 = 3389;

/// `screen mode id:i` values. Values 1 and 2 and the default 2: MS (VERIFIED).
/// The Microsoft page notes that `use multimon:i:1` overrides this setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum ScreenMode {
    /// 1 = remote session appears in a window.
    Windowed = 1,
    /// 2 = remote session appears full screen. MS default and `Default.rdp` value.
    #[default]
    FullScreen = 2,
}

/// `session bpp:i` values. 15/16/24/32 as offered by mstsc: ASSUMED (the MS page does not
/// list `session bpp`; FreeRDP accepts the key). `Default.rdp` writes 32.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum ColorDepth {
    /// 15 bpp (high color).
    Bpp15 = 15,
    /// 16 bpp (high color).
    Bpp16 = 16,
    /// 24 bpp (true color).
    Bpp24 = 24,
    /// 32 bpp (highest quality). mstsc default.
    #[default]
    Bpp32 = 32,
}

/// `audiomode:i` values 0/1/2 and default 0: MS (VERIFIED).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum AudioMode {
    /// 0 = play sounds on the local computer. mstsc default.
    #[default]
    PlayLocal = 0,
    /// 1 = play sounds on the remote computer.
    PlayRemote = 1,
    /// 2 = do not play sounds.
    DoNotPlay = 2,
}

/// `audiocapturemode:i` values 0/1 and default 0: MS (VERIFIED).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum AudioCaptureMode {
    /// 0 = do not capture audio from the local device. mstsc default.
    #[default]
    Disabled = 0,
    /// 1 = capture audio from the local device and redirect it.
    Enabled = 1,
}

/// `audioqualitymode:i` values: key name FreeRDP (VERIFIED), values 0/1/2 ASSUMED
/// (not on the MS page).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum AudioQualityMode {
    /// 0 = dynamic quality (adjust to bandwidth). Default.
    #[default]
    Dynamic = 0,
    /// 1 = medium quality.
    Medium = 1,
    /// 2 = high quality.
    High = 2,
}

/// `keyboardhook:i` values 0-3 and default 2: MS (VERIFIED). FreeRDP only knows 0-2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum KeyboardHook {
    /// 0 = Windows key combinations apply on the local computer.
    Local = 0,
    /// 1 = apply on the remote computer when the window has focus.
    Remote = 1,
    /// 2 = apply on the remote computer in full screen mode only. mstsc default.
    #[default]
    FullScreenOnly = 2,
    /// 3 = RemoteApp sessions only (apply on the RemoteApp when focused); MS says to
    /// use it only for the published mstsc.exe and only with the Windows client.
    RemoteApp = 3,
}

/// `connection type:i` values 1..=7 (selects the performance profile). The MS
/// page does not document this key and FreeRDP only stores the integer, so the
/// labels are ASSUMED from the mstsc Experience tab; 7 = `Default.rdp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum ConnectionType {
    /// 1 = modem (56 kbps).
    Modem = 1,
    /// 2 = low-speed broadband (256 kbps - 2 Mbps).
    LowSpeedBroadband = 2,
    /// 3 = satellite (2 Mbps - 16 Mbps, high latency).
    Satellite = 3,
    /// 4 = high-speed broadband (2 Mbps - 10 Mbps).
    HighSpeedBroadband = 4,
    /// 5 = WAN (10 Mbps or higher, high latency).
    Wan = 5,
    /// 6 = LAN (10 Mbps or higher).
    Lan = 6,
    /// 7 = detect connection quality automatically. mstsc default.
    #[default]
    AutoDetect = 7,
}

/// `authentication level:i` values 0..=3: MS (VERIFIED). MS lists default 3, but
/// mstsc `Default.rdp` writes 2, which `Default` follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum AuthenticationLevel {
    /// 0 = if server authentication fails, connect without warning.
    ConnectWithoutWarning = 0,
    /// 1 = if server authentication fails, do not connect.
    DoNotConnect = 1,
    /// 2 = if server authentication fails, warn and let the user decide.
    /// mstsc Default.rdp value.
    #[default]
    Warn = 2,
    /// 3 = no authentication requirement specified (Microsoft doc default);
    /// treated like 0 by the trust policy.
    NoRequirement = 3,
}

/// `gatewayusagemethod:i` values 0..=4: FreeRDP `TSC_PROXY_MODE_*` constants
/// (VERIFIED: NONE_DIRECT 0, DIRECT 1, DETECT 2, DEFAULT 3, NONE_DETECT 4; these
/// are the [MS-TSGU] values). The wording of each is from the Microsoft
/// RDP file docs as remembered (ASSUMED).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum GatewayUsageMethod {
    /// 0 = do not use an RD Gateway server.
    Never = 0,
    /// 1 = always use an RD Gateway, even for local connections.
    Always = 1,
    /// 2 = use an RD Gateway if a direct connection cannot be made.
    AutoDetect = 2,
    /// 3 = use the default RD Gateway settings (from policy).
    DefaultSettings = 3,
    /// 4 = do not use an RD Gateway, bypass for local addresses. mstsc default.
    #[default]
    BypassLocal = 4,
}

/// `gatewaycredentialssource:i` values. Accepted range 0..=5 and the meaning of 0
/// (password), 1 (smart card), 2 (any): FreeRDP (VERIFIED; FreeRDP warns and
/// ignores values above 5). Meanings of 3, 4 and 5 and default 4: ASSUMED from
/// `Default.rdp` and older Microsoft docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum GatewayCredentialsSource {
    /// 0 = ask for password (NTLM).
    NtlmPassword = 0,
    /// 1 = use smart card.
    SmartCard = 1,
    /// 2 = "any" (FreeRDP `TSC_PROXY_CREDS_MODE_ANY`, VERIFIED value); the older
    /// Microsoft wording "use the credentials of the logged on user" is ASSUMED.
    CurrentUser = 2,
    /// 3 = prompt the user for credentials (value in range per FreeRDP, meaning ASSUMED).
    Prompt = 3,
    /// 4 = allow user to select later. mstsc default.
    #[default]
    AskLater = 4,
    /// 5 = use cookie-based authentication.
    Cookie = 5,
}

/// `videoplaybackmode:i` values 0/1 and default 1: MS (VERIFIED).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum VideoPlaybackMode {
    /// 0 = do not use RDP efficient multimedia streaming for video playback.
    Disabled = 0,
    /// 1 = use it when possible. mstsc default.
    #[default]
    Enabled = 1,
}

/// `redirected video capture encoding quality:i` values 0/1/2 and default 0: MS (VERIFIED).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum VideoCaptureQuality {
    /// 0 = high compression (quality may suffer with motion). Default.
    #[default]
    HighCompression = 0,
    /// 1 = medium compression.
    Medium = 1,
    /// 2 = low compression, high picture quality.
    HighQuality = 2,
}

/// `drivestoredirect:s` parsed form. Syntax (MS, VERIFIED): empty, `*`,
/// `DynamicDrives`, or a `;` separated list such as `C:\;E:\;`. A list may also
/// mix in the `DynamicDrives` token (`C:;D:;DynamicDrives`, ASSUMED from mstsc);
/// that token is kept as an element of [`RedirectDrives::List`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum RedirectDrives {
    /// Empty value: do not redirect any drive. mstsc default.
    #[default]
    None,
    /// `*`: redirect all drives, including ones connected later.
    All,
    /// `DynamicDrives`: redirect drives connected later.
    DynamicDrives,
    /// Explicit list, e.g. `C:\;E:\;` (on Linux: mount points or folder paths).
    /// May contain the literal `DynamicDrives` token.
    List(Vec<String>),
}

impl RedirectDrives {
    /// Parses the value of `drivestoredirect:s`. Never fails; empty segments are dropped.
    pub fn parse(value: &str) -> Self {
        let v = value.trim();
        if v.is_empty() {
            return Self::None;
        }
        if v == "*" {
            return Self::All;
        }
        if v.eq_ignore_ascii_case("DynamicDrives") {
            return Self::DynamicDrives;
        }
        let items: Vec<String> = v
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        if items.is_empty() {
            Self::None
        } else if items.iter().any(|i| i == "*") {
            Self::All
        } else {
            Self::List(items)
        }
    }

    /// Formats the value of `drivestoredirect:s` the way mstsc writes it
    /// (list entries each followed by `;`).
    pub fn to_rdp_value(&self) -> String {
        match self {
            Self::None => String::new(),
            Self::All => "*".to_owned(),
            Self::DynamicDrives => "DynamicDrives".to_owned(),
            Self::List(items) => items.iter().map(|i| format!("{i};")).collect(),
        }
    }
}

/// One local monitor, used for `/multimon`, `/span` and `MonitorLayout`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MonitorSpec {
    /// Left edge in virtual desktop pixels.
    pub x: i32,
    /// Top edge in virtual desktop pixels.
    pub y: i32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Scale factor in percent (100, 125, 150, ...).
    pub scale_percent: u32,
    /// True for the primary monitor.
    pub is_primary: bool,
}

/// Logon credentials. `Debug` redacts secrets.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Credentials {
    /// User name (`username:s`).
    pub username: String,
    /// Domain (`domain:s`); empty when none.
    pub domain: String,
    /// Password; `None` when unknown (prompt the user).
    pub password: Option<String>,
    /// Smart card PIN; `None` when not using smart card logon.
    pub smartcard_pin: Option<String>,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("username", &self.username)
            .field("domain", &self.domain)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field(
                "smartcard_pin",
                &self.smartcard_pin.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// Every mstsc.exe / `.rdp` setting. `Default` yields mstsc's fresh
/// `Default.rdp` behaviour.
#[derive(Debug, Clone, PartialEq)]
pub struct ConnectionSettings {
    // ---- General / connection -------------------------------------------
    /// .rdp key: "full address:s" (host or host:port; IPv6 in brackets). Default: empty.
    pub full_address: String,
    /// .rdp key: "alternate full address:s" (fallback address). Default: empty.
    pub alternate_full_address: String,
    /// .rdp key: "server port:i" (TCP port). Default: 3389.
    pub server_port: u16,
    /// .rdp key: "username:s". Default: empty.
    pub username: String,
    /// .rdp key: "domain:s". Default: empty.
    pub domain: String,
    /// .rdp key: "prompt for credentials:i" (1 = always prompt; FreeRDP key VERIFIED). Default: 0.
    pub prompt_for_credentials: bool,
    /// .rdp key: "prompt for credentials on client:i" (prompt on the client
    /// rather than the server). Default: 0.
    pub prompt_for_credentials_on_client: bool,
    /// .rdp key: "promptcredentialonce:i" (reuse gateway credentials for the
    /// remote computer). Default 1 in both `Default.rdp` and the Microsoft docs (MS VERIFIED).
    pub prompt_credential_once: bool,
    /// .rdp key: "authentication level:i". Default.rdp: 2 (warn); Microsoft doc default 3.
    pub authentication_level: AuthenticationLevel,
    /// .rdp key: "enablecredsspsupport:i" (use CredSSP/NLA). Default: 1.
    pub enable_credssp_support: bool,
    /// .rdp key: "negotiate security layer:i" (negotiate protocol; 0 = force
    /// legacy RDP security). Default: 1.
    pub negotiate_security_layer: bool,
    /// .rdp key: "enablerdsaadauth:i" (Microsoft Entra ID authentication). Default: 0.
    pub enable_rds_aad_auth: bool,
    /// .rdp key: "targetisaadjoined:i" (legacy; replaced by enablerdsaadauth). Default: 0.
    pub target_is_aad_joined: bool,
    /// .rdp key: "kdcproxyname:s" (FQDN of a KDC proxy). Default: empty.
    pub kdc_proxy_name: String,
    /// .rdp key: "rdgiskdcproxy:i" (gateway doubles as KDC proxy). Default: 0.
    pub rdg_is_kdc_proxy: bool,
    /// .rdp key: "administrative session:i" (connect to console/admin session;
    /// mstsc `/admin`). Default: 0.
    pub administrative_session: bool,
    /// .rdp key: "restrictedadmin:i" (Restricted Admin mode; mstsc
    /// `/restrictedAdmin`). Not on the MS page nor in FreeRDP, key name ASSUMED. Default: 0.
    pub restricted_admin: bool,
    /// .rdp key: "remoteguard:i" (Remote Credential Guard; mstsc `/remoteGuard`).
    /// Not on the MS page nor in FreeRDP, key name ASSUMED. Default: 0.
    pub remote_guard: bool,
    /// .rdp key: "public mode:i" (public computer mode, do not cache
    /// credentials/bitmaps; mstsc `/public`). Key name with the space: FreeRDP
    /// (VERIFIED). Default: 0.
    pub public_mode: bool,
    /// .rdp key: "loadbalanceinfo:s" (routing token/cookie for brokers). Default: empty.
    pub load_balance_info: String,
    /// .rdp key: "use redirection server name:i" (use the name returned by a
    /// redirection server). Default: 0.
    pub use_redirection_server_name: bool,
    /// .rdp key: "alternate shell:s" (program to start instead of explorer). Default: empty.
    pub alternate_shell: String,
    /// .rdp key: "shell working directory:s". Default: empty.
    pub shell_working_directory: String,
    /// .rdp key: "disableconnectionsharing:i" (1 = always start a new
    /// connection instead of reconnecting). Default: 0.
    pub disable_connection_sharing: bool,
    /// .rdp key: "autoreconnection enabled:i". Default: 1.
    pub autoreconnection_enabled: bool,
    /// .rdp key: "autoreconnect max retries:i". Default: 20.
    pub autoreconnect_max_retries: u32,
    /// .rdp key: "enableworkspacereconnect:i" (RemoteApp/Workspace reconnect). Default: 0.
    pub enable_workspace_reconnect: bool,
    /// .rdp key: "disable ctrl+alt+del:i" (legacy; disables the Ctrl+Alt+Del
    /// secure attention equivalent hotkey handling). Default: 0.
    pub disable_ctrl_alt_del: bool,

    // ---- RD Gateway ------------------------------------------------------
    /// .rdp key: "gatewayhostname:s" (RD Gateway host). Default: empty.
    pub gateway_hostname: String,
    /// .rdp key: "gatewayusagemethod:i". Default: 4.
    pub gateway_usage_method: GatewayUsageMethod,
    /// .rdp key: "gatewaycredentialssource:i". Default: 4.
    pub gateway_credentials_source: GatewayCredentialsSource,
    /// .rdp key: "gatewayprofileusagemethod:i" (0 = default profile, 1 = explicit
    /// settings from this file). Default: 0.
    pub gateway_profile_usage_method: u8,
    /// .rdp key: "gatewaybrokeringtype:i". Default: 0.
    pub gateway_brokering_type: u8,

    // ---- Display ---------------------------------------------------------
    /// .rdp key: "screen mode id:i". Microsoft doc default 2 and `Default.rdp` 2
    /// (VERIFIED); `Default` follows mstsc.
    pub screen_mode: ScreenMode,
    /// .rdp key: "desktopwidth:i" (200..=8192 px). Default: None (match local display).
    pub desktop_width: Option<u32>,
    /// .rdp key: "desktopheight:i" (200..=8192 px). Default: None (match local display).
    pub desktop_height: Option<u32>,
    /// .rdp key: "desktop size id:i" (0 = 640x480, 1 = 800x600, 2 = 1024x768,
    /// 3 = 1280x1024, 4 = 1600x1200); overridden by width/height. Default: None.
    pub desktop_size_id: Option<u8>,
    /// .rdp key: "desktopscalefactor:i" (100,125,150,175,200,250,300,400,500;
    /// deprecated). Default: None (match local device).
    pub desktop_scale_factor: Option<u32>,
    /// .rdp key: "session bpp:i". Default: 32.
    pub session_bpp: ColorDepth,
    /// .rdp key: "smart sizing:i" (scale remote content to the window). Default: 0.
    pub smart_sizing: bool,
    /// .rdp key: "dynamic resolution:i" (resize session with the window). Default: 1.
    pub dynamic_resolution: bool,
    /// .rdp key: "use multimon:i" (use all local displays). Microsoft doc
    /// default 1; `Default.rdp` 0 (this crate: 0).
    pub use_multimon: bool,
    /// .rdp key: "span monitors:i" (span one big rectangle over all monitors;
    /// mstsc `/span`). Default: 0.
    pub span_monitors: bool,
    /// .rdp key: "selectedmonitors:s" (comma separated monitor ids, first is
    /// primary; requires use multimon). Default: empty (all).
    pub selected_monitors: String,
    /// .rdp key: "maximizetocurrentdisplays:i". Default: 0.
    pub maximize_to_current_displays: bool,
    /// .rdp key: "singlemoninwindowedmode:i". Default: 0.
    pub single_mon_in_windowed_mode: bool,
    /// .rdp key: "displayconnectionbar:i" (show the connection bar in full
    /// screen). Default: 1.
    pub display_connection_bar: bool,
    /// .rdp key: "pinconnectionbar:i" (keep the connection bar pinned). Default: 1.
    pub pin_connection_bar: bool,
    /// .rdp key: "winposstr:s" (window position, form
    /// `0,<maximized 1|3>,left,top,right,bottom`). Default: empty.
    pub winposstr: String,

    // ---- Local resources -------------------------------------------------
    /// .rdp key: "audiomode:i". Default: 0.
    pub audio_mode: AudioMode,
    /// .rdp key: "audiocapturemode:i" (microphone). Default: 0.
    pub audio_capture_mode: AudioCaptureMode,
    /// .rdp key: "audioqualitymode:i". Default: 0.
    pub audio_quality_mode: AudioQualityMode,
    /// .rdp key: "keyboardhook:i". Default: 2.
    pub keyboard_hook: KeyboardHook,
    /// .rdp key: "redirectclipboard:i". mstsc UI default 1 (Microsoft doc default 0).
    pub redirect_clipboard: bool,
    /// .rdp key: "redirectprinters:i". mstsc UI default 1 (Microsoft doc default 0).
    pub redirect_printers: bool,
    /// .rdp key: "redirectcomports:i" (serial ports). Default.rdp 0 (Microsoft doc default 1).
    pub redirect_comports: bool,
    /// .rdp key: "redirectsmartcards:i". Default: 1.
    pub redirect_smartcards: bool,
    /// .rdp key: "redirectwebauthn:i" (MS VERIFIED, default 1).
    pub redirect_webauthn: bool,
    /// .rdp key: "redirectlocation:i" (share local location). Default: 0.
    pub redirect_location: bool,
    /// .rdp key: "redirectposdevices:i" (Point of Service devices). Default: 0.
    pub redirect_pos_devices: bool,
    /// .rdp key: "redirectdirectx:i" (ignored by modern mstsc, preserved). Default: 0.
    pub redirect_directx: bool,
    /// .rdp key: "drivestoredirect:s". Default: empty (none).
    pub drives_to_redirect: RedirectDrives,
    /// .rdp key: "devicestoredirect:s" (MTP/PTP devices; `*`, `DynamicDevices`
    /// or a `;` list of device instance paths; MS VERIFIED). Microsoft doc default
    /// `*`; mstsc `Default.rdp`: empty.
    pub devices_to_redirect: String,
    /// .rdp key: "camerastoredirect:s" (`*` or a `;` list of KSCATEGORY_VIDEO_CAMERA
    /// symbolic links, `-` prefix excludes one; MS VERIFIED). Default: empty.
    pub cameras_to_redirect: String,
    /// .rdp key: "usbdevicestoredirect:s" (`*`, `{class GUID}` or instance ID; MS
    /// VERIFIED, `;` separated). Default: empty.
    pub usb_devices_to_redirect: String,
    /// .rdp key: "encode redirected video capture:i". Default: 1.
    pub encode_redirected_video_capture: bool,
    /// .rdp key: "redirected video capture encoding quality:i". Default: 0.
    pub redirected_video_capture_quality: VideoCaptureQuality,
    /// .rdp key: "SmartRawPrinters:s" (`*` or driver name prefixes; AVD only). Default: empty.
    pub smart_raw_printers: String,

    // ---- Experience / performance ----------------------------------------
    /// .rdp key: "connection type:i". Default: 7.
    pub connection_type: ConnectionType,
    /// .rdp key: "networkautodetect:i". Default: 1.
    pub network_auto_detect: bool,
    /// .rdp key: "bandwidthautodetect:i". Default: 1.
    pub bandwidth_auto_detect: bool,
    /// .rdp key: "compression:i" (bulk compression). Default: 1.
    pub compression: bool,
    /// .rdp key: "videoplaybackmode:i". Default: 1.
    pub video_playback_mode: VideoPlaybackMode,
    /// .rdp key: "bitmapcachepersistenable:i" (persistent bitmap caching). Default: 1.
    pub bitmap_cache_persist_enable: bool,
    /// .rdp key: "bitmapcachesize:i" (KB, legacy). Default: None (client decides).
    pub bitmap_cache_size: Option<u32>,
    /// .rdp key: "disable wallpaper:i" (1 = desktop background off). Default: 0
    /// (LAN/auto profile shows wallpaper).
    pub disable_wallpaper: bool,
    /// .rdp key: "allow font smoothing:i". Default: 0 in Default.rdp (ClearType off
    /// until profile applies).
    pub allow_font_smoothing: bool,
    /// .rdp key: "allow desktop composition:i" (Aero). Default: 0.
    pub allow_desktop_composition: bool,
    /// .rdp key: "disable full window drag:i" (1 = show only outline). Default: 1.
    pub disable_full_window_drag: bool,
    /// .rdp key: "disable menu anims:i". Default: 1.
    pub disable_menu_anims: bool,
    /// .rdp key: "disable themes:i". Default: 0.
    pub disable_themes: bool,
    /// .rdp key: "disable cursor setting:i" (1 = no cursor shadow/blink). Default: 0.
    pub disable_cursor_setting: bool,

    // ---- RemoteApp ---------------------------------------------------------
    /// .rdp key: "remoteapplicationmode:i" (start as RemoteApp). Default: 0.
    pub remote_application_mode: bool,
    /// .rdp key: "remoteapplicationname:s" (display name). Default: empty.
    pub remote_application_name: String,
    /// .rdp key: "remoteapplicationprogram:s" (alias or path, e.g. `||calc`). Default: empty.
    pub remote_application_program: String,
    /// .rdp key: "remoteapplicationappid:s". Default: empty.
    pub remote_application_appid: String,
    /// .rdp key: "remoteapplicationcmdline:s". Default: empty.
    pub remote_application_cmdline: String,
    /// .rdp key: "remoteapplicationfile:s" (file opened by the RemoteApp). Default: empty.
    pub remote_application_file: String,
    /// .rdp key: "remoteapplicationguid:s". Default: empty.
    pub remote_application_guid: String,
    /// .rdp key: "remoteapplicationicon:s" (.ico path shown while launching). Default: empty.
    pub remote_application_icon: String,
    /// .rdp key: "remoteapplicationexpandcmdline:i" (1 = expand env vars remotely). Default: 1.
    pub remote_application_expand_cmdline: bool,
    /// .rdp key: "remoteapplicationexpandworkingdir:i" (1 = expand remotely). Default: 1.
    pub remote_application_expand_workingdir: bool,
    /// .rdp key: "disableremoteappcapscheck:i" (skip the server RemoteApp
    /// capability check). Default: 0.
    pub disable_remote_app_caps_check: bool,

    // ---- Unknown keys ------------------------------------------------------
    /// Keys not modelled above, preserved so saving a file never loses data.
    pub extra: PropertySet,
}

/// Splits an address string as typed in the mstsc Computer box into host and
/// optional port. Accepts `host`, `host:3390`, `[2001:db8::1]` and
/// `[2001:db8::1]:3390`. A bare IPv6 literal (more than one colon, no
/// brackets) is returned whole as the host. The returned host keeps its
/// brackets when it was bracketed.
pub fn split_host_port(address: &str) -> (&str, Option<u16>) {
    let a = address.trim();
    if let Some(rest) = a.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            let host_end = end + 2; // include both brackets
            let host = &a[..host_end];
            let tail = &a[host_end..];
            let port = tail
                .strip_prefix(':')
                .and_then(|p| p.trim().parse::<u16>().ok());
            return (host, port);
        }
        return (a, None);
    }
    match a.matches(':').count() {
        1 => {
            if let Some((h, p)) = a.split_once(':')
                && let Ok(port) = p.trim().parse::<u16>()
            {
                return (h, Some(port));
            }
            (a, None)
        }
        _ => (a, None),
    }
}

impl ConnectionSettings {
    /// Host part of [`full_address`](Self::full_address) without brackets or port.
    pub fn host(&self) -> &str {
        let (h, _) = split_host_port(&self.full_address);
        h.strip_prefix('[')
            .and_then(|x| x.strip_suffix(']'))
            .unwrap_or(h)
    }

    /// Effective TCP port: the port embedded in `full address` if any, else
    /// [`server_port`](Self::server_port).
    pub fn port(&self) -> u16 {
        split_host_port(&self.full_address)
            .1
            .unwrap_or(self.server_port)
    }

    /// `host:port` suitable for a trust store key or log line; IPv6 hosts are
    /// bracketed.
    pub fn host_port(&self) -> String {
        let host = self.host();
        if host.contains(':') {
            format!("[{host}]:{}", self.port())
        } else {
            format!("{host}:{}", self.port())
        }
    }

    /// Sets `full address` (host only, IPv6 bracketed) and `server port`.
    /// `host` may itself contain a port or brackets (as typed by a user); an
    /// embedded port overrides `port`.
    pub fn set_full_address(&mut self, host: &str, port: u16) {
        let (h, embedded) = split_host_port(host);
        let bare = h
            .strip_prefix('[')
            .and_then(|x| x.strip_suffix(']'))
            .unwrap_or(h);
        self.full_address = if bare.contains(':') {
            format!("[{bare}]")
        } else {
            bare.to_owned()
        };
        self.server_port = embedded.unwrap_or(port);
    }
}

impl Default for ConnectionSettings {
    fn default() -> Self {
        Self {
            full_address: String::new(),
            alternate_full_address: String::new(),
            server_port: DEFAULT_PORT,
            username: String::new(),
            domain: String::new(),
            prompt_for_credentials: false,
            prompt_for_credentials_on_client: false,
            prompt_credential_once: true,
            authentication_level: AuthenticationLevel::Warn,
            enable_credssp_support: true,
            negotiate_security_layer: true,
            enable_rds_aad_auth: false,
            target_is_aad_joined: false,
            kdc_proxy_name: String::new(),
            rdg_is_kdc_proxy: false,
            administrative_session: false,
            restricted_admin: false,
            remote_guard: false,
            public_mode: false,
            load_balance_info: String::new(),
            use_redirection_server_name: false,
            alternate_shell: String::new(),
            shell_working_directory: String::new(),
            disable_connection_sharing: false,
            autoreconnection_enabled: true,
            autoreconnect_max_retries: 20,
            enable_workspace_reconnect: false,
            disable_ctrl_alt_del: false,
            gateway_hostname: String::new(),
            gateway_usage_method: GatewayUsageMethod::BypassLocal,
            gateway_credentials_source: GatewayCredentialsSource::AskLater,
            gateway_profile_usage_method: 0,
            gateway_brokering_type: 0,
            screen_mode: ScreenMode::FullScreen,
            desktop_width: None,
            desktop_height: None,
            desktop_size_id: None,
            desktop_scale_factor: None,
            session_bpp: ColorDepth::Bpp32,
            smart_sizing: false,
            dynamic_resolution: true,
            use_multimon: false,
            span_monitors: false,
            selected_monitors: String::new(),
            maximize_to_current_displays: false,
            single_mon_in_windowed_mode: false,
            display_connection_bar: true,
            pin_connection_bar: true,
            winposstr: String::new(),
            audio_mode: AudioMode::PlayLocal,
            audio_capture_mode: AudioCaptureMode::Disabled,
            audio_quality_mode: AudioQualityMode::Dynamic,
            keyboard_hook: KeyboardHook::FullScreenOnly,
            redirect_clipboard: true,
            redirect_printers: true,
            redirect_comports: false,
            redirect_smartcards: true,
            redirect_webauthn: true,
            redirect_location: false,
            redirect_pos_devices: false,
            redirect_directx: false,
            drives_to_redirect: RedirectDrives::None,
            devices_to_redirect: String::new(),
            cameras_to_redirect: String::new(),
            usb_devices_to_redirect: String::new(),
            encode_redirected_video_capture: true,
            redirected_video_capture_quality: VideoCaptureQuality::HighCompression,
            smart_raw_printers: String::new(),
            connection_type: ConnectionType::AutoDetect,
            network_auto_detect: true,
            bandwidth_auto_detect: true,
            compression: true,
            video_playback_mode: VideoPlaybackMode::Enabled,
            bitmap_cache_persist_enable: true,
            bitmap_cache_size: None,
            disable_wallpaper: false,
            allow_font_smoothing: false,
            allow_desktop_composition: false,
            disable_full_window_drag: true,
            disable_menu_anims: true,
            disable_themes: false,
            disable_cursor_setting: false,
            remote_application_mode: false,
            remote_application_name: String::new(),
            remote_application_program: String::new(),
            remote_application_appid: String::new(),
            remote_application_cmdline: String::new(),
            remote_application_file: String::new(),
            remote_application_guid: String::new(),
            remote_application_icon: String::new(),
            remote_application_expand_cmdline: true,
            remote_application_expand_workingdir: true,
            disable_remote_app_caps_check: false,
            extra: PropertySet::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_mstsc() {
        let s = ConnectionSettings::default();
        assert_eq!(s.server_port, DEFAULT_PORT);
        assert_eq!(ColorDepth::Bpp32 as u8, 32);
        assert_eq!(KeyboardHook::FullScreenOnly as u8, 2);
        assert_eq!(ConnectionType::AutoDetect as u8, 7);
        assert!(s.autoreconnection_enabled);
        assert_eq!(s.screen_mode, ScreenMode::FullScreen);
        assert!(s.prompt_credential_once);
    }

    #[test]
    fn address_splitting() {
        assert_eq!(split_host_port("host"), ("host", None));
        assert_eq!(split_host_port("host:3390"), ("host", Some(3390)));
        assert_eq!(
            split_host_port("[2001:db8::1]:3390"),
            ("[2001:db8::1]", Some(3390))
        );
        assert_eq!(split_host_port("[2001:db8::1]"), ("[2001:db8::1]", None));
        assert_eq!(split_host_port("2001:db8::1"), ("2001:db8::1", None));
        let mut s = ConnectionSettings::default();
        s.set_full_address("2001:db8::1", 3390);
        assert_eq!(s.full_address, "[2001:db8::1]");
        assert_eq!((s.host(), s.port()), ("2001:db8::1", 3390));
        assert_eq!(s.host_port(), "[2001:db8::1]:3390");
        s.full_address = "srv:4000".into();
        assert_eq!((s.host(), s.port()), ("srv", 4000));
    }

    #[test]
    fn redirect_drives_syntax() {
        assert_eq!(RedirectDrives::parse(""), RedirectDrives::None);
        assert_eq!(RedirectDrives::parse("*"), RedirectDrives::All);
        assert_eq!(
            RedirectDrives::parse("DynamicDrives"),
            RedirectDrives::DynamicDrives
        );
        let l = RedirectDrives::parse("C:;D:;DynamicDrives");
        assert_eq!(
            l,
            RedirectDrives::List(vec!["C:".into(), "D:".into(), "DynamicDrives".into()])
        );
        assert_eq!(
            RedirectDrives::parse("C:\\;E:\\;").to_rdp_value(),
            "C:\\;E:\\;"
        );
    }

    #[test]
    fn credentials_debug_redacts_secrets() {
        let c = Credentials {
            username: "bob".into(),
            domain: String::new(),
            password: Some("hunter2".into()),
            smartcard_pin: Some("1234".into()),
        };
        let d = format!("{c:?}");
        assert!(!d.contains("hunter2") && !d.contains("1234"));
    }
}
