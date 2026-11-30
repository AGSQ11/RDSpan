//! Loopback test against the local xrdp server (`/home/user/testinfra/start-xrdp.sh`).
//! Runs only with `RDSPAN_TEST_XRDP=1`; otherwise every test prints "skipped" and passes.

use std::process::Command;

use std::time::{Duration, Instant};

use rdspan_core::engine::{
    self, DisconnectReason, EngineCommand, EngineEvent, EngineHandle, MouseButton,
};
use rdspan_core::settings::{AuthenticationLevel, ColorDepth, ConnectionSettings, Credentials};

/// Tests restart/share one server, so they run one at a time.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn enabled() -> bool {
    if std::env::var("RDSPAN_TEST_XRDP").as_deref() == Ok("1") {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_writer(std::io::stderr)
            .try_init();
        true
    } else {
        eprintln!("skipped (set RDSPAN_TEST_XRDP=1 to run against the local xrdp server)");
        false
    }
}

fn script(name: &str) {
    let out = Command::new(format!("/home/user/testinfra/{name}"))
        .output()
        .expect("run script");
    eprintln!("{name}: {}", String::from_utf8_lossy(&out.stdout).trim());
}

fn settings(bpp: ColorDepth, level: AuthenticationLevel) -> ConnectionSettings {
    ConnectionSettings {
        full_address: "127.0.0.1".into(),
        desktop_width: Some(1024),
        desktop_height: Some(768),
        session_bpp: bpp,
        authentication_level: level,
        ..ConnectionSettings::default()
    }
}

fn creds() -> Credentials {
    Credentials {
        username: "rdptest".into(),
        domain: String::new(),
        password: Some("RdpTest123!".into()),
        smartcard_pin: None,
    }
}

/// Wait for an event matching `f`, answering trust prompts positively; returns the
/// event or `Err` with the events seen on timeout.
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
                if let EngineEvent::TrustRequest {
                    request_id,
                    fingerprint_sha256,
                    host,
                    reason,
                    ..
                } = &ev
                {
                    eprintln!(
                        "trust request for {host}: {fingerprint_sha256} ({reason}); accepting"
                    );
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

async fn connect_and_paint(bpp: ColorDepth, level: AuthenticationLevel) -> EngineHandle {
    script("start-xrdp.sh");
    connect_and_paint_to("127.0.0.1", bpp, level).await
}

async fn connect_and_paint_to(
    address: &str,
    bpp: ColorDepth,
    level: AuthenticationLevel,
) -> EngineHandle {
    let mut s = settings(bpp, level);
    s.full_address = address.into();
    let mut h = engine::spawn(s, Some(creds()));
    let (w, hgt) = wait_for(&mut h, Duration::from_secs(20), |e| match e {
        EngineEvent::Connected { width, height, .. } => Some((*width, *height)),
        EngineEvent::Disconnected(r) => panic!("disconnected while connecting: {r}"),
        _ => None,
    })
    .await
    .expect("Connected within 20 s");
    assert_eq!((w, hgt), (1024, 768), "requested desktop size");
    let t0 = Instant::now();
    wait_for(&mut h, Duration::from_secs(30), |e| match e {
        EngineEvent::Frame(f) if f.pixels.iter().any(|b| *b != 0) => {
            eprintln!("first non-zero frame {f:?} after {:?}", t0.elapsed());
            Some(())
        }
        EngineEvent::Disconnected(r) => panic!("disconnected before first frame: {r}"),
        _ => None,
    })
    .await
    .expect("a non-zero Frame within 30 s (15 s on an idle machine; a freshly started xrdp session paints late under load)");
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

#[tokio::test]
async fn connect_input_resize_disconnect() {
    if !enabled() {
        return;
    }
    let _g = SERIAL.lock().await;
    let mut h = connect_and_paint(ColorDepth::Bpp32, AuthenticationLevel::Warn).await;

    let c = &h.commands;
    c.send(EngineCommand::MouseMove { x: 200, y: 150 }).unwrap();
    c.send(EngineCommand::MouseButton {
        button: MouseButton::Left,
        pressed: true,
    })
    .unwrap();
    c.send(EngineCommand::MouseButton {
        button: MouseButton::Left,
        pressed: false,
    })
    .unwrap();
    c.send(EngineCommand::Key {
        scancode: 0x1E,
        extended: false,
        pressed: true,
    })
    .unwrap();
    c.send(EngineCommand::Key {
        scancode: 0x1E,
        extended: false,
        pressed: false,
    })
    .unwrap();
    c.send(EngineCommand::Wheel {
        vertical: true,
        units: 120,
    })
    .unwrap();
    c.send(EngineCommand::SyncLocks {
        scroll: false,
        num: true,
        caps: false,
        kana: false,
    })
    .unwrap();
    c.send(EngineCommand::Resize {
        width: 800,
        height: 600,
        scale_percent: 100,
        physical_mm: None,
    })
    .unwrap();
    c.send(EngineCommand::RefreshScreen).unwrap();

    // Nothing may disconnect or fail for 3 s (xrdp 0.9 may ignore display control).
    let r = wait_for(&mut h, Duration::from_secs(3), |e| match e {
        EngineEvent::Disconnected(r) => Some(format!("Disconnected({r})")),
        EngineEvent::Error(m) => Some(format!("Error({m})")),
        EngineEvent::DesktopResized { width, height } => {
            eprintln!("desktop resized to {width}x{height}");
            None
        }
        _ => None,
    })
    .await;
    assert!(r.is_err(), "unexpected event after input: {r:?}");
    disconnect(h).await;
}

#[tokio::test]
async fn connect_16bpp() {
    if !enabled() {
        return;
    }
    let _g = SERIAL.lock().await;
    let h = connect_and_paint(ColorDepth::Bpp16, AuthenticationLevel::NoRequirement).await;
    disconnect(h).await;
}

/// TCP proxy to the xrdp server whose connections can be cut from the test, which
/// simulates a network drop without touching the shared server (other tests and
/// workers use it too).
struct Proxy {
    port: u16,
    conns: std::sync::Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>,
}

impl Proxy {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let conns = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let c2 = conns.clone();
        tokio::spawn(async move {
            while let Ok((mut down, _)) = listener.accept().await {
                let h = tokio::spawn(async move {
                    if let Ok(mut up) = tokio::net::TcpStream::connect("127.0.0.1:3389").await {
                        let _ = tokio::io::copy_bidirectional(&mut down, &mut up).await;
                    }
                });
                c2.lock().unwrap().push(h);
            }
        });
        Self { port, conns }
    }

    /// Abort every forwarded connection (sockets close; the listener keeps accepting).
    fn cut(&self) {
        for h in self.conns.lock().unwrap().drain(..) {
            h.abort();
        }
    }
}

#[tokio::test]
async fn auto_reconnect_events() {
    if !enabled() {
        return;
    }
    let _g = SERIAL.lock().await;
    script("start-xrdp.sh");
    let proxy = Proxy::start().await;
    let addr = format!("127.0.0.1:{}", proxy.port);
    let mut h =
        connect_and_paint_to(&addr, ColorDepth::Bpp32, AuthenticationLevel::NoRequirement).await;
    proxy.cut();
    let (attempt, max) = wait_for(&mut h, Duration::from_secs(30), |e| match e {
        EngineEvent::Reconnecting { attempt, max } => Some((*attempt, *max)),
        EngineEvent::Disconnected(r) => panic!("disconnected without reconnecting: {r}"),
        _ => None,
    })
    .await
    .expect("Reconnecting event after the connection was cut");
    eprintln!("Reconnecting {attempt} of {max}");
    assert_eq!((attempt, max), (1, 20));
    // The proxy still accepts, so the retry reconnects (xrdp sends no auto-reconnect
    // cookie, so this is a normal logon; a rejected cookie would also be fine).
    wait_for(&mut h, Duration::from_secs(30), |e| match e {
        EngineEvent::Connected { width, height, .. } => Some((*width, *height)),
        _ => None,
    })
    .await
    .expect("Connected again after reconnecting");
    disconnect(h).await;
}
