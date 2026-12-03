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
/// (case-insensitively, like Windows) and on its 7-character DOS prefix.
///
/// First `_2`, `_3`, ... is appended inside the first 7 characters, which works for names
/// whose DOS prefix reaches the suffix. When the DOS prefix stops earlier (`Q&A`, a name
/// starting with a non-ASCII character) no suffix can help, so a counter is put in front
/// instead (`2_Q&A`): its DOS prefix is `2_...` and differs for every counter. Both loops
/// are bounded by the number of taken names, so this always terminates.
pub(super) fn unique_name(name: &str, taken: &HashSet<String>) -> String {
    let taken_dos: HashSet<String> = taken.iter().map(|t| dos_prefix(t)).collect();
    let free = |cand: &str| {
        !taken.contains(&cand.to_lowercase()) && !taken_dos.contains(&dos_prefix(cand))
    };
    if free(name) {
        return name.to_owned();
    }
    // Every taken entry can block one counter by full name and one by DOS name.
    let tries = 2 * taken.len() as u32 + 3;
    let suffixed = (2..=tries + 1).find_map(|n| {
        let suffix = format!("_{n}");
        let keep = 7usize.saturating_sub(suffix.len());
        let base: String = name.chars().take(keep).collect();
        let cand = format!("{base}{suffix}");
        free(&cand).then_some(cand)
    });
    suffixed
        .or_else(|| {
            (2..=tries + 1).find_map(|n| {
                let cand: String = format!("{n}_{name}").chars().take(MAX_DRIVE_NAME).collect();
                free(&cand).then_some(cand)
            })
        })
        .unwrap_or_else(|| name.to_owned())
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
    // Exactly one separator follows the colon (`rest` starts with one); at most one may
    // end the path. Empty components are refused wherever they occur.
    let body = rest.replace('/', "\\");
    let body = &body[1..];
    if body.is_empty() {
        return DriveEntry::Letter(letter);
    }
    let body = body.strip_suffix('\\').unwrap_or(body);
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

/// Drive letter device ids (1 to 26) in `current` that a backend built with the ids in
/// `built` has not announced. A hot-plug command that reaches the session loop before the
/// RDPDR channel is attached to the active stage is dropped, so after the logon the
/// connection announces what is selected and mapped now but was not part of the initial
/// announcement. Announcing an id that is already live is a no-op upstream. Sorted, unique.
pub fn unannounced_drive_ids(current: &[u32], built: &[u32]) -> Vec<u32> {
    let mut ids: Vec<u32> = current
        .iter()
        .copied()
        .filter(|id| (1..=26).contains(id) && !built.contains(id))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Drive letter device ids (1 to 26) that a backend built with the ids in `built` announced
/// and that are not in `current` (selected and mapped) any more. The watcher's removal
/// command is dropped like its arrivals when it reaches the loop before the logon, so the
/// catch-up removes these. Sorted, unique.
pub fn vanished_drive_ids(current: &[u32], built: &[u32]) -> Vec<u32> {
    let mut ids: Vec<u32> = built
        .iter()
        .copied()
        .filter(|id| (1..=26).contains(id) && !current.contains(id))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Merge the results of several independent per-drive RDPDR calls made in one command: the
/// messages of the drives that succeeded (in order) and `(id, error text)` for the others.
/// One failing drive must not discard the messages of the others, because the upstream calls
/// have already registered those drives and re-announcing a live id is a no-op.
pub fn merge_drive_results<M, E: std::fmt::Display>(
    results: impl IntoIterator<Item = (u32, Result<Vec<M>, E>)>,
) -> (Vec<M>, Vec<(u32, String)>) {
    let mut msgs = Vec::new();
    let mut failed = Vec::new();
    for (id, r) in results {
        match r {
            Ok(m) => msgs.extend(m),
            Err(e) => failed.push((id, e.to_string())),
        }
    }
    (msgs, failed)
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
    fn unannounced_ids_are_those_selected_now_but_not_built() {
        assert_eq!(unannounced_drive_ids(&[], &[]), Vec::<u32>::new());
        // Built with C: and D:, E: arrived during the handshake.
        assert_eq!(unannounced_drive_ids(&[3, 4, 5], &[3, 4]), vec![5]);
        // Nothing new: nothing to announce.
        assert!(unannounced_drive_ids(&[3, 4], &[3, 4]).is_empty());
        // A drive removed again is not in `current` and is not announced.
        assert!(unannounced_drive_ids(&[3], &[3, 4]).is_empty());
        // Folder ids (27 and up) and 0 are never letters; duplicates collapse; sorted.
        assert_eq!(unannounced_drive_ids(&[27, 0, 6, 5, 6], &[]), vec![5, 6]);
    }

    #[test]
    fn vanished_ids_are_built_letters_not_current() {
        assert!(vanished_drive_ids(&[], &[]).is_empty());
        // Built with C: and E:, E: was ejected during the handshake.
        assert_eq!(vanished_drive_ids(&[3], &[3, 5]), vec![5]);
        assert!(vanished_drive_ids(&[3, 5], &[3, 5]).is_empty());
        // A drive that arrived is not vanished.
        assert!(vanished_drive_ids(&[3, 5], &[3]).is_empty());
        // Folder ids and 0 are never removed here; sorted, unique.
        assert_eq!(vanished_drive_ids(&[], &[28, 0, 6, 5, 6]), vec![5, 6]);
    }

    #[test]
    fn merge_keeps_messages_of_drives_that_succeeded() {
        let (m, f) = merge_drive_results(vec![
            (5, Ok(vec!["e"])),
            (6, Err("unmapped")),
            (7, Ok(vec!["g1", "g2"])),
        ]);
        assert_eq!(m, vec!["e", "g1", "g2"]);
        assert_eq!(f, vec![(6, "unmapped".to_owned())]);
        let (m, f) = merge_drive_results(Vec::<(u32, Result<Vec<u8>, String>)>::new());
        assert!(m.is_empty() && f.is_empty());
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

    /// Run `f` on a thread and fail instead of hanging when it does not finish.
    fn within<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("did not terminate within 5 s")
    }

    fn assert_unique(names: &[String]) {
        let mut full = HashSet::new();
        let mut dos = HashSet::new();
        for n in names {
            assert!(full.insert(n.to_lowercase()), "duplicate name {n}");
            assert!(dos.insert(dos_prefix(n)), "duplicate DOS name for {n}");
            assert!(n.chars().count() <= MAX_DRIVE_NAME, "{n} too long");
        }
    }

    fn plan_names(paths: &[&str]) -> Vec<String> {
        let items: Vec<String> = paths.iter().map(|s| (*s).to_owned()).collect();
        within(move || {
            plan_windows_drives(&RedirectDrives::List(items))
                .folders
                .into_iter()
                .map(|f| f.name)
                .collect()
        })
    }

    #[test]
    fn symbol_and_non_ascii_folders_terminate() {
        // `Q&A` has the DOS name `q`, which the seeded `q:` already holds.
        let n = plan_names(&[r"D:\Q&A"]);
        assert_eq!(n.len(), 1);
        assert_unique(&n);
        for p in [r"C:\Übungen", r"C:\(archive)"] {
            let n = plan_names(&[p]);
            assert_eq!(n.len(), 1);
            assert_unique(&n);
        }
    }

    #[test]
    fn several_non_ascii_folders_in_one_plan() {
        let n = plan_names(&[
            r"C:\Übungen",
            r"C:\Ärzte",
            r"D:\Öl",
            r"D:\日本語",
            r"E:\Übungen",
        ]);
        assert_eq!(n.len(), 5);
        assert_unique(&n);
        assert_eq!(n[0], "Übungen", "the first name is unchanged");
    }

    #[test]
    fn sixteen_colliding_folders() {
        let items: Vec<String> = (0..MAX_FOLDER_DRIVES + 2)
            .map(|i| format!(r"C:\d{i}\Q&A"))
            .collect();
        let n: Vec<String> = within(move || {
            let p = plan_windows_drives(&RedirectDrives::List(items));
            assert_eq!(p.over_limit, 2);
            p.folders.into_iter().map(|f| f.name).collect()
        });
        assert_eq!(n.len(), MAX_FOLDER_DRIVES);
        assert_unique(&n);
    }

    #[test]
    fn symbols_only_folders() {
        let n = plan_names(&[r"C:\&&&", r"C:\a\###", r"C:\b\(((", r"C:\c\&&&"]);
        assert_eq!(n.len(), 4);
        assert_unique(&n);
    }

    #[test]
    fn unique_name_always_terminates() {
        // Pre-fill with names whose DOS prefix cannot be changed by a suffix.
        let taken: HashSet<String> = ["drive", "q", "übungen"].map(str::to_owned).into();
        for name in ["Q&A", "Übungen", "(archive)", "&&&"] {
            let u = within({
                let taken = taken.clone();
                move || unique_name(name, &taken)
            });
            assert!(!taken.contains(&u.to_lowercase()), "{u}");
            assert!(
                !taken.iter().any(|t| dos_prefix(t) == dos_prefix(&u)),
                "{u}"
            );
            assert!(u.contains(name), "{u} lost the folder name {name}");
        }
        // Names that work today keep their form.
        let taken: HashSet<String> = ["docs".to_owned()].into();
        assert_eq!(unique_name("Docs", &taken), "Docs_2");
        assert_eq!(unique_name("Fresh", &taken), "Fresh");
    }

    #[test]
    fn classify_separator_positions() {
        use DriveEntry::*;
        // One separator after the colon is required; one trailing separator is fine.
        assert_eq!(
            classify_drive_entry(r"C:\Users\me"),
            Folder(r"C:\Users\me".into())
        );
        assert_eq!(
            classify_drive_entry(r"C:\Users\me\"),
            Folder(r"C:\Users\me".into())
        );
        assert_eq!(classify_drive_entry(r"C:\"), Letter('C'));
        for bad in [
            r"C:\\Users\me",  // doubled leading separator
            r"C:\Users\\me",  // doubled inner separator
            r"C:\Users\me\\", // doubled trailing separator
            r"C:\\",          // only separators
            "C://Users/me",
            "C:/Users//me",
            "C:/Users/me//",
        ] {
            assert!(matches!(classify_drive_entry(bad), Invalid(_)), "{bad:?}");
        }
    }
}
