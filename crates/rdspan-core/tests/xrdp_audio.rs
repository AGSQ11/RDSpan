//! Audio channels against the local xrdp server. Runs only with `RDSPAN_TEST_XRDP=1`.
//!
//! Connects with "play on this computer" and microphone capture enabled, asserts the
//! session stays connected for 12 s, and checks the audio channels were attached (negotiation is logged when the server
//! starts it; plain xrdp without PulseAudio does not).

use std::io::Write;
use std::process::Command;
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

#[tokio::test]
async fn playback_and_capture_stay_connected() {
    if std::env::var("RDSPAN_TEST_XRDP").as_deref() != Ok("1") {
        eprintln!("skipped (set RDSPAN_TEST_XRDP=1 to run against the local xrdp server)");
        return;
    }
    let logs = Buf::default();
    tracing_subscriber::fmt()
        .with_env_filter(
            "rdspan_core=debug,ironrdp_rdpsnd=debug,ironrdp_rdpeai=debug,ironrdp_dvc=debug",
        )
        .with_ansi(false)
        .with_writer(logs.clone())
        .init();
    let out = Command::new("/home/user/testinfra/start-xrdp.sh")
        .output()
        .unwrap();
    eprintln!(
        "start-xrdp.sh: {}",
        String::from_utf8_lossy(&out.stdout).trim()
    );

    let settings = ConnectionSettings {
        full_address: "127.0.0.1".into(),
        desktop_width: Some(1024),
        desktop_height: Some(768),
        authentication_level: AuthenticationLevel::Warn,
        audio_mode: AudioMode::PlayLocal,
        audio_capture_mode: AudioCaptureMode::Enabled,
        audio_quality_mode: AudioQualityMode::High,
        ..ConnectionSettings::default()
    };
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
        if let Some(t) = connected_at {
            if Instant::now().duration_since(t) > Duration::from_secs(12) {
                break;
            }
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

    let text = String::from_utf8_lossy(&logs.0.lock().unwrap()).to_string();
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
