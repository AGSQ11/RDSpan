//! Platform-neutral device redirection policy shared by the Unix and Windows RDPDR
//! modules: drive naming, the Windows reading of `drivestoredirect`, and which devices a
//! platform cannot redirect (so the UI can say so instead of only logging).
//!
//! Everything here is pure (no filesystem, no Win32) so it compiles and is unit tested on
//! every host. The Windows glue lives in `rdpdr_windows.rs`.

// The `drivestoredirect` planner is only called by the Windows module.
#![cfg_attr(not(windows), allow(dead_code))]

use std::collections::HashSet;

use crate::settings::{ConnectionSettings, RedirectDrives};

/// Longest announced drive name, in characters.
pub(super) const MAX_DRIVE_NAME: usize = 32;

/// Most folder shares (as opposed to drive letters) announced on Windows. Letters are
/// bounded by the alphabet; this mirrors the 16 drive limit of the Linux code.
pub const MAX_FOLDER_DRIVES: usize = 16;

/// Replace characters Windows forbids in names with `_`, cut to [`MAX_DRIVE_NAME`]
/// characters and trim; `None` when nothing is left.
pub(super) fn clean_drive_name(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .take(MAX_DRIVE_NAME)
        .collect();
    let cleaned = cleaned.trim().to_owned();
    (!cleaned.is_empty()).then_some(cleaned)
}

/// The DOS name (`PreferredDosName`, at most 7 characters) the PDU layer derives from a
/// drive name: leading characters that are ASCII alphanumeric, space, `_`, `-` or `.`.
/// Lower-cased for comparison.
pub(super) fn dos_prefix(name: &str) -> String {
    let mut out = String::new();
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, ' ' | '_' | '-' | '.') {
            out.push(ch.to_ascii_lowercase());
        } else {
            break;
        }
        if out.len() == 7 {
            break;
        }
    }
    if out.is_empty() {
        "drive".to_owned()
    } else {
        out
    }
}

/// Make `name` unique against `taken` (lower-cased full names), both as a whole
/// (case-insensitively, like Windows) and on its 7-character DOS prefix, by appending
/// `_2`, `_3`, ... inside the first 7 characters.
pub(super) fn unique_name(name: &str, taken: &HashSet<String>) -> String {
    let taken_dos: HashSet<String> = taken.iter().map(|t| dos_prefix(t)).collect();
    if !taken.contains(&name.to_lowercase()) && !taken_dos.contains(&dos_prefix(name)) {
        return name.to_owned();
    }
    for n in 2u32.. {
        let suffix = format!("_{n}");
        let keep = 7usize.saturating_sub(suffix.len());
        let base: String = name.chars().take(keep).collect();
        let cand = format!("{base}{suffix}");
        if !taken.contains(&cand.to_lowercase()) && !taken_dos.contains(&dos_prefix(&cand)) {
            return cand;
        }
    }
    name.to_owned()
}

// ---------------------------------------------------------------------------------
// drivestoredirect on Windows
// ---------------------------------------------------------------------------------

/// One `;`-separated element of `drivestoredirect`, classified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriveEntry {
    /// `*`: every drive letter, plus drives that appear later.
    All,
    /// The `DynamicDrives` token: drives connected later.
    Dynamic,
    /// A whole drive: `C:`, `C:\` or `c:/`. Uppercase letter.
    Letter(char),
    /// A folder below a drive, normalised to `X:\a\b` (no trailing separator).
    Folder(String),
    /// Not usable on Windows; the text says why.
    Invalid(&'static str),
}

/// Classify one entry of `drivestoredirect` without touching the filesystem.
///
/// mstsc writes `C:\;D:\;` and, for a folder, `C:\Users\me\Docs;`. Accepted: a drive
/// letter with or without `\` (or `/`), a folder path on a drive letter, `*` and
/// `DynamicDrives` (any case). Refused: relative paths, UNC paths (`\\server\share`, the
/// native backend only serves `X:\` volumes), `.` / `..` components, stream or wildcard
/// characters and names ending in a space or dot (Windows would not keep them).
pub fn classify_drive_entry(entry: &str) -> DriveEntry {
    let e = entry.trim();
    if e == "*" {
        return DriveEntry::All;
    }
    if e.eq_ignore_ascii_case("DynamicDrives") {
        return DriveEntry::Dynamic;
    }
    let mut chars = e.chars();
    let (Some(letter), Some(':')) = (chars.next(), chars.next()) else {
        return DriveEntry::Invalid("not a drive letter or an absolute folder path");
    };
    if !letter.is_ascii_alphabetic() {
        return DriveEntry::Invalid("not a drive letter or an absolute folder path");
    }
    let letter = letter.to_ascii_uppercase();
    let rest = chars.as_str();
    if rest.is_empty() {
        return DriveEntry::Letter(letter);
    }
    if !rest.starts_with(['\\', '/']) {
        return DriveEntry::Invalid("drive-relative path (use C:\\folder)");
    }
    let body = rest.replace('/', "\\");
    let body = body.trim_matches('\\');
    if body.is_empty() {
        return DriveEntry::Letter(letter);
    }
    let mut comps = Vec::new();
    for c in body.split('\\') {
        if c.is_empty() {
            return DriveEntry::Invalid("empty path component");
        }
        if c == "." || c == ".." {
            return DriveEntry::Invalid("`.` and `..` components are not allowed");
        }
        if c.chars()
            .any(|ch| ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
        {
            return DriveEntry::Invalid("invalid character in a path component");
        }
        if c.ends_with([' ', '.']) {
            return DriveEntry::Invalid("path component ends in a space or a dot");
        }
        comps.push(c);
    }
    DriveEntry::Folder(format!("{letter}:\\{}", comps.join("\\")))
}

/// A folder share on Windows with its announced name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WinFolder {
    /// `X:\dir\sub`.
    pub path: String,
    /// Unique, sanitised name announced to the server.
    pub name: String,
}

/// What `drivestoredirect` asks for on Windows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowsDrivePlan {
    /// `*`: every drive letter `A:` to `Z:` that is mapped when the connection starts.
    pub all: bool,
    /// Explicit drive letters (uppercase, sorted, unique).
    pub letters: Vec<char>,
    /// Folder shares, at most [`MAX_FOLDER_DRIVES`].
    pub folders: Vec<WinFolder>,
    /// Announce drives that appear during the session (`*` or `DynamicDrives`).
    pub dynamic: bool,
    /// Entries that were refused, with the reason.
    pub rejected: Vec<(String, &'static str)>,
    /// Folder entries dropped because of [`MAX_FOLDER_DRIVES`].
    pub over_limit: usize,
}

impl WindowsDrivePlan {
    /// Nothing to redirect now or later: no channel is needed for drives.
    pub fn is_empty(&self) -> bool {
        !self.all && !self.dynamic && self.letters.is_empty() && self.folders.is_empty()
    }

    /// Whether the drive-letter machinery (`LogicalDriveSelection`) is needed.
    pub fn uses_letters(&self) -> bool {
        self.all || self.dynamic || !self.letters.is_empty()
    }
}

/// Turn the setting into a [`WindowsDrivePlan`] (pure; folder existence is checked later).
pub fn plan_windows_drives(setting: &RedirectDrives) -> WindowsDrivePlan {
    let mut plan = WindowsDrivePlan::default();
    let mut folders: Vec<String> = Vec::new();
    match setting {
        RedirectDrives::None => {}
        RedirectDrives::All => {
            plan.all = true;
            plan.dynamic = true;
        }
        RedirectDrives::DynamicDrives => plan.dynamic = true,
        RedirectDrives::List(list) => {
            for e in list.iter().filter(|e| !e.trim().is_empty()) {
                match classify_drive_entry(e) {
                    DriveEntry::All => {
                        plan.all = true;
                        plan.dynamic = true;
                    }
                    DriveEntry::Dynamic => plan.dynamic = true,
                    DriveEntry::Letter(l) => plan.letters.push(l),
                    DriveEntry::Folder(p) => folders.push(p),
                    DriveEntry::Invalid(why) => plan.rejected.push((e.trim().to_owned(), why)),
                }
            }
        }
    }
    plan.letters.sort_unstable();
    plan.letters.dedup();

    // Drive letters are announced as `C:`; keep folder names clear of them (a folder
    // called `C` would share the DOS name `c`).
    let mut taken: HashSet<String> = ('a'..='z').map(|l| format!("{l}:")).collect();
    let mut seen = HashSet::new();
    for path in folders {
        if !seen.insert(path.to_lowercase()) {
            continue;
        }
        if plan.folders.len() >= MAX_FOLDER_DRIVES {
            plan.over_limit += 1;
            continue;
        }
        let base = path
            .rsplit('\\')
            .next()
            .and_then(clean_drive_name)
            .unwrap_or_else(|| "drive".to_owned());
        let name = unique_name(&base, &taken);
        taken.insert(name.to_lowercase());
        plan.folders.push(WinFolder { path, name });
    }
    plan
}

// ---------------------------------------------------------------------------------
// Devices a platform cannot redirect
// ---------------------------------------------------------------------------------

/// A non-drive device kind that may be unavailable on a platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceKind {
    /// Printers.
    Printers,
    /// Serial ports.
    SerialPorts,
    /// Smart card readers.
    SmartCards,
}

impl DeviceKind {
    /// Lower-case name for log lines and the UI hint.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Printers => "printers",
            Self::SerialPorts => "ports",
            Self::SmartCards => "smart cards",
        }
    }
}

/// Which non-drive device kinds the running platform can redirect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceSupport {
    /// Printers.
    pub printers: bool,
    /// Serial ports.
    pub serial_ports: bool,
    /// Smart card readers.
    pub smart_cards: bool,
}

impl DeviceSupport {
    /// Everything is attempted (Linux and other Unix systems).
    pub const ALL: Self = Self {
        printers: true,
        serial_ports: true,
        smart_cards: true,
    };
    /// Only drives are redirected (the Windows build; upstream supports more, RDSpan has
    /// not wired it up yet).
    pub const DRIVES_ONLY: Self = Self {
        printers: false,
        serial_ports: false,
        smart_cards: false,
    };

    /// Support of the platform this build runs on.
    pub const fn current() -> Self {
        if cfg!(windows) {
            Self::DRIVES_ONLY
        } else {
            Self::ALL
        }
    }

    /// The kinds this value cannot redirect.
    pub fn unsupported(self) -> Vec<DeviceKind> {
        let mut v = Vec::new();
        if !self.printers {
            v.push(DeviceKind::Printers);
        }
        if !self.serial_ports {
            v.push(DeviceKind::SerialPorts);
        }
        if !self.smart_cards {
            v.push(DeviceKind::SmartCards);
        }
        v
    }
}

/// Device kinds the running platform cannot redirect; always empty on Unix. The settings
/// dialog disables the matching controls from this (no `cfg` in the UI crate).
pub fn unsupported_devices() -> Vec<DeviceKind> {
    DeviceSupport::current().unsupported()
}

/// Tooltip for a control that is disabled because of [`unsupported_devices`].
pub const UNSUPPORTED_TOOLTIP: &str = "Not available in the Windows build yet";

/// Names of the unsupported kinds that the settings ask for *explicitly*, meaning
/// requested although the default is off. Printers and smart cards default to on and the
/// UI cannot turn them off while unsupported, so they would warn on every connection; they
/// are left to a debug line.
pub fn explicitly_requested_unsupported(
    s: &ConnectionSettings,
    support: DeviceSupport,
) -> Vec<&'static str> {
    let d = ConnectionSettings::default();
    let mut v = Vec::new();
    for kind in support.unsupported() {
        let (asked, by_default) = match kind {
            DeviceKind::Printers => (s.redirect_printers, d.redirect_printers),
            DeviceKind::SerialPorts => (s.redirect_comports, d.redirect_comports),
            DeviceKind::SmartCards => (s.redirect_smartcards, d.redirect_smartcards),
        };
        if asked && !by_default {
            v.push(kind.name());
        }
    }
    v
}

// ---------------------------------------------------------------------------------
// Deferred completions on Windows
// ---------------------------------------------------------------------------------

/// How often the Windows backend is asked for finished deferred requests (directory
/// change notifications, waiting locks). The upstream backend completes them on worker
/// threads and has no wake-up callback, so they must be collected by polling.
pub const DEFERRED_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(200);

/// Decides whether the polling of one connection goes on. It only holds a weak reference
/// to the connection token, so it neither keeps the backend alive nor needs telling when
/// the connection ends: once the backend (and with it the token) is dropped, the ticker
/// reports stop.
#[derive(Debug, Clone)]
pub struct PollTicker {
    token: std::sync::Weak<()>,
}

impl PollTicker {
    /// Follow the connection that owns `token`.
    pub fn new(token: &std::sync::Arc<()>) -> Self {
        Self {
            token: std::sync::Arc::downgrade(token),
        }
    }

    /// The token to poll with, or `None` when polling ends: the connection is gone or the
    /// last command could not be queued.
    pub fn token(&self, last_send_ok: bool) -> Option<std::sync::Arc<()>> {
        if last_send_ok {
            self.token.upgrade()
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------------------------
// Folder checks on Windows
// ---------------------------------------------------------------------------------

/// The first folder in `ancestors` (the parents of a share root below the drive root,
/// nearest first, each with whether it is a reparse point) that is a reparse point. The
/// upstream backend opens the whole root path without following reparse points, so a share
/// below one (the `OneDrive` folder of Windows 11, a junction, a volume mount folder) can
/// never be accessed and is refused up front.
pub fn reparse_ancestor(ancestors: &[(String, bool)]) -> Option<&str> {
    ancestors
        .iter()
        .find(|(_, reparse)| *reparse)
        .map(|(path, _)| path.as_str())
}

/// A folder that was not redirected, with the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedFolder {
    /// `X:\dir\sub`.
    pub path: String,
    /// Why it was skipped.
    pub why: String,
}

/// Fold the outcome of the folder checks into `plan`: `Some((kept, skipped))` when the
/// checks finished, `None` when they timed out or failed, in which case only the folders
/// are dropped (drive letters, `*` and `DynamicDrives` need no check and stay). Returns
/// everything skipped.
pub fn apply_folder_check(
    plan: &mut WindowsDrivePlan,
    checked: Option<(Vec<WinFolder>, Vec<SkippedFolder>)>,
) -> Vec<SkippedFolder> {
    match checked {
        Some((kept, skipped)) => {
            plan.folders = kept;
            skipped
        }
        None => std::mem::take(&mut plan.folders)
            .into_iter()
            .map(|f| SkippedFolder {
                path: f.path,
                why: "the folder check did not finish in time".to_owned(),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(items: &[&str]) -> RedirectDrives {
        RedirectDrives::List(items.iter().map(|s| (*s).to_owned()).collect())
    }

    #[test]
    fn classify_forms() {
        use DriveEntry::*;
        assert_eq!(classify_drive_entry("*"), All);
        assert_eq!(classify_drive_entry("dynamicdrives"), Dynamic);
        assert_eq!(classify_drive_entry("C:"), Letter('C'));
        assert_eq!(classify_drive_entry("d:\\"), Letter('D'));
        assert_eq!(classify_drive_entry(" E:/ "), Letter('E'));
        assert_eq!(
            classify_drive_entry(r"C:\Users\me\Docs\"),
            Folder(r"C:\Users\me\Docs".into())
        );
        assert_eq!(
            classify_drive_entry("c:/Users/me"),
            Folder(r"C:\Users\me".into())
        );
        for bad in [
            r"\\server\share",
            r"\\?\C:\x",
            "Docs",
            "/home/me",
            "~/x",
            r"C:rel",
            r"C:\a\..\b",
            r"C:\a\.\b",
            r"C:\a\\b",
            r"C:\a:stream",
            r"C:\a*",
            r"C:\a \b",
            r"C:\a.",
            "1:\\",
            "",
        ] {
            assert!(
                matches!(classify_drive_entry(bad), Invalid(_)),
                "{bad:?} must be refused"
            );
        }
    }

    #[test]
    fn plan_none_all_dynamic() {
        assert!(plan_windows_drives(&RedirectDrives::None).is_empty());
        let all = plan_windows_drives(&RedirectDrives::All);
        assert!(all.all && all.dynamic && all.uses_letters() && !all.is_empty());
        let dynamic = plan_windows_drives(&RedirectDrives::DynamicDrives);
        assert!(!dynamic.all && dynamic.dynamic && dynamic.letters.is_empty());
        assert!(!dynamic.is_empty());
    }

    #[test]
    fn plan_list_mixed() {
        let p = plan_windows_drives(&list(&[
            r"E:\",
            "c:",
            "C:\\",
            r"D:\Work\Docs",
            r"d:\work\docs\",
            "DynamicDrives",
            r"\\nas\share",
        ]));
        assert_eq!(p.letters, vec!['C', 'E']);
        assert!(p.dynamic && !p.all);
        assert_eq!(
            p.folders,
            vec![WinFolder {
                path: r"D:\Work\Docs".into(),
                name: "Docs".into()
            }]
        );
        assert_eq!(p.rejected.len(), 1);
        assert_eq!(p.rejected[0].0, r"\\nas\share");
    }

    #[test]
    fn plan_star_in_list_is_all() {
        let p = plan_windows_drives(&list(&["*", r"C:\x"]));
        assert!(p.all && p.dynamic);
        assert_eq!(p.folders.len(), 1);
    }

    #[test]
    fn plan_folder_names_are_unique_and_not_letters() {
        let p = plan_windows_drives(&list(&[
            r"C:\a\Docs",
            r"D:\b\Docs",
            r"E:\C",
            r"E:\Photos & more",
        ]));
        let names: Vec<&str> = p.folders.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names[0], "Docs");
        assert_eq!(names[1], "Docs_2");
        assert_ne!(names[2].to_lowercase(), "c");
        assert!(!names[2].ends_with(':'));
        let mut dos = HashSet::new();
        for n in &names {
            assert!(dos.insert(dos_prefix(n)), "duplicate DOS name for {n}");
        }
    }

    #[test]
    fn plan_folder_cap() {
        let items: Vec<String> = (0..MAX_FOLDER_DRIVES + 3)
            .map(|i| format!(r"C:\dir{i}"))
            .collect();
        let p = plan_windows_drives(&RedirectDrives::List(items));
        assert_eq!(p.folders.len(), MAX_FOLDER_DRIVES);
        assert_eq!(p.over_limit, 3);
    }

    #[test]
    fn plan_only_garbage_is_empty() {
        let p = plan_windows_drives(&list(&["nonsense"]));
        assert!(p.is_empty());
        assert_eq!(p.rejected.len(), 1);
    }

    #[test]
    fn root_folder_names_fall_back() {
        assert_eq!(clean_drive_name("US:B*").as_deref(), Some("US_B_"));
        assert_eq!(clean_drive_name("  "), None);
        assert_eq!(
            clean_drive_name(&"a".repeat(80)).unwrap().chars().count(),
            MAX_DRIVE_NAME
        );
    }

    fn settings(printers: bool, comports: bool, smartcards: bool) -> ConnectionSettings {
        ConnectionSettings {
            redirect_printers: printers,
            redirect_comports: comports,
            redirect_smartcards: smartcards,
            ..ConnectionSettings::default()
        }
    }

    #[test]
    fn unsupported_kinds_follow_support() {
        assert!(DeviceSupport::ALL.unsupported().is_empty());
        assert_eq!(
            DeviceSupport::DRIVES_ONLY.unsupported(),
            vec![
                DeviceKind::Printers,
                DeviceKind::SerialPorts,
                DeviceKind::SmartCards
            ]
        );
        if !cfg!(windows) {
            assert!(unsupported_devices().is_empty());
        }
    }

    #[test]
    fn only_explicit_requests_are_named() {
        // Defaults (printers and smart cards on, ports off) name nothing.
        let d = ConnectionSettings::default();
        assert!(explicitly_requested_unsupported(&d, DeviceSupport::DRIVES_ONLY).is_empty());
        let s = settings(true, true, true);
        assert_eq!(
            explicitly_requested_unsupported(&s, DeviceSupport::DRIVES_ONLY),
            vec!["ports"]
        );
        assert!(explicitly_requested_unsupported(&s, DeviceSupport::ALL).is_empty());
    }

    fn folder(p: &str) -> WinFolder {
        WinFolder {
            path: p.into(),
            name: "x".into(),
        }
    }

    #[test]
    fn ticker_stops_with_the_connection() {
        let token = std::sync::Arc::new(());
        let t = PollTicker::new(&token);
        assert!(
            t.token(true)
                .is_some_and(|l| std::sync::Arc::ptr_eq(&l, &token))
        );
        assert!(t.token(false).is_none(), "a failed send ends polling");
        drop(token);
        assert!(t.token(true).is_none(), "a dropped connection ends polling");
        // A later connection has a different token and does not revive the old ticker.
        let next = std::sync::Arc::new(());
        assert!(t.token(true).is_none() && PollTicker::new(&next).token(true).is_some());
    }

    #[test]
    fn ticker_ends_when_only_weak_references_remain() {
        // The hot-plug callback holds a weak token: it must not keep the poller alive.
        let token = std::sync::Arc::new(());
        let callback_side = std::sync::Arc::downgrade(&token);
        let t = PollTicker::new(&token);
        drop(token);
        assert!(callback_side.upgrade().is_none());
        assert!(t.token(true).is_none());
    }

    #[test]
    fn reparse_ancestor_picks_the_nearest_reparse_point() {
        let a = |p: &str, r: bool| (p.to_owned(), r);
        assert_eq!(reparse_ancestor(&[]), None);
        assert_eq!(
            reparse_ancestor(&[a(r"C:\Users\u\OneDrive", false), a(r"C:\Users\u", false)]),
            None
        );
        assert_eq!(
            reparse_ancestor(&[
                a(r"C:\Users\u\OneDrive", true),
                a(r"C:\Users\u", false),
                a(r"C:\Users", true),
            ]),
            Some(r"C:\Users\u\OneDrive")
        );
    }

    #[test]
    fn folder_check_timeout_keeps_letters() {
        let mut p = plan_windows_drives(&list(&["C:", r"D:\a", r"D:\b", "DynamicDrives"]));
        let skipped = apply_folder_check(&mut p, None);
        assert_eq!(skipped.len(), 2);
        assert!(p.folders.is_empty());
        assert_eq!(p.letters, vec!['C']);
        assert!(p.dynamic && p.uses_letters() && !p.is_empty());
    }

    #[test]
    fn folder_check_result_replaces_folders() {
        let mut p = plan_windows_drives(&list(&[r"D:\a", r"D:\b"]));
        let skip = SkippedFolder {
            path: r"D:\b".into(),
            why: "reparse".into(),
        };
        let skipped = apply_folder_check(&mut p, Some((vec![folder(r"D:\a")], vec![skip.clone()])));
        assert_eq!(skipped, vec![skip]);
        assert_eq!(p.folders, vec![folder(r"D:\a")]);
    }
}
