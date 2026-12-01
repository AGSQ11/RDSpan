//! Clipboard redirection probe: opens a small GTK window, connects the engine to an RDP
//! server with the clipboard attached and logs every clipboard event and command as
//! `CLIPEVT <Debug>` / `CLIPCMD <Debug>` lines on stderr. Used by the end-to-end checks
//! against xrdp; run under `xvfb-run`.
//!
//! The password comes from `RDSPAN_TEST_PASSWORD` (default: the local xrdp test account).
//! `rdspan-clipboard-probe --host 127.0.0.1 --user rdptest --seconds 40`

#[allow(dead_code)]
#[path = "../clipboard/mod.rs"]
mod clipboard;

use std::time::Duration;

use clap::Parser;
use gtk4::glib;
use gtk4::prelude::*;
use rdspan_core::engine::{self, EngineCommand, EngineEvent};
use rdspan_core::settings::{AuthenticationLevel, ConnectionSettings, Credentials};
use tokio::sync::mpsc;

/// Probe flags.
#[derive(Debug, Clone, Parser)]
#[command(name = "clipboard_probe")]
struct Args {
    /// Server address.
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    /// User name.
    #[arg(long, default_value = "rdptest")]
    user: String,
    /// Exit after this many seconds.
    #[arg(long, default_value_t = 40)]
    seconds: u64,
}

fn main() -> glib::ExitCode {
    let args = Args::parse();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();
    let app = gtk4::Application::builder()
        .application_id("org.rdspan.ClipboardProbe")
        .flags(gtk4::gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.connect_activate(move |app| run(app, &args));
    app.run_with_args::<&str>(&[])
}

fn run(app: &gtk4::Application, args: &Args) {
    let window = gtk4::ApplicationWindow::builder()
        .application(app)
        .title("clipboard probe")
        .default_width(320)
        .default_height(120)
        .build();
    window.present();

    let settings = ConnectionSettings {
        full_address: args.host.clone(),
        desktop_width: Some(1024),
        desktop_height: Some(768),
        authentication_level: AuthenticationLevel::ConnectWithoutWarning,
        redirect_clipboard: true,
        ..ConnectionSettings::default()
    };
    let creds = Credentials {
        username: args.user.clone(),
        domain: String::new(),
        password: Some(
            std::env::var("RDSPAN_TEST_PASSWORD").unwrap_or_else(|_| "RdpTest123!".into()),
        ),
        smartcard_pin: None,
    };
    let handle = engine::spawn(settings, Some(creds));
    let engine::EngineHandle {
        commands,
        mut events,
    } = handle;

    // Log every clipboard command the bridge sends by interposing on the sender.
    let (bridge_tx, mut bridge_rx) = mpsc::unbounded_channel::<EngineCommand>();
    let real = commands.clone();
    glib::spawn_future_local(async move {
        while let Some(cmd) = bridge_rx.recv().await {
            if let EngineCommand::Clipboard(c) = &cmd {
                eprintln!("CLIPCMD {c:?}");
            }
            let _ = real.send(cmd);
        }
    });
    let bridge = clipboard::attach(window.upcast_ref::<gtk4::Window>(), bridge_tx);

    let cmds = commands.clone();
    glib::spawn_future_local(async move {
        while let Some(ev) = events.recv().await {
            match ev {
                EngineEvent::Clipboard(c) => {
                    eprintln!("CLIPEVT {c:?}");
                    bridge.handle_event(c);
                }
                EngineEvent::TrustRequest { request_id, .. } => {
                    let _ = cmds.send(EngineCommand::TrustDecision {
                        request_id,
                        accept: true,
                        remember: false,
                    });
                }
                EngineEvent::Connected { width, height, .. } => {
                    eprintln!("PROBE connected {width}x{height}");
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
