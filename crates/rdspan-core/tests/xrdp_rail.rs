//! RemoteApp (RAIL) against the local xrdp server.
//!
//! Gated twice: `RDSPAN_TEST_XRDP=1` (like the other xrdp tests) and
//! `RDSPAN_TEST_XRDP_RAIL=1`. xrdp 0.9.24 only completes the RAIL handshake when its channel
//! server can become the window manager of the session; the stock test session runs openbox
//! ("rail_init: another window manager is running" in the chansrv log), in which case the
//! server never sends a handshake and this test fails by design. Use a window-manager-free
//! session (`~/.xsession` without a WM) for the test user.

#![cfg(unix)]

mod common;

use std::time::Duration;

use rdspan_core::engine::rail::RailEvent;
use rdspan_core::engine::{self, EngineCommand, EngineEvent};
use rdspan_core::settings::{AuthenticationLevel, ConnectionSettings, Credentials};

#[tokio::test]
async fn remote_app_window_created() {
    let Some(_g) = common::xrdp_guard() else {
        return;
    };
    if std::env::var("RDSPAN_TEST_XRDP_RAIL").as_deref() != Ok("1") {
        eprintln!("skipped (set RDSPAN_TEST_XRDP_RAIL=1; needs a WM-free xrdp session)");
        return;
    }
    let settings = ConnectionSettings {
        full_address: "127.0.0.1".into(),
        desktop_width: Some(1024),
        desktop_height: Some(768),
        authentication_level: AuthenticationLevel::ConnectWithoutWarning,
        remote_application_mode: true,
        remote_application_program: "xterm".into(),
        remote_application_name: "xterm".into(),
        ..ConnectionSettings::default()
    };
    let creds = Credentials {
        username: std::env::var("RDSPAN_RAIL_USER").unwrap_or_else(|_| "rdptest".into()),
        domain: String::new(),
        password: Some(
            std::env::var("RDSPAN_RAIL_PASSWORD").unwrap_or_else(|_| "RdpTest123!".into()),
        ),
        smartcard_pin: None,
    };
    let mut h = engine::spawn(settings, Some(creds));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut seen = Vec::new();
    let found = loop {
        let Ok(ev) = tokio::time::timeout_at(deadline, h.events.recv()).await else {
            break None;
        };
        match ev {
            None => break None,
            Some(EngineEvent::TrustRequest { request_id, .. }) => {
                let _ = h.commands.send(EngineCommand::TrustDecision {
                    request_id,
                    accept: true,
                    remember: false,
                });
            }
            Some(EngineEvent::Rail(RailEvent::WindowCreated(w))) => break Some(w),
            Some(EngineEvent::Disconnected(r)) => panic!("disconnected: {r}"),
            Some(EngineEvent::Frame(_) | EngineEvent::Pointer(_)) => {}
            Some(other) => seen.push(format!("{other:?}")),
        }
    };
    let _ = h.commands.send(EngineCommand::Disconnect);
    let w = found.unwrap_or_else(|| panic!("no WindowCreated within 20 s; saw {seen:?}"));
    eprintln!("window created: {w:?}");
    assert!(!w.rect.is_empty());
}
