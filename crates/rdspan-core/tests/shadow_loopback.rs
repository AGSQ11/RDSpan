//! Loopback tests against the FreeRDP shadow server (`/home/user/testinfra/start-shadow.sh`,
//! 127.0.0.1:3390, NLA only, user `shadowtest`). This is the first real CredSSP and EGFX
//! peer of the engine. Runs only with `RDSPAN_TEST_SHADOW=1`; otherwise every test prints
//! "skipped" and passes. Tests serialize through `common::shadow_guard()` (same lock as
//! the xrdp tests); run with `--test-threads=1` (the tests set process environment).
//!
//! Which protocol/codec ran is asserted from the engine and IronRDP logs, captured by a
//! global tracing subscriber into [`LOG`].

#![cfg(unix)]

mod common;

use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use rdspan_core::engine::{self, DisconnectReason, EngineCommand, EngineEvent, EngineHandle};
use rdspan_core::settings::{AuthenticationLevel, ColorDepth, ConnectionSettings, Credentials};

const PASSWORD: &str = "ShadowTest123!";

static LOG: Mutex<String> = Mutex::new(String::new());

struct Capture;

impl Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = std::io::stderr().write_all(buf);
        LOG.lock().unwrap().push_str(&String::from_utf8_lossy(buf));
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn init_tracing() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| {
            "rdspan_core=debug,ironrdp_connector=debug,ironrdp_egfx=debug,ironrdp_session=debug"
                .into()
        });
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
            .with_ansi(false)
            .with_writer(|| Capture)
            .try_init();
    });
    LOG.lock().unwrap().clear();
}

fn log() -> String {
    LOG.lock().unwrap().clone()
}

fn set_egfx(on: bool) {
    // SAFETY: tests run with --test-threads=1 and no engine is alive while this is set.
    unsafe {
        if on {
            std::env::remove_var("RDSPAN_EGFX");
        } else {
            std::env::set_var("RDSPAN_EGFX", "0");
        }
    }
}

fn settings(address: &str) -> ConnectionSettings {
    ConnectionSettings {
        full_address: address.into(),
        desktop_width: Some(1024),
        desktop_height: Some(768),
        session_bpp: ColorDepth::Bpp32,
        authentication_level: AuthenticationLevel::ConnectWithoutWarning,
        enable_credssp_support: true,
        negotiate_security_layer: false, // strict: HYBRID only
        ..ConnectionSettings::default()
    }
}

fn creds(password: &str) -> Credentials {
    Credentials {
        username: "shadowtest".into(),
        domain: String::new(),
        password: Some(password.into()),
        smartcard_pin: None,
    }
}

async fn wait_for<T>(
    h: &mut EngineHandle,
    timeout: Duration,
    mut f: impl FnMut(&EngineEvent) -> Option<T>,
) -> Result<T, String> {
    let deadline = Instant::now() + timeout;
    let mut seen = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, h.events.recv()).await {
            Err(_) => return Err(format!("timeout; saw {seen:?}")),
            Ok(None) => return Err(format!("channel closed; saw {seen:?}")),
            Ok(Some(ev)) => {
                if let EngineEvent::TrustRequest { request_id, .. } = &ev {
                    eprintln!("trust request ({ev:?}); accepting");
                    let _ = h.commands.send(EngineCommand::TrustDecision {
                        request_id: *request_id,
                        accept: true,
                        remember: false,
                    });
                    continue;
                }
                if let Some(t) = f(&ev) {
                    return Ok(t);
                }
                if !matches!(ev, EngineEvent::Frame(_) | EngineEvent::Pointer(_)) {
                    seen.push(format!("{ev:?}"));
                }
            }
        }
    }
}

async fn connect_and_paint(s: ConnectionSettings, pw: &str) -> EngineHandle {
    let mut h = engine::spawn(s, Some(creds(pw)));
    wait_for(&mut h, Duration::from_secs(20), |e| match e {
        EngineEvent::Connected { width, height, .. } => Some((*width, *height)),
        EngineEvent::Disconnected(r) => panic!("disconnected while connecting: {r}"),
        _ => None,
    })
    .await
    .expect("Connected within 20 s");
    let t0 = Instant::now();
    wait_for(&mut h, Duration::from_secs(15), |e| match e {
        EngineEvent::Frame(f) if f.pixels.iter().any(|b| *b != 0) => {
            eprintln!("first non-zero frame {f:?} after {:?}", t0.elapsed());
            Some(())
        }
        EngineEvent::Disconnected(r) => panic!("disconnected before first frame: {r}"),
        _ => None,
    })
    .await
    .expect("a non-zero Frame within 15 s");
    h
}

async fn disconnect(mut h: EngineHandle) {
    h.commands.send(EngineCommand::Disconnect).unwrap();
    let r = wait_for(&mut h, Duration::from_secs(5), |e| match e {
        EngineEvent::Disconnected(r) => Some(r.clone()),
        _ => None,
    })
    .await
    .expect("Disconnected within 5 s");
    assert_eq!(r, DisconnectReason::UserInitiated);
}

/// Count frames received during `d`.
async fn count_frames(h: &mut EngineHandle, d: Duration) -> usize {
    let mut n = 0;
    let _ = wait_for(h, d, |e| {
        if matches!(e, EngineEvent::Frame(_)) {
            n += 1;
        }
        None::<()>
    })
    .await;
    n
}

#[tokio::test]
async fn nla_strict_credssp_connects() {
    let Some(_g) = common::shadow_guard() else {
        return;
    };
    init_tracing();
    set_egfx(true);
    let h = connect_and_paint(settings("127.0.0.1:3390"), PASSWORD).await;
    let l = log();
    assert!(
        l.contains("selected_protocol=SecurityProtocol(HYBRID"),
        "server must select HYBRID(_EX)"
    );
    assert!(l.contains("Begin NLA using CredSSP"), "CredSSP phase ran");
    assert!(!l.contains("CredSSP is disabled"));
    disconnect(h).await;
}

#[tokio::test]
async fn nla_wrong_password_is_auth_failure() {
    let Some(_g) = common::shadow_guard() else {
        return;
    };
    init_tracing();
    set_egfx(true);
    let mut h = engine::spawn(settings("127.0.0.1:3390"), Some(creds("wrong-password")));
    let t0 = Instant::now();
    let reason = wait_for(&mut h, Duration::from_secs(20), |e| match e {
        EngineEvent::Disconnected(r) => Some(r.clone()),
        EngineEvent::Reconnecting { .. } => panic!("must not retry a rejected logon"),
        EngineEvent::Connected { .. } => panic!("connected with a wrong password"),
        _ => None,
    })
    .await
    .expect("a Disconnected event, not a hang");
    eprintln!("wrong password -> {reason:?} after {:?}", t0.elapsed());
    assert!(
        matches!(reason, DisconnectReason::AuthenticationFailed(_)),
        "{reason:?}"
    );
    assert!(log().contains("Begin NLA using CredSSP"));
}

#[tokio::test]
async fn egfx_delivers_frames() {
    let Some(_g) = common::shadow_guard() else {
        return;
    };
    init_tracing();
    set_egfx(true);
    let mut h = connect_and_paint(settings("127.0.0.1:3390"), PASSWORD).await;
    // Poke the desktop so the server sends updates after the first full frame.
    h.commands
        .send(EngineCommand::MouseMove { x: 300, y: 200 })
        .unwrap();
    let n = count_frames(&mut h, Duration::from_secs(2)).await;
    let l = log();
    eprintln!("EGFX run: {n} frames in 2 s after the first");
    assert!(
        l.contains("EGFX capabilities confirmed"),
        "EGFX must be negotiated"
    );
    assert!(l.contains("Surface created"), "EGFX surface created");
    assert!(
        !l.contains("EGFX frame decode failed") && !l.contains("Failed to"),
        "no decode failures"
    );
    for line in l.lines().filter(|l| {
        l.contains("EGFX capabilities confirmed")
            || l.contains("Graphics reset")
            || l.contains("Surface created")
            || l.contains("Surface mapped")
            || l.contains("H.264")
    }) {
        eprintln!("  codec-path: {line}");
    }
    disconnect(h).await;
}

#[tokio::test]
async fn classic_bitmap_without_egfx() {
    let Some(_g) = common::shadow_guard() else {
        return;
    };
    init_tracing();
    set_egfx(false);
    let h = connect_and_paint(settings("127.0.0.1:3390"), PASSWORD).await;
    let l = log();
    set_egfx(true);
    assert!(
        !l.contains("EGFX capabilities confirmed") && !l.contains("Surface created"),
        "RDSPAN_EGFX=0 must not negotiate EGFX"
    );
    disconnect(h).await;
}

#[tokio::test]
async fn resize_over_display_control() {
    let Some(_g) = common::shadow_guard() else {
        return;
    };
    init_tracing();
    set_egfx(true);
    let mut h = connect_and_paint(settings("127.0.0.1:3390"), PASSWORD).await;
    h.commands
        .send(EngineCommand::Resize {
            width: 800,
            height: 600,
            scale_percent: 100,
            physical_mm: None,
        })
        .unwrap();
    let r = wait_for(&mut h, Duration::from_secs(10), |e| match e {
        EngineEvent::DesktopResized { width, height } => Some((*width, *height)),
        EngineEvent::Disconnected(r) => panic!("disconnected during resize: {r}"),
        _ => None,
    })
    .await;
    eprintln!("resize result: {r:?}");
    let l = log();
    for line in l.lines().filter(|l| {
        l.contains("sending resize")
            || l.contains("display control")
            || l.contains("Graphics reset")
    }) {
        eprintln!("  resize-path: {line}");
    }
    let (w, hh) = r.expect("DesktopResized after the display control request");
    assert!(w > 0 && hh > 0);
    // The desktop keeps painting after the resize.
    let n = count_frames(&mut h, Duration::from_secs(2)).await;
    eprintln!("{n} frames after resize");
    disconnect(h).await;
}

/// H.264: only meaningful with `--features h264-bundled` (decoder present) and a server
/// that offers AVC. The distro FreeRDP 3.32 shadow is built WITH_GFX_H264=OFF, so this
/// asserts the negotiation outcome and reports; frames must flow either way.
#[tokio::test]
async fn h264_negotiation_outcome() {
    let Some(_g) = common::shadow_guard() else {
        return;
    };
    init_tracing();
    set_egfx(true);
    let h = connect_and_paint(settings("127.0.0.1:3390"), PASSWORD).await;
    let l = log();
    let decoder = l.contains("H.264 decoder active");
    let avc = l.contains("avc420=true") || l.contains("avc444=true");
    eprintln!("H.264 decoder in client: {decoder}; server confirmed AVC: {avc}");
    if avc {
        assert!(
            decoder,
            "server chose AVC although no decoder was advertised"
        );
    } else {
        eprintln!(
            "server offers no H.264 (FreeRDP shadow built without it): AVC path not exercised"
        );
    }
    disconnect(h).await;
}

/// TCP proxy to the shadow server whose connections can be cut from the test.
struct Proxy {
    port: u16,
    conns: std::sync::Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
}

impl Proxy {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let conns = std::sync::Arc::new(Mutex::new(Vec::new()));
        let c2 = conns.clone();
        tokio::spawn(async move {
            while let Ok((mut down, _)) = listener.accept().await {
                let h = tokio::spawn(async move {
                    if let Ok(mut up) = tokio::net::TcpStream::connect("127.0.0.1:3390").await {
                        let _ = tokio::io::copy_bidirectional(&mut down, &mut up).await;
                    }
                });
                c2.lock().unwrap().push(h);
            }
        });
        Self { port, conns }
    }

    fn cut(&self) {
        for h in self.conns.lock().unwrap().drain(..) {
            h.abort();
        }
    }
}

#[tokio::test]
async fn auto_reconnect_cookie() {
    let Some(_g) = common::shadow_guard() else {
        return;
    };
    init_tracing();
    set_egfx(true);
    let proxy = Proxy::start().await;
    let mut h = connect_and_paint(settings(&format!("127.0.0.1:{}", proxy.port)), PASSWORD).await;
    let got_cookie = log().contains("auto-reconnect cookie updated");
    eprintln!("server sent an auto-reconnect cookie: {got_cookie}");
    proxy.cut();
    let (attempt, max) = wait_for(&mut h, Duration::from_secs(30), |e| match e {
        EngineEvent::Reconnecting { attempt, max } => Some((*attempt, *max)),
        EngineEvent::Disconnected(r) => panic!("disconnected without reconnecting: {r}"),
        _ => None,
    })
    .await
    .expect("Reconnecting after the cut");
    assert_eq!((attempt, max), (1, 20));
    wait_for(&mut h, Duration::from_secs(30), |e| match e {
        EngineEvent::Connected { .. } => Some(()),
        _ => None,
    })
    .await
    .expect("Connected again");
    if got_cookie {
        assert!(
            !log().contains("server rejected the auto-reconnect cookie"),
            "cookie rejected"
        );
    } else {
        eprintln!("no ARC cookie from this server: reconnect was a normal NLA logon");
    }
    disconnect(h).await;
}
