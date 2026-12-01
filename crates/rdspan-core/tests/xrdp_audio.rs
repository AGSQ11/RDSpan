//! Audio channels against the local xrdp server. Runs only with `RDSPAN_TEST_XRDP=1`.
//!
//! Connects with "play on this computer" and microphone capture enabled, asserts the
//! session stays connected for 12 s, and checks the audio channels were attached (negotiation is logged when the server
//! starts it; plain xrdp without PulseAudio does not).

#![cfg(unix)]

mod common;

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rdspan_core::engine::{self, EngineCommand, EngineEvent};
use rdspan_core::settings::{
    AudioCaptureMode, AudioMode, AudioQualityMode, AuthenticationLevel, ConnectionSettings,
    Credentials,
};

#[derive(Clone, Default)]
struct Buf(Arc<Mutex<Vec<u8>>>);

impl Write for Buf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buf {
    type Writer = Buf;
    fn make_writer(&'a self) -> Buf {
        self.clone()
    }
}

static LOGS: std::sync::OnceLock<Buf> = std::sync::OnceLock::new();

/// Install the capture subscriber once per test binary; returns the shared buffer, cleared.
fn capture() -> Buf {
    let logs = LOGS.get_or_init(Buf::default).clone();
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            "rdspan_core=debug,ironrdp_connector=debug,ironrdp_rdpsnd=debug,ironrdp_rdpeai=debug,ironrdp_dvc=debug",
        )
        .with_ansi(false)
        .with_writer(logs.clone())
        .try_init();
    logs.0.lock().unwrap().clear();
    logs
}

/// Connect with `settings`, stay connected 12 s after the first frame, return the log text.
async fn run_session(settings: ConnectionSettings, logs: &Buf) -> String {
    let creds = Credentials {
        username: "rdptest".into(),
        domain: String::new(),
        password: Some("RdpTest123!".into()),
        smartcard_pin: None,
    };
    let mut h = engine::spawn(settings, Some(creds));
    let mut connected = false;
    let start = Instant::now();
    let mut connected_at = None;
    while start.elapsed() < Duration::from_secs(90) {
        if let Some(t) = connected_at
            && Instant::now().duration_since(t) > Duration::from_secs(12)
        {
            break;
        }
        let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(500), h.events.recv()).await
        else {
            continue;
        };
        match ev {
            EngineEvent::TrustRequest { request_id, .. } => {
                let _ = h.commands.send(EngineCommand::TrustDecision {
                    request_id,
                    accept: true,
                    remember: false,
                });
            }
            EngineEvent::Connected { .. } => connected = true,
            // The 5 s window starts at the first frame: xrdp starts its sound server only
            // after the desktop session is up.
            EngineEvent::Frame(_) if connected && connected_at.is_none() => {
                connected_at = Some(Instant::now());
            }
            EngineEvent::Disconnected(r) => panic!("disconnected: {r}"),
            EngineEvent::Error(m) => panic!("error: {m}"),
            _ => {}
        }
    }
    assert!(connected, "never connected");
    let _ = h.commands.send(EngineCommand::Disconnect);
    tokio::time::sleep(Duration::from_millis(500)).await;
    String::from_utf8_lossy(&logs.0.lock().unwrap()).to_string()
}

fn settings(mode: AudioMode, capture: AudioCaptureMode) -> ConnectionSettings {
    ConnectionSettings {
        full_address: "127.0.0.1".into(),
        desktop_width: Some(1024),
        desktop_height: Some(768),
        authentication_level: AuthenticationLevel::Warn,
        audio_mode: mode,
        audio_capture_mode: capture,
        audio_quality_mode: AudioQualityMode::High,
        ..ConnectionSettings::default()
    }
}

#[tokio::test]
async fn playback_and_capture_stay_connected() {
    let Some(_guard) = common::xrdp_guard() else {
        return;
    };
    let logs = capture();
    let text = run_session(
        settings(AudioMode::PlayLocal, AudioCaptureMode::Enabled),
        &logs,
    )
    .await;
    let interesting: Vec<&str> = text
        .lines()
        .filter(|l| {
            let l = l.to_lowercase();
            l.contains("rdpsnd")
                || l.contains("audio")
                || l.contains("channel")
                || l.contains("join")
        })
        .collect();
    eprintln!("--- audio log lines ---\n{}", interesting.join("\n"));
    // xrdp 0.9.24 without its PulseAudio module never sends the Server Audio Formats PDU,
    // so the negotiation line is informational; attaching the channels is mandatory.
    assert!(text.contains("attaching rdpsnd"), "rdpsnd was not attached");
    assert!(
        text.contains("attaching AUDIO_INPUT"),
        "AUDIO_INPUT was not attached"
    );
    eprintln!(
        "rdpsnd negotiation seen: {}",
        text.contains("rdpsnd formats negotiated")
    );
}

/// Mode 1 ("play on the remote computer"): Client Info carries INFO_REMOTECONSOLEAUDIO and
/// not INFO_NOAUDIOPLAYBACK, and no rdpsnd channel is attached.
#[tokio::test]
async fn play_on_remote_sets_remote_console_audio() {
    let Some(_guard) = common::xrdp_guard() else {
        return;
    };
    let logs = capture();
    let text = run_session(
        settings(AudioMode::PlayRemote, AudioCaptureMode::Disabled),
        &logs,
    )
    .await;
    let info = text
        .lines()
        .find(|l| l.contains("ClientInfoPdu") && l.contains("flags"))
        .expect("Client Info PDU not logged");
    eprintln!("--- client info line ---\n{}", &info[..info.len().min(600)]);
    assert!(
        info.contains("REMOTE_CONSOLE_AUDIO"),
        "flag missing: {info}"
    );
    assert!(
        !info.contains("NO_AUDIO_PLAYBACK"),
        "NOAUDIOPLAYBACK set: {info}"
    );
    assert!(
        !text.contains("attaching rdpsnd"),
        "rdpsnd attached in mode 1"
    );
}
