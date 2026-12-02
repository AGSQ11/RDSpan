//! RemoteApp window manager probe.
//!
//! * `rail_probe --demo` feeds synthetic [`RailEvent`]s (three windows: one with a server
//!   frame, one bare window that gets local decorations, one popup) and a painted desktop to
//!   the manager, so the window handling can be checked under Xvfb without a server.
//! * `rail_probe --host 127.0.0.1 --program '||xterm'` connects the engine in RemoteApp
//!   mode and shows what the server sends. Commands the windows send are logged as
//!   `RAILCMD <Debug>`, events as `RAILEVT <Debug>`.
//!
//! Run under `xvfb-run`; it exits after `--seconds`.

#[allow(dead_code)]
#[path = "../keytrace.rs"]
mod keytrace;
#[allow(dead_code)]
#[path = "../rail/mod.rs"]
mod rail;

use std::time::Duration;

use clap::Parser;
use gtk4::glib;
use gtk4::prelude::*;
use rdspan_core::engine::rail::{
    RailEvent, RailExecResult, RailMoveType, RailRect, RailShowState, RailWindow, style,
};
use rdspan_core::engine::{self, EngineCommand, EngineEvent, FrameUpdate};
use rdspan_core::settings::{AuthenticationLevel, ConnectionSettings, Credentials};
use tokio::sync::mpsc;

/// Probe flags.
#[derive(Debug, Clone, Parser)]
#[command(name = "rail_probe")]
struct Args {
    /// Feed synthetic events instead of connecting.
    #[arg(long)]
    demo: bool,
    /// Server address.
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    /// User name.
    #[arg(long, default_value = "rdptest")]
    user: String,
    /// Password.
    #[arg(long, default_value = "RdpTest123!")]
    password: String,
    /// Remote program (`||alias` or path).
    #[arg(long, default_value = "||xterm")]
    program: String,
    /// Exit after this many seconds.
    #[arg(long, default_value_t = 20)]
    seconds: u64,
}

fn main() -> glib::ExitCode {
    let args = Args::parse();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();
    let app = gtk4::Application::builder()
        .application_id("org.rdspan.RailProbe")
        .flags(gtk4::gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.connect_activate(move |app| run(app, &args));
    app.run_with_args::<&str>(&[])
}

fn rect(l: i32, t: i32, r: i32, b: i32) -> RailRect {
    RailRect {
        left: l,
        top: t,
        right: r,
        bottom: b,
    }
}

/// Paint a recognizable desktop: red background, filled rectangles for the demo windows.
fn demo_desktop(w: usize, h: usize) -> FrameUpdate {
    let mut px = vec![0u8; w * h * 4];
    let mut fill = |l: usize, t: usize, r: usize, b: usize, bgr: [u8; 3]| {
        for y in t..b.min(h) {
            for x in l..r.min(w) {
                let o = (y * w + x) * 4;
                px[o..o + 3].copy_from_slice(&bgr);
            }
        }
    };
    fill(0, 0, w, h, [0x30, 0x30, 0xC0]); // desktop: red-ish (BGR)
    fill(100, 80, 500, 380, [0xC0, 0x60, 0x20]); // window 1 frame: blue
    fill(104, 110, 496, 376, [0xF0, 0xF0, 0xF0]); // window 1 client: white
    fill(550, 200, 900, 500, [0x40, 0xB0, 0x40]); // window 2: green
    fill(580, 240, 700, 300, [0x10, 0xE0, 0xF0]); // window 2 inner: yellow
    fill(150, 150, 300, 250, [0x00, 0xA5, 0xFF]); // popup: orange
    FrameUpdate {
        x: 0,
        y: 0,
        width: w as u16,
        height: h as u16,
        stride: w * 4,
        pixels: px,
    }
}

fn demo_windows() -> Vec<RailWindow> {
    vec![
        RailWindow {
            id: 1,
            style: 0x16CF_0000,
            title: "Demo app (server frame)".into(),
            rect: rect(100, 80, 500, 380),
            client_rect: rect(104, 110, 496, 376),
            visible_offset: (100, 80),
            visible_region: vec![rect(0, 0, 400, 300)],
            show_state: RailShowState::Normal,
            ..RailWindow::default()
        },
        RailWindow {
            id: 2,
            style: 0x16CF_0000,
            title: "Bare window (local frame)".into(),
            rect: rect(550, 200, 900, 500),
            client_rect: rect(550, 200, 900, 500),
            show_state: RailShowState::Normal,
            ..RailWindow::default()
        },
        RailWindow {
            id: 3,
            owner: 1,
            style: style::POPUP,
            ex_style: style::EX_TOOLWINDOW,
            title: String::new(),
            rect: rect(150, 150, 300, 250),
            client_rect: rect(150, 150, 300, 250),
            show_state: RailShowState::Normal,
            ..RailWindow::default()
        },
    ]
}

fn run(app: &gtk4::Application, args: &Args) {
    let (tx, mut cmd_rx) = mpsc::unbounded_channel::<EngineCommand>();
    let fb = rail::Framebuffer::new(1024, 768);
    let settings = ConnectionSettings {
        remote_application_mode: true,
        remote_application_program: args.program.clone(),
        ..ConnectionSettings::default()
    };

    if args.demo {
        let mgr = rail::attach(app, &settings, tx, fb);
        glib::spawn_future_local(async move {
            while let Some(c) = cmd_rx.recv().await {
                if std::env::var_os("RAIL_PROBE_ALL").is_some()
                    || !matches!(c, EngineCommand::MouseMove { .. })
                {
                    eprintln!("RAILCMD {c:?}");
                }
            }
        });
        mgr.handle_frame(&demo_desktop(1024, 768));
        mgr.handle_event(RailEvent::Handshake {
            build_number: 9600,
            extended: false, // not a Windows server: bare windows get local frames
        });
        mgr.handle_event(RailEvent::ExecResult {
            result: RailExecResult::Ok,
            executable: args.program.clone(),
        });
        for w in demo_windows() {
            mgr.handle_event(RailEvent::WindowCreated(w));
        }
        mgr.handle_event(RailEvent::ZOrder(vec![3, 1, 2]));
        mgr.handle_event(RailEvent::ActiveWindow(Some(1)));
        let m = mgr.clone();
        glib::timeout_add_local_once(Duration::from_secs(2), move || {
            // Server moves window 2 and retitles it.
            let mut w = demo_windows().remove(1);
            w.rect = rect(600, 250, 950, 550);
            w.client_rect = w.rect;
            w.title = "Bare window (moved by server)".into();
            m.handle_event(RailEvent::WindowUpdated(w));
        });
        let m = mgr.clone();
        glib::timeout_add_local_once(Duration::from_millis(2500), move || {
            // Server asks for a local move while the user holds the button (xdotool).
            m.handle_event(RailEvent::LocalMoveSize {
                window_id: 1,
                started: true,
                move_type: RailMoveType::Move,
                pos: (0, 0),
            });
        });
        let m = mgr.clone();
        glib::timeout_add_local_once(Duration::from_secs(4), move || {
            eprintln!("PROBE windows {:?}", m.window_ids());
            m.handle_event(RailEvent::WindowDeleted(3));
            eprintln!("PROBE after delete {:?}", m.window_ids());
        });
        let secs = args.seconds;
        glib::timeout_add_local_once(Duration::from_secs(secs), move || {
            eprintln!("PROBE done");
            std::process::exit(0);
        });
        return;
    }

    // Live mode.
    let creds = Credentials {
        username: args.user.clone(),
        domain: String::new(),
        password: Some(args.password.clone()),
        smartcard_pin: None,
    };
    let settings = ConnectionSettings {
        full_address: args.host.clone(),
        desktop_width: Some(1024),
        desktop_height: Some(768),
        authentication_level: AuthenticationLevel::ConnectWithoutWarning,
        ..settings
    };
    let handle = engine::spawn(settings.clone(), Some(creds));
    let engine::EngineHandle {
        commands,
        mut events,
    } = handle;
    let mgr = rail::attach(app, &settings, tx, fb);
    let real = commands.clone();
    glib::spawn_future_local(async move {
        while let Some(c) = cmd_rx.recv().await {
            if !matches!(
                c,
                EngineCommand::MouseMove { .. } | EngineCommand::Wheel { .. }
            ) {
                eprintln!("RAILCMD {c:?}");
            }
            let _ = real.send(c);
        }
    });
    let cmds = commands.clone();
    glib::spawn_future_local(async move {
        while let Some(ev) = events.recv().await {
            match ev {
                EngineEvent::Rail(e) => {
                    if !matches!(e, RailEvent::WindowIcon(_)) {
                        eprintln!("RAILEVT {e:?}");
                    }
                    mgr.handle_event(e);
                }
                EngineEvent::Frame(f) => mgr.handle_frame(&f),
                EngineEvent::Pointer(p) => mgr.handle_pointer(&p),
                EngineEvent::Connected { width, height, .. } => {
                    eprintln!("PROBE connected {width}x{height}");
                    mgr.handle_desktop_resized(width, height);
                }
                EngineEvent::DesktopResized { width, height } => {
                    mgr.handle_desktop_resized(width, height)
                }
                EngineEvent::TrustRequest { request_id, .. } => {
                    let _ = cmds.send(EngineCommand::TrustDecision {
                        request_id,
                        accept: true,
                        remember: false,
                    });
                }
                EngineEvent::Disconnected(r) => {
                    eprintln!("PROBE disconnected: {r}");
                    std::process::exit(0);
                }
                EngineEvent::Error(e) => eprintln!("PROBE error: {e}"),
                _ => {}
            }
        }
    });
    let secs = args.seconds;
    glib::timeout_add_local_once(Duration::from_secs(secs), move || {
        eprintln!("PROBE done");
        std::process::exit(0);
    });
}
