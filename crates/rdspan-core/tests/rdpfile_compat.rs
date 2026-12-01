//! Compatibility corpus for `.rdp` files as written by mstsc, AVD/RDWeb, old
//! Windows versions and hand editing. Fixtures live in `tests/data/rdp`.
//! Fixtures marked ASSUMED were reconstructed from memory, not captured from a
//! real Windows machine.

use std::path::PathBuf;

use rdspan_core::rdpfile::{
    load_rdp, parse_rdp, parse_rdp_report, parse_rdp_strict, save_rdp, to_rdp_string,
};
use rdspan_core::settings::{AudioMode, ConnectionSettings, RedirectDrives, ScreenMode};

fn fixture(name: &str) -> ConnectionSettings {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data/rdp")
        .join(name);
    load_rdp(&p).unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn extra_str(s: &ConnectionSettings, k: &str) -> Option<String> {
    s.extra.get::<&str>(k).map(str::to_owned)
}

/// Writing then reading must reproduce the settings exactly, and a second write
/// must be byte-identical (idempotent).
fn assert_round_trips(s: &ConnectionSettings) {
    let out = to_rdp_string(s);
    let back = parse_rdp(&out).unwrap();
    assert_eq!(&back, s, "round trip changed settings:\n{out}");
    assert_eq!(to_rdp_string(&back), out, "second write differs");
}

#[test]
fn default_win11() {
    let s = fixture("01_default_win11.rdp"); // ASSUMED content
    assert_eq!(s.screen_mode, ScreenMode::FullScreen);
    assert_eq!(s.desktop_width, Some(800));
    assert_round_trips(&s);
}

#[test]
fn mstsc_saveas() {
    let s = fixture("02_mstsc_saveas.rdp");
    // The reader splits an embedded port into `server_port`.
    assert_eq!(s.full_address, "fileserver.corp.example.com");
    assert_eq!(s.port(), 3390);
    assert_eq!(s.username, "CORP\\jsmith");
    assert_eq!(
        s.drives_to_redirect,
        RedirectDrives::parse("C:\\;E:\\;DynamicDrives")
    );
    assert_eq!(
        extra_str(&s, "Custom Vendor Key").as_deref(),
        Some("some value: with colon")
    );
    assert!(to_rdp_string(&s).contains("fileserver.corp.example.com:3390\r\n"));
    assert_round_trips(&s);
}

#[test]
fn avd_download_signature_dropped() {
    let s = fixture("03_avd_download.rdp");
    assert!(s.remote_application_mode);
    assert_eq!(s.alternate_shell, "rdpinit.exe");
    assert_eq!(
        extra_str(&s, "Support Url").as_deref(),
        Some("https://support.contoso.com/help?x=1&y=2")
    );
    let out = to_rdp_string(&s);
    assert!(!out.contains("signature") && !out.contains("signscope"));
    // The stale signature is intentionally not written, so compare from the
    // written form onwards.
    let back = parse_rdp(&out).unwrap();
    assert_eq!(to_rdp_string(&back), out);
    assert_eq!(back.alternate_shell, s.alternate_shell);
}

#[test]
fn win7_ansi_binary_password_ignored() {
    let s = fixture("04_win7_ansi.rdp");
    assert_eq!(s.username, "Jos\u{e9} M\u{fc}ller");
    assert_eq!(s.domain, "S\u{dc}D");
    assert!(!to_rdp_string(&s).to_ascii_lowercase().contains("password"));
    assert_round_trips(&s);
}

#[test]
fn linux_handwritten() {
    let text = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/rdp/05_linux_handwritten.rdp"),
    )
    .unwrap();
    let (s, bad) = parse_rdp_report(&text);
    assert_eq!(s.full_address, "build-host.example.org");
    assert_eq!(s.screen_mode, ScreenMode::Windowed);
    assert_eq!(s.audio_mode, AudioMode::DoNotPlay);
    assert!(s.use_multimon);
    assert!(!s.redirect_printers);
    assert!(!bad.is_empty(), "garbage lines should be reported");
    assert!(parse_rdp_strict(&text).is_err());
    assert_eq!(
        extra_str(&s, "unknown thing").as_deref(),
        Some("  padded value  ")
    );
    assert_round_trips(&s);
}

#[test]
fn huge_value_and_overflow() {
    let s = fixture("06a_huge_value.rdp");
    assert!(s.load_balance_info.len() > 10_000);
    assert_round_trips(&s);
    let o = fixture("06b_int_overflow.rdp");
    assert_eq!(o.desktop_width, None);
    assert_eq!(o.server_port, 3389);
    assert_round_trips(&o);
}

#[test]
fn encodings_agree() {
    let a = fixture("07a_utf16be_bom.rdp");
    let b = fixture("07b_utf8_bom.rdp");
    let c = fixture("07c_utf16le_nobom.rdp");
    assert_eq!(a.full_address, "h\u{e4}us.example.com");
    assert_eq!(a.port(), 4000);
    assert_eq!(a.username, "Ren\u{e9}e");
    assert_eq!(a, b);
    assert_eq!(a, c);
}

// ---- Suspected bugs (each was proved failing before its fix) ----

#[test]
fn bug1_cr_only_and_crcrlf_line_endings() {
    for name in ["08a_cr_only.rdp", "08b_crcrlf.rdp"] {
        let s = fixture(name);
        assert_eq!(s.full_address, "mac.example.com", "{name}");
        assert_eq!(s.username, "classic", "{name}");
        assert_eq!(s.alternate_shell, "cmd.exe", "{name}");
        assert_eq!(s.screen_mode, ScreenMode::Windowed, "{name}");
        assert!(s.use_multimon, "{name}");
        assert_eq!(s.audio_mode, AudioMode::DoNotPlay, "{name}");
    }
}

#[test]
fn bug2_bare_ipv6_with_port_is_bracketed() {
    let s = ConnectionSettings {
        full_address: "2001:db8::1".into(),
        server_port: 3390,
        ..Default::default()
    };
    let out = to_rdp_string(&s);
    assert!(
        out.contains("full address:s:[2001:db8::1]:3390\r\n"),
        "{out}"
    );
    let back = parse_rdp(&out).unwrap();
    assert_eq!(back.port(), 3390);
}

#[test]
fn bug3_write_dedupes_keys_case_insensitively() {
    let mut s = ConnectionSettings {
        username: "real".into(),
        ..Default::default()
    };
    s.extra.insert("Username".to_owned(), "dup");
    s.extra.insert("Foo".to_owned(), "a");
    s.extra.insert("foo".to_owned(), "b");
    let out = to_rdp_string(&s);
    let mut seen = std::collections::HashSet::new();
    for line in out.lines() {
        let key = line.split(':').next().unwrap().to_ascii_lowercase();
        assert!(seen.insert(key.clone()), "duplicate key {key} in:\n{out}");
    }
    assert!(out.contains("username:s:real"));
}

#[test]
fn bug4_mixed_case_duplicates_resolve_deterministically() {
    // 05 has Username:alice / username:bob / username:carol. mstsc applies the
    // last one; so must we, regardless of hash order.
    let s = fixture("05_linux_handwritten.rdp");
    assert_eq!(s.username, "carol");
    let t = parse_rdp("Foo:s:1\nfoo:s:2\nFOO:s:3\n").unwrap();
    assert_eq!(t.extra.iter().count(), 1);
    // Unknown keys keep the spelling of their first occurrence.
    assert_eq!(t.extra.get::<&str>("Foo"), Some("3"));
}

#[test]
fn save_rdp_file_round_trip() {
    let s = fixture("02_mstsc_saveas.rdp");
    let dir = std::env::temp_dir().join(format!("rdpcompat-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("out.rdp");
    save_rdp(&s, &p).unwrap();
    assert_eq!(&std::fs::read(&p).unwrap()[..2], &[0xFF, 0xFE]);
    assert_eq!(load_rdp(&p).unwrap(), s);
    std::fs::remove_dir_all(&dir).ok();
}
