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
    f: impl FnMut(&EngineEvent) -> Option<T>,
) -> Result<T, String> {
    wait_for_inner(h, timeout, true, f).await
}

/// Like [`wait_for`] but trust prompts are passed to `f` instead of being accepted.
async fn wait_manual<T>(
    h: &mut EngineHandle,
    timeout: Duration,
    f: impl FnMut(&EngineEvent) -> Option<T>,
) -> Result<T, String> {
    wait_for_inner(h, timeout, false, f).await
}

async fn wait_for_inner<T>(
    h: &mut EngineHandle,
    timeout: Duration,
    auto_trust: bool,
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
                if let (true, EngineEvent::TrustRequest { request_id, .. }) = (auto_trust, &ev) {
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
    assert!(
        l.contains("EGFX first update with this codec"),
        "codec logged"
    );
    for line in l.lines().filter(|l| {
        l.contains("EGFX capabilities confirmed")
            || l.contains("Graphics reset")
            || l.contains("Surface created")
            || l.contains("Surface mapped")
            || l.contains("H.264")
            || l.contains("EGFX first update")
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

fn xrandr(mode: &str) {
    let st = std::process::Command::new("xrandr")
        .env("DISPLAY", ":20")
        .args(["--output", "screen", "--mode", mode])
        .status()
        .expect("run xrandr");
    assert!(st.success(), "xrandr --mode {mode} failed");
    repaint();
}

/// Xvfb drops window contents on an XRandR mode change and xterm does not get an Expose,
/// so the shadowed screen would stay black; remap the terminal to repaint it.
fn repaint() {
    let _ = std::process::Command::new("xdotool")
        .env("DISPLAY", ":20")
        .args([
            "search",
            "--class",
            "xterm",
            "windowunmap",
            "%@",
            "windowmap",
            "%@",
        ])
        .status();
    std::thread::sleep(Duration::from_millis(300));
}

/// The shadow server has no Display Control channel (`disp`), so a client resize request
/// stays queued (nothing breaks), but it resizes itself: right after logon it announces
/// the shadowed screen size (deactivation-reactivation + EGFX ResetGraphics), and it
/// follows XRandR changes of the shadowed X screen the same way. Both must give
/// `DesktopResized` and keep painting.
#[tokio::test]
async fn desktop_resize_over_egfx() {
    let Some(_g) = common::shadow_guard() else {
        return;
    };
    init_tracing();
    set_egfx(true);
    xrandr("1280x800_60");
    let mut h = engine::spawn(settings("127.0.0.1:3390"), Some(creds(PASSWORD)));
    // Requested 1024x768, the shadowed screen is 1280x800: reactivation announces it.
    let first = wait_for(&mut h, Duration::from_secs(20), |e| match e {
        EngineEvent::DesktopResized { width, height } => Some((*width, *height)),
        EngineEvent::Disconnected(r) => panic!("disconnected: {r}"),
        _ => None,
    })
    .await
    .expect("DesktopResized after logon");
    assert_eq!(first, (1280, 800));
    // The client resize request has no Display Control channel to go to: it must not
    // disconnect or break painting.
    h.commands
        .send(EngineCommand::Resize {
            width: 800,
            height: 600,
            scale_percent: 100,
            physical_mm: None,
        })
        .unwrap();
    xrandr("1024x768_60");
    let second = wait_for(&mut h, Duration::from_secs(15), |e| match e {
        EngineEvent::DesktopResized { width, height } => Some((*width, *height)),
        EngineEvent::Disconnected(r) => panic!("disconnected during server resize: {r}"),
        _ => None,
    })
    .await;
    xrandr("1280x800_60");
    let l = log();
    for line in l.lines().filter(|l| {
        l.contains("Graphics reset")
            || l.contains("reactivated")
            || l.contains("display control")
            || l.contains("sending resize")
    }) {
        eprintln!("  resize-path: {line}");
    }
    let second = second.expect("DesktopResized after the XRandR change");
    assert_eq!(second, (1024, 768));
    let n = count_frames(&mut h, Duration::from_secs(2)).await;
    eprintln!("{n} frames after the server-side resize");
    let l = log();
    assert!(
        l.matches("Graphics reset").count() >= 2,
        "EGFX ResetGraphics for every size change"
    );
    disconnect(h).await;
}

/// Authentication level 2 with the shadow server's self-signed certificate: the trust
/// callback must run before CredSSP (the CredSSP public key binding uses that same
/// certificate), ask the UI, and honour the answer.
#[tokio::test]
async fn nla_self_signed_trust_prompt() {
    let Some(_g) = common::shadow_guard() else {
        return;
    };
    init_tracing();
    set_egfx(true);
    for accept in [false, true] {
        let mut s = settings("127.0.0.1:3390");
        s.authentication_level = AuthenticationLevel::Warn;
        let mut h = engine::spawn(s, Some(creds(PASSWORD)));
        let (id, fp) = wait_manual(&mut h, Duration::from_secs(20), |e| match e {
            EngineEvent::TrustRequest {
                request_id,
                fingerprint_sha256,
                ..
            } => Some((*request_id, fingerprint_sha256.clone())),
            EngineEvent::Connected { .. } => panic!("connected without asking about the cert"),
            EngineEvent::Disconnected(r) => panic!("disconnected before the prompt: {r}"),
            _ => None,
        })
        .await
        .expect("TrustRequest for the self-signed certificate");
        eprintln!("trust prompt for {fp}; accept={accept}");
        assert!(
            !log().contains("Begin NLA using CredSSP"),
            "CredSSP must not start before the certificate is trusted"
        );
        h.commands
            .send(EngineCommand::TrustDecision {
                request_id: id,
                accept,
                remember: false,
            })
            .unwrap();
        if accept {
            wait_for(&mut h, Duration::from_secs(20), |e| match e {
                EngineEvent::Connected { .. } => Some(()),
                EngineEvent::Disconnected(r) => panic!("disconnected after accept: {r}"),
                _ => None,
            })
            .await
            .expect("Connected after accepting");
            assert!(log().contains("Begin NLA using CredSSP"));
            disconnect(h).await;
        } else {
            let r = wait_for(&mut h, Duration::from_secs(10), |e| match e {
                EngineEvent::Disconnected(r) => Some(r.clone()),
                EngineEvent::Reconnecting { .. } => panic!("must not retry after a rejection"),
                _ => None,
            })
            .await
            .expect("Disconnected after rejecting");
            assert_eq!(r, DisconnectReason::CertificateRejected);
        }
    }
}

/// Codec matrix: the server's GFX codec switches steer which codec carries the pixels.
/// Every variant must connect, paint and log the codec it received.
#[tokio::test]
async fn egfx_codec_matrix() {
    let Some(g) = common::shadow_guard() else {
        return;
    };
    init_tracing();
    set_egfx(true);
    for (args, want) in [
        ("-gfx-rfx", Some("Progressive")),
        ("-gfx-rfx -gfx-progressive", Some("Planar")),
        ("-gfx", None),
    ] {
        g.restart_with(args);
        LOG.lock().unwrap().clear();
        let mut h = connect_and_paint(settings("127.0.0.1:3390"), PASSWORD).await;
        h.commands
            .send(EngineCommand::MouseMove { x: 100, y: 100 })
            .unwrap();
        let n = count_frames(&mut h, Duration::from_secs(1)).await;
        let l = log();
        let codecs: Vec<&str> = l
            .lines()
            .filter(|x| x.contains("EGFX first update with this codec"))
            .collect();
        eprintln!("server args {args:?}: {n} more frames; codecs: {codecs:#?}");
        match want {
            Some(c) => assert!(
                codecs.iter().any(|x| x.contains(c)),
                "{args}: expected {c} in {codecs:?}"
            ),
            None => assert!(
                !l.contains("EGFX capabilities confirmed"),
                "-gfx must fall back to classic bitmaps"
            ),
        }
        assert!(!l.contains("Failed to"), "{args}: decode failures");
        disconnect(h).await;
    }
}

/// Desktop composed from `Frame` events (BGRX).
struct Canvas {
    w: usize,
    px: Vec<u8>,
}

impl Canvas {
    fn new(w: usize, h: usize) -> Self {
        Self {
            w,
            px: vec![0; w * h * 4],
        }
    }
    fn apply(&mut self, f: &rdspan_core::engine::FrameUpdate) {
        for row in 0..usize::from(f.height) {
            let src = &f.pixels[row * f.stride..row * f.stride + usize::from(f.width) * 4];
            let dst = ((usize::from(f.y) + row) * self.w + usize::from(f.x)) * 4;
            self.px[dst..dst + src.len()].copy_from_slice(src);
        }
    }
    fn save_png(&self, path: &str) {
        let rgb: Vec<u8> = self.px.chunks(4).flat_map(|p| [p[2], p[1], p[0]]).collect();
        let file = std::fs::File::create(path).unwrap();
        let mut enc = png::Encoder::new(file, self.w as u32, (self.px.len() / 4 / self.w) as u32);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header().unwrap().write_image_data(&rgb).unwrap();
    }
    fn at(&self, x: usize, y: usize) -> [u8; 3] {
        let o = (y * self.w + x) * 4;
        [self.px[o + 2], self.px[o + 1], self.px[o]] // R, G, B
    }
}

/// Compose the desktop for `d` after connecting.
async fn canvas_after_connect(h: &mut EngineHandle, d: Duration) -> Canvas {
    wait_for(h, Duration::from_secs(20), |e| match e {
        EngineEvent::Connected { .. } => Some(()),
        EngineEvent::Disconnected(r) => panic!("disconnected: {r}"),
        _ => None,
    })
    .await
    .expect("Connected");
    let mut c = Canvas::new(1280, 800);
    let _ = wait_for(h, d, |e| {
        if let EngineEvent::Frame(f) = e {
            c.apply(f);
        }
        None::<()>
    })
    .await;
    c
}

/// Pixel fidelity per codec: the shadowed screen shows a white xterm (60,60 +90x30
/// characters) on the black root window, so the decoded desktop must have black at the
/// bottom right and white inside the terminal, whichever codec carried it.
#[tokio::test]
async fn pixels_match_screen_for_every_codec() {
    let Some(g) = common::shadow_guard() else {
        return;
    };
    init_tracing();
    set_egfx(true);
    for (args, egfx) in [
        ("", true),
        ("-gfx-rfx", true),
        ("-gfx-rfx -gfx-progressive", true),
        ("", false),
    ] {
        g.restart_with(args);
        repaint();
        set_egfx(egfx);
        let mut h = engine::spawn(settings("127.0.0.1:3390"), Some(creds(PASSWORD)));
        let c = canvas_after_connect(&mut h, Duration::from_secs(3)).await;
        let (term, root) = (c.at(400, 300), c.at(1200, 760));
        eprintln!("server {args:?} egfx={egfx}: xterm {term:?} root {root:?}");
        assert!(term.iter().all(|v| *v >= 0xE8), "xterm white, got {term:?}");
        assert!(root.iter().all(|v| *v <= 0x18), "root black, got {root:?}");
        disconnect(h).await;
    }
    set_egfx(true);
}

/// Keyboard input reaches the shadowed X screen (XTest on the server): typing into the
/// focused xterm must change pixels inside it. The shadow server shows X changes with
/// about 3.5 s latency (also for xdotool-typed text without any RDP input), hence the
/// long wait.
#[tokio::test]
async fn keyboard_input_reaches_the_server() {
    let Some(_g) = common::shadow_guard() else {
        return;
    };
    init_tracing();
    repaint();
    for egfx in [true, false] {
        set_egfx(egfx);
        keyboard_round(egfx).await;
    }
    set_egfx(true);
}

async fn keyboard_round(egfx: bool) {
    let mut h = engine::spawn(settings("127.0.0.1:3390"), Some(creds(PASSWORD)));
    let mut c = canvas_after_connect(&mut h, Duration::from_secs(2)).await;
    // Focus the terminal, then type "hello" (scancodes h e l l o).
    h.commands
        .send(EngineCommand::MouseMove { x: 300, y: 200 })
        .unwrap();
    for pressed in [true, false] {
        h.commands
            .send(EngineCommand::MouseButton {
                button: rdspan_core::engine::MouseButton::Left,
                pressed,
            })
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    for code in [0x23u16, 0x12, 0x26, 0x26, 0x18] {
        for pressed in [true, false] {
            h.commands
                .send(EngineCommand::Key {
                    scancode: code,
                    extended: false,
                    pressed,
                })
                .unwrap();
        }
    }
    let before = c.px.clone();
    let t0 = Instant::now();
    let mut first_change = None;
    let _ = wait_for(&mut h, Duration::from_secs(8), |e| {
        if let EngineEvent::Frame(f) = e {
            c.apply(f);
            if first_change.is_none() && c.px != before {
                first_change = Some(t0.elapsed());
            }
        }
        None::<()>
    })
    .await;
    let changed = before
        .chunks(4)
        .zip(c.px.chunks(4))
        .filter(|(a, b)| a != b)
        .count();
    eprintln!(
        "egfx={egfx}: typed text first visible after {first_change:?}, {changed} pixels changed"
    );
    if let Ok(dir) = std::env::var("RDSPAN_TEST_DUMP") {
        c.save_png(&format!("{dir}/shadow-typing.png"));
    }
    assert!(changed > 20, "typed text must appear (changed {changed})");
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
