//! Session window demo: a fake engine that animates frames and echoes every
//! command to stderr as `CMD <Debug>`. Built as the `session_demo` binary.

#[allow(dead_code)]
#[path = "../clipboard/mod.rs"]
mod clipboard;
#[allow(dead_code)]
#[path = "../keytrace.rs"]
mod keytrace;
#[allow(dead_code)]
#[path = "../rail/mod.rs"]
mod rail;
#[allow(dead_code)]
#[path = "../session/mod.rs"]
mod session;
// Modules the session dialogs reach through `crate::`.
#[allow(dead_code)]
#[path = "../credentials_dialog.rs"]
mod credentials_dialog;
#[allow(dead_code)]
#[path = "../dialog/mapping.rs"]
pub mod mapping;
#[allow(dead_code)]
#[path = "../ui_util.rs"]
mod ui_util;
mod dialog {
    pub use super::mapping;
}

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use clap::Parser;
use gtk4::glib;
use gtk4::prelude::*;
use rdspan_core::engine::{
    DisconnectReason, EngineCommand, EngineEvent, EngineHandle, FrameUpdate, PointerEvent,
};
use rdspan_core::settings::{ConnectionSettings, MonitorSpec, ScreenMode};
use session::monitors::Rect;
use tokio::sync::mpsc;

/// Demo flags.
#[derive(Debug, Clone, Parser)]
#[command(name = "rdspan-session-demo")]
struct Args {
    /// Start in full screen.
    #[arg(long)]
    fullscreen: bool,
    /// Smart sizing view.
    #[arg(long)]
    smart_sizing: bool,
    /// Dynamic resolution (resize requests are honoured by the fake engine).
    #[arg(long)]
    dynamic: bool,
    /// Desktop width.
    #[arg(long, default_value_t = 1024)]
    width: u16,
    /// Desktop height.
    #[arg(long, default_value_t = 768)]
    height: u16,
    /// Send a certificate trust request after connecting.
    #[arg(long)]
    trust_prompt: bool,
    /// Disconnect (connection lost) after this many seconds.
    #[arg(long, value_name = "SECS")]
    disconnect_after: Option<u64>,
    /// Start with the connection bar unpinned (auto-hide after 2 s).
    #[arg(long)]
    unpinned: bool,
    /// Fake monitors "x,y,WxH;x,y,WxH" (multi monitor path: one window per monitor).
    /// The first one is the primary. Implies use multimon; the desktop is their union.
    #[arg(long, value_name = "SPEC")]
    monitors: Option<String>,
    /// Use the real (GDK) monitors of the display instead of fake ones: exercises
    /// `fullscreen_on_monitor` with real `gdk::Monitor` objects (e.g. under Wayland).
    #[arg(long)]
    real_monitors: bool,
    /// With --monitors: do not fullscreen the per monitor windows.
    #[arg(long)]
    no_fullscreen: bool,
    /// With --monitors: span mode (the server sees one big monitor).
    #[arg(long)]
    span: bool,
    /// Answer a MonitorLayout command with a DesktopResized of this size ("WxH").
    #[arg(long, value_name = "WxH")]
    grant: Option<String>,
    /// After one full frame send only small moving rectangles (exercises per window
    /// invalidation).
    #[arg(long)]
    partial: bool,
    /// Throughput benchmark: full-frame updates as fast as the UI takes them, 5 s.
    #[arg(long)]
    bench: bool,
}

/// Parse `--monitors "0,0,1024x768;1024,0,1024x768"`.
fn parse_monitors(spec: &str) -> Result<Vec<(Option<usize>, MonitorSpec)>, String> {
    spec.split(';')
        .enumerate()
        .map(|(i, part)| {
            let bad = || format!("bad monitor '{part}', want x,y,WxH");
            let (pos, size) = part.trim().rsplit_once(',').ok_or_else(bad)?;
            let (x, y) = pos.split_once(',').ok_or_else(bad)?;
            let (w, h) = size.split_once('x').ok_or_else(bad)?;
            Ok((
                None,
                MonitorSpec {
                    x: x.trim().parse().map_err(|_| bad())?,
                    y: y.trim().parse().map_err(|_| bad())?,
                    width: w.trim().parse().map_err(|_| bad())?,
                    height: h.trim().parse().map_err(|_| bad())?,
                    scale_percent: 100,
                    is_primary: i == 0,
                },
            ))
        })
        .collect()
}

const BARS: [[u8; 3]; 8] = [
    [255, 255, 255],
    [255, 255, 0],
    [0, 255, 255],
    [0, 255, 0],
    [255, 0, 255],
    [255, 0, 0],
    [0, 0, 255],
    [40, 40, 40],
];

/// Render a full BGRX frame: scrolling colour bars, a border, and the frame
/// number as 16 binary squares in the top-left corner.
fn render(w: usize, h: usize, frame: u64, shift: usize, marks: &[Rect]) -> Vec<u8> {
    let mut px = vec![0u8; w * h * 4];
    let bar_w = (w / 8).max(1);
    for y in 0..h {
        for x in 0..w {
            let c = BARS[((x + shift) / bar_w) % 8];
            let o = (y * w + x) * 4;
            let dim = if y > h / 2 { 3 } else { 1 };
            px[o] = c[2] / dim;
            px[o + 1] = c[1] / dim;
            px[o + 2] = c[0] / dim;
            px[o + 3] = 0xFF;
        }
    }
    let mut rect = |x0: usize, y0: usize, rw: usize, rh: usize, bgr: [u8; 3]| {
        for y in y0..(y0 + rh).min(h) {
            for x in x0..(x0 + rw).min(w) {
                let o = (y * w + x) * 4;
                px[o..o + 3].copy_from_slice(&bgr);
            }
        }
    };
    rect(0, 0, w, 2, [255, 255, 255]);
    rect(0, h.saturating_sub(2), w, 2, [255, 255, 255]);
    rect(0, 0, 2, h, [255, 255, 255]);
    rect(w.saturating_sub(2), 0, 2, h, [255, 255, 255]);
    rect(8, 8, 16 * 14 + 8, 22, [0, 0, 0]);
    // Per monitor marker: monitor number N as N big white squares, and a red frame.
    for (n, m) in marks.iter().enumerate() {
        let (x0, y0) = (m.x.max(0) as usize, m.y.max(0) as usize);
        rect(x0, y0, m.w as usize, 4, [0, 0, 255]);
        rect(x0, y0 + m.h as usize - 4, m.w as usize, 4, [0, 0, 255]);
        rect(x0, y0, 4, m.h as usize, [0, 0, 255]);
        rect(x0 + m.w as usize - 4, y0, 4, m.h as usize, [0, 0, 255]);
        for k in 0..=n {
            rect(x0 + 100 + k * 60, y0 + 300, 40, 40, [255, 255, 255]);
        }
    }
    for bit in 0..16 {
        let on = (frame >> (15 - bit)) & 1 == 1;
        rect(
            12 + bit * 14,
            12,
            10,
            14,
            if on { [255, 255, 255] } else { [70, 70, 70] },
        );
    }
    px
}

fn pointer_bitmap() -> PointerEvent {
    let (w, h) = (32usize, 32usize);
    let mut rgba = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let (dx, dy) = (x as f32 - 15.5, y as f32 - 15.5);
            let d = (dx * dx + dy * dy).sqrt();
            let o = (y * w + x) * 4;
            if d < 14.0 {
                rgba[o..o + 4].copy_from_slice(&[255, 40, 40, 255]);
            } else if d < 16.0 {
                rgba[o..o + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        }
    }
    PointerEvent::Bitmap {
        width: 32,
        height: 32,
        hotspot_x: 16,
        hotspot_y: 16,
        rgba,
    }
}

fn full(w: u16, h: u16, pixels: Vec<u8>) -> EngineEvent {
    EngineEvent::Frame(FrameUpdate {
        x: 0,
        y: 0,
        width: w,
        height: h,
        stride: usize::from(w) * 4,
        pixels,
    })
}

fn spawn_engine(
    args: Args,
    applied: Arc<AtomicU64>,
    marks: Vec<Rect>,
    size: (u16, u16),
) -> EngineHandle {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<EngineCommand>();
    let (ev_tx, ev_rx) = mpsc::channel::<EngineEvent>(rdspan_core::engine::EVENT_CHANNEL_CAPACITY);
    std::thread::spawn(move || {
        let (mut w, mut h) = size;
        let started = Instant::now();
        let _ = ev_tx.blocking_send(EngineEvent::Status(
            "Initiating remote connection...".into(),
        ));
        std::thread::sleep(Duration::from_millis(400));
        let _ = ev_tx.blocking_send(EngineEvent::Connected {
            width: w,
            height: h,
            session_id: Some(1),
            server_name: "demo".into(),
        });
        let _ = ev_tx.blocking_send(EngineEvent::Pointer(pointer_bitmap()));
        if args.trust_prompt {
            let fp: String = (0u8..32)
                .map(|i| format!("{:02x}", i.wrapping_mul(37).wrapping_add(11)))
                .collect();
            let _ = ev_tx.blocking_send(EngineEvent::TrustRequest {
                request_id: 7,
                host: "demo.example.com:3389".into(),
                der: vec![0x30; 1024],
                fingerprint_sha256: fp,
                reason: "The certificate is not trusted (self-signed).".into(),
            });
        }
        let bench_cache: Vec<Vec<u8>> = if args.bench {
            (0..4)
                .map(|i| render(usize::from(w), usize::from(h), i, i as usize * 40, &marks))
                .collect()
        } else {
            Vec::new()
        };
        let mut frame = 0u64;
        let mut sent_full = false;
        let mut sent = 0u64;
        let tick = Duration::from_millis(33);
        loop {
            loop {
                match cmd_rx.try_recv() {
                    Ok(cmd) => {
                        eprintln!("CMD {cmd:?}");
                        match cmd {
                            EngineCommand::Disconnect => {
                                let _ = ev_tx.blocking_send(EngineEvent::Disconnected(
                                    DisconnectReason::UserInitiated,
                                ));
                                return;
                            }
                            EngineCommand::MonitorLayout(_) if args.grant.is_some() => {
                                let g = args.grant.as_deref().unwrap_or("");
                                if let Some((gw, gh)) = g.split_once('x')
                                    && let (Ok(gw), Ok(gh)) = (gw.parse::<u16>(), gh.parse::<u16>())
                                {
                                    w = gw;
                                    h = gh;
                                    let _ = ev_tx.blocking_send(EngineEvent::DesktopResized {
                                        width: gw,
                                        height: gh,
                                    });
                                    sent_full = false;
                                }
                            }
                            EngineCommand::Resize { width, height, .. } if args.dynamic => {
                                w = width;
                                h = height;
                                let _ = ev_tx
                                    .blocking_send(EngineEvent::DesktopResized { width, height });
                            }
                            _ => {}
                        }
                    }
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => return,
                }
            }
            if let Some(s) = args.disconnect_after
                && started.elapsed() >= Duration::from_secs(s)
            {
                let _ = ev_tx.blocking_send(EngineEvent::Disconnected(
                    DisconnectReason::ConnectionLost("demo timeout".into()),
                ));
                return;
            }
            frame += 1;
            if args.bench {
                // Stay at most 3 frames ahead of the UI.
                while sent.saturating_sub(applied.load(Ordering::Relaxed)) > 3 {
                    std::thread::sleep(Duration::from_micros(300));
                    if ev_tx.is_closed() {
                        return;
                    }
                }
                let px = bench_cache[(frame % 4) as usize].clone();
                sent += 1;
                if ev_tx.blocking_send(full(w, h, px)).is_err() {
                    return;
                }
                continue;
            }
            if args.partial && sent_full {
                let (rw, rh) = (120u16.min(w), 120u16.min(h));
                let x = ((frame * 40) % u64::from(w.saturating_sub(rw).max(1))) as u16;
                let c = [(frame * 17 % 256) as u8, 255, (frame * 5 % 256) as u8, 255];
                let px: Vec<u8> = c
                    .iter()
                    .copied()
                    .cycle()
                    .take(usize::from(rw) * usize::from(rh) * 4)
                    .collect();
                let ev = EngineEvent::Frame(FrameUpdate {
                    x,
                    y: 200,
                    width: rw,
                    height: rh,
                    stride: usize::from(rw) * 4,
                    pixels: px,
                });
                if ev_tx.blocking_send(ev).is_err() {
                    return;
                }
                std::thread::sleep(tick);
                continue;
            }
            sent_full = true;
            let px = render(
                usize::from(w),
                usize::from(h),
                frame,
                (frame as usize * 6) % usize::from(w).max(1),
                &marks,
            );
            if ev_tx.blocking_send(full(w, h, px)).is_err() {
                return;
            }
            std::thread::sleep(tick);
        }
    });
    EngineHandle {
        commands: cmd_tx,
        events: ev_rx,
    }
}

fn main() -> glib::ExitCode {
    keytrace::init();
    let mut filter = tracing_subscriber::EnvFilter::from_default_env();
    if keytrace::enabled() {
        filter = filter.add_directive(format!("{}=info", keytrace::TARGET).parse().unwrap());
    }
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
    keytrace::init();
    let args = Args::parse();
    let app = gtk4::Application::builder()
        .application_id("io.github.agsq11.rdspan.sessiondemo")
        .build();
    app.connect_activate(move |app| {
        keytrace::startup_line();
        let plan = if args.real_monitors {
            let mm = ConnectionSettings {
                use_multimon: !args.span,
                span_monitors: args.span,
                ..ConnectionSettings::default()
            };
            Some(session::monitors::discover(&mm).expect("no real monitors"))
        } else {
            None
        }
        .or_else(|| {
            args.monitors.as_deref().map(|m| {
                let specs = parse_monitors(m).unwrap_or_else(|e| {
                    eprintln!("{e}");
                    std::process::exit(2)
                });
                session::monitors::plan_from_specs(&specs, args.span).expect("at least one monitor")
            })
        });
        let (dw, dh) = plan
            .as_ref()
            .map_or((u32::from(args.width), u32::from(args.height)), |p| {
                p.desktop
            });
        let marks: Vec<Rect> = plan
            .as_ref()
            .map(|p| p.slots.iter().map(|s| s.view).collect())
            .unwrap_or_default();
        let settings = ConnectionSettings {
            use_multimon: plan.is_some() && !args.span,
            span_monitors: plan.is_some() && args.span,
            full_address: "demo.example.com".into(),
            desktop_width: Some(dw),
            desktop_height: Some(dh),
            screen_mode: if args.fullscreen {
                ScreenMode::FullScreen
            } else {
                ScreenMode::Windowed
            },
            pin_connection_bar: !args.unpinned,
            smart_sizing: args.smart_sizing,
            dynamic_resolution: args.dynamic,
            ..ConnectionSettings::default()
        };
        let applied = Arc::new(AtomicU64::new(0));
        let handle = spawn_engine(args.clone(), applied.clone(), marks, (dw as u16, dh as u16));
        let quit_app = app.clone();
        let multi = plan.map(|plan| session::MultiOptions {
            plan,
            fullscreen: !args.no_fullscreen,
        });
        let win = session::open_session_with_monitors(
            app,
            &settings,
            handle,
            Box::new(move || quit_app.quit()),
            multi,
        );
        win.present();
        if args.bench {
            let started = Instant::now();
            let (a0, d0) = (win.frames_applied(), win.frames_drawn());
            let (win2, app2) = (win.clone(), app.clone());
            glib::timeout_add_local(Duration::from_millis(5), move || {
                applied.store(win2.frames_applied(), Ordering::Relaxed);
                let el = started.elapsed().as_secs_f64();
                if el >= 5.0 {
                    let a = win2.frames_applied() - a0;
                    let d = win2.frames_drawn() - d0;
                    eprintln!(
                        "BENCH applied {:.1} fps, drawn {:.1} fps over {el:.1}s",
                        a as f64 / el,
                        d as f64 / el
                    );
                    app2.quit();
                    return glib::ControlFlow::Break;
                }
                glib::ControlFlow::Continue
            });
        }
    });
    app.run_with_args::<&str>(&[])
}
