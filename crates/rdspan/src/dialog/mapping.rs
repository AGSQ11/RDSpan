//! GTK-free mapping helpers between dialog widgets and [`ConnectionSettings`].

use rdspan_core::settings::{
    ConnectionSettings, ConnectionType, GatewayUsageMethod, RedirectDrives, ScreenMode,
    split_host_port,
};

/// Slider sizes offered by mstsc, in ascending order.
pub const STANDARD_SIZES: [(u32, u32); 13] = [
    (640, 480),
    (800, 600),
    (1024, 768),
    (1280, 720),
    (1280, 1024),
    (1366, 768),
    (1440, 900),
    (1600, 900),
    (1680, 1050),
    (1920, 1080),
    (1920, 1200),
    (2560, 1440),
    (3840, 2160),
];

/// One position of the display size slider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeStep {
    /// A fixed desktop size in pixels.
    Size(u32, u32),
    /// Full screen (the last step).
    FullScreen,
}

/// Slider steps for a primary monitor of `monitor` pixels: every standard size
/// that fits, then [`SizeStep::FullScreen`]. The smallest size is always kept.
pub fn steps_for_monitor(monitor: (u32, u32)) -> Vec<SizeStep> {
    let mut steps: Vec<SizeStep> = STANDARD_SIZES
        .iter()
        .filter(|(w, h)| *w <= monitor.0 && *h <= monitor.1)
        .map(|&(w, h)| SizeStep::Size(w, h))
        .collect();
    if steps.is_empty() {
        steps.push(SizeStep::Size(STANDARD_SIZES[0].0, STANDARD_SIZES[0].1));
    }
    steps.push(SizeStep::FullScreen);
    steps
}

/// Text under the slider for a step.
pub fn step_text(step: SizeStep) -> String {
    match step {
        SizeStep::Size(w, h) => format!("{w} by {h} pixels"),
        SizeStep::FullScreen => "Full Screen".to_string(),
    }
}

/// Slider position for the given settings. The second value is `Some(size)`
/// when the size is not on the slider (it is then kept untouched until the
/// user moves the slider).
pub fn step_index_for(
    steps: &[SizeStep],
    mode: ScreenMode,
    width: Option<u32>,
    height: Option<u32>,
) -> (usize, Option<(u32, u32)>) {
    let full = steps.len().saturating_sub(1);
    if mode == ScreenMode::FullScreen {
        return (full, None);
    }
    let (Some(w), Some(h)) = (width, height) else {
        return (full, None);
    };
    if let Some(i) = steps.iter().position(|s| *s == SizeStep::Size(w, h)) {
        return (i, None);
    }
    // Nearest not larger than the requested area, else the smallest.
    let area = u64::from(w) * u64::from(h);
    let mut best = 0;
    for (i, s) in steps.iter().enumerate() {
        if let SizeStep::Size(sw, sh) = s
            && u64::from(*sw) * u64::from(*sh) <= area
        {
            best = i;
        }
    }
    (best, Some((w, h)))
}

/// Split a user name entry. `DOMAIN\user` yields `(domain, user)`. A UPN
/// (`user@domain`) is kept whole in the user name with an empty domain,
/// which is how Windows treats it.
pub fn split_user(input: &str) -> (String, String) {
    let t = input.trim();
    match t.split_once('\\') {
        Some((d, u)) if !d.is_empty() => (d.to_string(), u.to_string()),
        Some((_, u)) => (String::new(), u.to_string()),
        None => (String::new(), t.to_string()),
    }
}

/// Inverse of [`split_user`] for display.
pub fn join_user(domain: &str, user: &str) -> String {
    if domain.is_empty() || user.contains('@') || user.contains('\\') {
        user.to_string()
    } else {
        format!("{domain}\\{user}")
    }
}

/// Experience tab check boxes, in the positive wording of the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PerfFlags {
    /// Desktop background.
    pub background: bool,
    /// Font smoothing.
    pub font_smoothing: bool,
    /// Desktop composition.
    pub composition: bool,
    /// Show window contents while dragging.
    pub window_drag: bool,
    /// Menu and window animation.
    pub menu_anims: bool,
    /// Visual styles.
    pub themes: bool,
}

/// Check box state selected by a connection speed preset. The matrix is
/// FreeRDP's `freerdp_apply_connection_type` table (columns: background,
/// font smoothing, composition, window drag, menu animation, visual styles).
/// Auto detect has no preset: its boxes keep the stored values, greyed.
pub fn preset_flags(t: ConnectionType) -> PerfFlags {
    let f = |background, font_smoothing, composition, window_drag, menu_anims, themes| PerfFlags {
        background,
        font_smoothing,
        composition,
        window_drag,
        menu_anims,
        themes,
    };
    match t {
        ConnectionType::Modem => f(false, false, false, false, false, false),
        ConnectionType::LowSpeedBroadband => f(false, false, false, false, false, true),
        ConnectionType::Satellite | ConnectionType::HighSpeedBroadband => {
            f(false, false, true, false, false, true)
        }
        ConnectionType::Wan | ConnectionType::Lan | ConnectionType::AutoDetect => {
            f(true, true, true, true, true, true)
        }
    }
}

/// Drop down index (0..=6) of a connection type.
pub fn connection_type_index(t: ConnectionType) -> u32 {
    u32::from(t as u8) - 1
}

/// Connection type of a drop down index; out of range gives auto detect.
pub fn connection_type_from_index(i: u32) -> ConnectionType {
    match i {
        0 => ConnectionType::Modem,
        1 => ConnectionType::LowSpeedBroadband,
        2 => ConnectionType::Satellite,
        3 => ConnectionType::HighSpeedBroadband,
        4 => ConnectionType::Wan,
        5 => ConnectionType::Lan,
        _ => ConnectionType::AutoDetect,
    }
}

/// Keep `base` when it already shows at drop down position `idx` (so values
/// the UI cannot express survive a round trip), else convert the index.
pub fn keep_or<T: Copy + PartialEq>(
    idx: u32,
    base: T,
    to_index: impl Fn(T) -> u32,
    from_index: impl Fn(u32) -> T,
) -> T {
    if to_index(base) == idx {
        base
    } else {
        from_index(idx)
    }
}

/// Radio choice in the RD Gateway dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatewayChoice {
    /// Automatically detect RD Gateway server settings.
    Auto,
    /// Use explicit server settings.
    UseThese {
        /// Bypass the gateway for local addresses.
        bypass_local: bool,
    },
    /// Do not use an RD Gateway server.
    DoNotUse,
}

/// Radio shown for stored values (Microsoft: `gatewayprofileusagemethod` 0 is
/// the automatic profile; with 1 the explicit `gatewayusagemethod` applies).
pub fn gateway_choice(profile: u8, usage: GatewayUsageMethod) -> GatewayChoice {
    if profile == 0 {
        return GatewayChoice::Auto;
    }
    match usage {
        GatewayUsageMethod::Always => GatewayChoice::UseThese {
            bypass_local: false,
        },
        GatewayUsageMethod::AutoDetect => GatewayChoice::UseThese { bypass_local: true },
        _ => GatewayChoice::DoNotUse,
    }
}

/// `(usage method, profile usage method)` stored for a radio choice. Auto
/// keeps the stored usage method (never writes 3).
pub fn gateway_settings(c: GatewayChoice, base: GatewayUsageMethod) -> (GatewayUsageMethod, u8) {
    match c {
        GatewayChoice::Auto => (base, 0),
        GatewayChoice::UseThese { bypass_local: true } => (GatewayUsageMethod::AutoDetect, 1),
        GatewayChoice::UseThese {
            bypass_local: false,
        } => (GatewayUsageMethod::Always, 1),
        GatewayChoice::DoNotUse => (GatewayUsageMethod::Never, 1),
    }
}

/// Validate what was typed in the Computer box. Accepts `host`, `host:port`,
/// `[v6]`, `[v6]:port` and a bare IPv6 literal; rejects an empty field, empty
/// brackets and a `:` without a valid port (1..=65535).
pub fn validate_address(input: &str) -> Result<(), &'static str> {
    const BAD_PORT: &str = "The port number is not valid (use 1 to 65535).";
    let a = input.trim();
    if a.is_empty() {
        return Err("Enter the name of the remote computer.");
    }
    let port_ok = |p: Option<u16>| match p {
        Some(p) if p != 0 => Ok(()),
        _ => Err(BAD_PORT),
    };
    if let Some(rest) = a.strip_prefix('[') {
        let Some(end) = rest.find(']') else {
            return Err("The address has an unclosed bracket.");
        };
        if end == 0 {
            return Err("The address in brackets is empty.");
        }
        let tail = &rest[end + 1..];
        return if tail.is_empty() {
            Ok(())
        } else if tail.starts_with(':') {
            port_ok(split_host_port(a).1)
        } else {
            Err("The address is not valid.")
        };
    }
    match a.matches(':').count() {
        0 => Ok(()),
        1 => {
            let (host, port) = split_host_port(a);
            if host.is_empty() || host == a {
                return Err(BAD_PORT);
            }
            port_ok(port)
        }
        _ => Ok(()),
    }
}

/// Store a user name as typed into `s`. When the text embeds the domain
/// (`DOMAIN\user` or a UPN) the separate `domain` is cleared; a plain name
/// leaves the loaded `domain` alone.
pub fn apply_typed_user(s: &mut ConnectionSettings, typed: &str) {
    let typed = typed.trim();
    if typed == join_user(&s.domain, &s.username) {
        return;
    }
    if typed.contains('\\') || typed.contains('@') {
        s.domain.clear();
    }
    s.username = typed.to_string();
}

/// Credentials identity for the engine/prompt: `DOMAIN\user` is split, a UPN
/// stays whole, a plain name takes the stored `domain`.
pub fn identity(s: &ConnectionSettings) -> (String, String) {
    if s.username.contains('\\') {
        let (d, u) = split_user(&s.username);
        (d, u)
    } else if s.username.contains('@') {
        (String::new(), s.username.clone())
    } else {
        (s.domain.clone(), s.username.clone())
    }
}

/// Token for "drives that I plug in later" inside an explicit list.
pub const DYNAMIC_DRIVES: &str = "DynamicDrives";

/// Build the drive setting from the check boxes.
pub fn drives_from_selection(
    selected: &[String],
    all_mounts: usize,
    dynamic: bool,
) -> RedirectDrives {
    if selected.is_empty() {
        return if dynamic {
            RedirectDrives::DynamicDrives
        } else {
            RedirectDrives::None
        };
    }
    if dynamic && all_mounts > 0 && selected.len() == all_mounts {
        return RedirectDrives::All;
    }
    let mut v = selected.to_vec();
    if dynamic {
        v.push(DYNAMIC_DRIVES.to_string());
    }
    RedirectDrives::List(v)
}

/// Inverse of [`drives_from_selection`]: `(paths, dynamic, all)`.
pub fn selection_from_drives(d: &RedirectDrives) -> (Vec<String>, bool, bool) {
    match d {
        RedirectDrives::None => (Vec::new(), false, false),
        RedirectDrives::All => (Vec::new(), true, true),
        RedirectDrives::DynamicDrives => (Vec::new(), true, false),
        RedirectDrives::List(l) => {
            let dynamic = l.iter().any(|s| s == DYNAMIC_DRIVES);
            let paths = l
                .iter()
                .filter(|s| !s.is_empty() && *s != DYNAMIC_DRIVES)
                .cloned()
                .collect();
            (paths, dynamic, false)
        }
    }
}

/// A local mount point that can be redirected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountInfo {
    /// Mount point path.
    pub path: String,
    /// Device or source.
    pub device: String,
    /// Filesystem type.
    pub fstype: String,
}

fn unescape_mount(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && let Some(oct) = s.get(i + 1..i + 4)
            && let Ok(v) = u8::from_str_radix(oct, 8)
        {
            out.push(v);
            i += 4;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse `/proc/mounts` content, keeping real storage (block devices, network
/// and FUSE block filesystems) and `/`.
pub fn parse_mounts(content: &str) -> Vec<MountInfo> {
    const REAL: [&str; 17] = [
        "ext2", "ext3", "ext4", "xfs", "btrfs", "vfat", "exfat", "ntfs", "ntfs3", "fuseblk", "nfs",
        "nfs4", "cifs", "zfs", "f2fs", "hfsplus", "iso9660",
    ];
    let mut out: Vec<MountInfo> = Vec::new();
    for line in content.lines() {
        let mut it = line.split_whitespace();
        let (Some(dev), Some(path), Some(fs)) = (it.next(), it.next(), it.next()) else {
            continue;
        };
        let path = unescape_mount(path);
        let is_root = path == "/";
        let real = REAL.contains(&fs) && !dev.starts_with("/dev/loop");
        if !(real || is_root) || out.iter().any(|m| m.path == path) {
            continue;
        }
        out.push(MountInfo {
            path,
            device: unescape_mount(dev),
            fstype: fs.to_string(),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_filtered_and_full_screen_last() {
        let s = steps_for_monitor((1600, 1000));
        assert_eq!(s.first(), Some(&SizeStep::Size(640, 480)));
        assert_eq!(s.last(), Some(&SizeStep::FullScreen));
        assert!(s.contains(&SizeStep::Size(1600, 900)));
        assert!(!s.contains(&SizeStep::Size(1680, 1050)));
        assert_eq!(steps_for_monitor((100, 100)).len(), 2);
    }

    #[test]
    fn index_round_trip() {
        let s = steps_for_monitor((1920, 1080));
        assert_eq!(
            step_index_for(&s, ScreenMode::Windowed, Some(1024), Some(768)),
            (2, None)
        );
        let full = s.len() - 1;
        assert_eq!(
            step_index_for(&s, ScreenMode::FullScreen, Some(1024), Some(768)).0,
            full
        );
        assert_eq!(step_index_for(&s, ScreenMode::Windowed, None, None).0, full);
        let (i, custom) = step_index_for(&s, ScreenMode::Windowed, Some(1000), Some(700));
        assert_eq!((i, custom), (1, Some((1000, 700))));
        assert_eq!(step_text(s[2]), "1024 by 768 pixels");
        assert_eq!(step_text(SizeStep::FullScreen), "Full Screen");
    }

    #[test]
    fn user_split() {
        assert_eq!(split_user(" CORP\\bob "), ("CORP".into(), "bob".into()));
        assert_eq!(
            split_user("bob@corp.com"),
            (String::new(), "bob@corp.com".into())
        );
        assert_eq!(split_user("bob"), (String::new(), "bob".into()));
        assert_eq!(split_user("\\bob"), (String::new(), "bob".into()));
        assert_eq!(join_user("CORP", "bob"), "CORP\\bob");
        assert_eq!(join_user("", "bob"), "bob");
    }

    #[test]
    fn presets() {
        let m = preset_flags(ConnectionType::Modem);
        assert!(!m.themes && !m.background);
        assert!(preset_flags(ConnectionType::LowSpeedBroadband).themes);
        let w = preset_flags(ConnectionType::Wan);
        assert!(w.background && w.window_drag);
        let sat = preset_flags(ConnectionType::Satellite);
        assert!(sat.composition && !sat.font_smoothing && sat.themes);
        assert_eq!(sat, preset_flags(ConnectionType::HighSpeedBroadband));
        assert!(preset_flags(ConnectionType::Lan).background);
        for i in 0..7 {
            assert_eq!(connection_type_index(connection_type_from_index(i)), i);
        }
    }

    #[test]
    fn keep_or_preserves() {
        use rdspan_core::settings::AuthenticationLevel as A;
        let to = |a: A| match a {
            A::ConnectWithoutWarning => 0,
            A::Warn | A::NoRequirement => 1,
            A::DoNotConnect => 2,
        };
        let from = |i| match i {
            0 => A::ConnectWithoutWarning,
            2 => A::DoNotConnect,
            _ => A::Warn,
        };
        assert_eq!(keep_or(1, A::NoRequirement, to, from), A::NoRequirement);
        assert_eq!(keep_or(2, A::NoRequirement, to, from), A::DoNotConnect);
    }

    #[test]
    fn gateway() {
        use GatewayUsageMethod as G;
        // A default file (profile 0) opens on Auto.
        assert_eq!(gateway_choice(0, G::BypassLocal), GatewayChoice::Auto);
        assert_eq!(
            gateway_choice(1, G::Always),
            GatewayChoice::UseThese {
                bypass_local: false
            }
        );
        assert_eq!(
            gateway_choice(1, G::AutoDetect),
            GatewayChoice::UseThese { bypass_local: true }
        );
        assert_eq!(gateway_choice(1, G::Never), GatewayChoice::DoNotUse);
        assert_eq!(gateway_choice(1, G::BypassLocal), GatewayChoice::DoNotUse);
        assert_eq!(
            gateway_settings(GatewayChoice::Auto, G::BypassLocal),
            (G::BypassLocal, 0)
        );
        assert_eq!(
            gateway_settings(GatewayChoice::DoNotUse, G::Always),
            (G::Never, 1)
        );
        assert_eq!(
            gateway_settings(GatewayChoice::UseThese { bypass_local: true }, G::Never),
            (G::AutoDetect, 1)
        );
    }

    #[test]
    fn address_validation() {
        for ok in [
            "host",
            "host:3390",
            "[::1]",
            "[::1]:3390",
            "fe80::1",
            "10.0.0.1:1",
        ] {
            assert!(validate_address(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "  ",
            "host:",
            "host:abc",
            "host:0",
            "host:70000",
            "[]",
            "[::1",
            ":3389",
            "[::1]x",
            "[::1]:",
        ] {
            assert!(validate_address(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn typed_user_and_identity() {
        let mut s = ConnectionSettings {
            domain: "X".into(),
            username: "bob".into(),
            ..Default::default()
        };
        apply_typed_user(&mut s, "X\\bob");
        assert_eq!((s.domain.as_str(), s.username.as_str()), ("X", "bob"));
        apply_typed_user(&mut s, "alice");
        assert_eq!((s.domain.as_str(), s.username.as_str()), ("X", "alice"));
        apply_typed_user(&mut s, "CORP\\carol");
        assert_eq!(
            (s.domain.as_str(), s.username.as_str()),
            ("", "CORP\\carol")
        );
        assert_eq!(identity(&s), ("CORP".into(), "carol".into()));
        apply_typed_user(&mut s, "d@corp.com");
        assert_eq!(identity(&s), (String::new(), "d@corp.com".into()));
    }

    #[test]
    fn drives() {
        let a = "/a".to_string();
        assert_eq!(drives_from_selection(&[], 2, false), RedirectDrives::None);
        assert_eq!(
            drives_from_selection(&[], 2, true),
            RedirectDrives::DynamicDrives
        );
        assert_eq!(
            drives_from_selection(&[a.clone(), "/b".into()], 2, true),
            RedirectDrives::All
        );
        let l = drives_from_selection(std::slice::from_ref(&a), 2, true);
        assert_eq!(
            l,
            RedirectDrives::List(vec!["/a".into(), DYNAMIC_DRIVES.into()])
        );
        assert_eq!(selection_from_drives(&l), (vec![a.clone()], true, false));
        assert_eq!(
            drives_from_selection(std::slice::from_ref(&a), 2, false),
            RedirectDrives::List(vec![a])
        );
    }

    #[test]
    fn mounts() {
        let t = "proc /proc proc rw 0 0\n/dev/sda1 / ext4 rw 0 0\n/dev/loop3 /snap/x squashfs ro 0 0\n\
                 /dev/sdb1 /mnt/My\\040Disk vfat rw 0 0\ntmpfs /run tmpfs rw 0 0\n";
        let m = parse_mounts(t);
        assert_eq!(m.len(), 2);
        assert_eq!(m[1].path, "/mnt/My Disk");
    }
}
