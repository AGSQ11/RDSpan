//! Engine orchestration: credentials, connect, session, redirection, auto-reconnect.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use super::channels::{EngineContext, SessionInput};
use super::config::{DEFAULT_DESKTOP, clamp_desktop};
use super::connect::{self, ConnectArgs, ConnectError, Target};
use super::reconnect;
use super::router::{self, Pending};
use super::session::{DisplayRequest, SessionEnd, SessionState, run_session};
use super::{DisconnectReason, EngineCommand, EngineEvent};
use crate::settings::{ConnectionSettings, Credentials};

/// Desktop size from the settings (clamped to u16), or the placeholder.
pub fn initial_desktop(s: &ConnectionSettings) -> (u16, u16) {
    let pick = |v: Option<u32>, d: u16| v.filter(|v| *v > 0).unwrap_or(u32::from(d));
    clamp_desktop(
        pick(s.desktop_width, DEFAULT_DESKTOP.0),
        pick(s.desktop_height, DEFAULT_DESKTOP.1),
    )
}

/// Whether the engine must ask the UI for credentials before connecting: whenever no
/// secret is known (no password and no smart card PIN), which also covers a saved
/// `.rdp` with only a username. `ConnectionSettings` never carries a password, so
/// `None` always prompts. Credentials passed in by the UI are used as they are.
pub fn needs_credentials(_s: &ConnectionSettings, creds: Option<&Credentials>) -> bool {
    match creds {
        None => true,
        Some(c) => c.password.is_none() && c.smartcard_pin.is_none(),
    }
}

/// Input that must not survive a reconnect (the keys it refers to are gone). Display
/// requests, redraw requests and `Disconnect` are kept.
pub fn filter_stale(items: Vec<SessionInput>) -> Vec<SessionInput> {
    items
        .into_iter()
        .filter(|i| {
            matches!(
                i,
                SessionInput::Command(
                    EngineCommand::Resize { .. }
                        | EngineCommand::MonitorLayout(_)
                        | EngineCommand::RefreshScreen
                        | EngineCommand::Disconnect
                )
            )
        })
        .collect()
}

/// Drain the session queue, re-queue what [`filter_stale`] keeps. `true` if a
/// `Disconnect` was queued.
fn drain_stale(ctx: &EngineContext, rx: &mut mpsc::UnboundedReceiver<SessionInput>) -> bool {
    let mut all = Vec::new();
    while let Ok(i) = rx.try_recv() {
        all.push(i);
    }
    let kept = filter_stale(all);
    let disconnect = kept
        .iter()
        .any(|i| matches!(i, SessionInput::Command(EngineCommand::Disconnect)));
    if !disconnect {
        for i in kept {
            let _ = ctx.session_tx.send(i);
        }
    }
    disconnect
}

/// Limit for each piece of pre-connect work.
const PRECONNECT_LIMIT: Duration = Duration::from_secs(5);

/// Run `fut` for at most [`PRECONNECT_LIMIT`], giving up early when the cancel flag is
/// raised. `None` on timeout or cancellation.
async fn bounded<T>(cancel: &watch::Receiver<bool>, fut: impl Future<Output = T>) -> Option<T> {
    let mut c = cancel.clone();
    tokio::select! {
        r = tokio::time::timeout(PRECONNECT_LIMIT, fut) => r.ok(),
        _ = c.wait_for(|v| *v) => None,
    }
}

/// Entry point of the engine task. Emits exactly one final `Disconnected`.
pub async fn run(
    settings: ConnectionSettings,
    credentials: Option<Credentials>,
    events: mpsc::Sender<EngineEvent>,
    cmd_rx: mpsc::UnboundedReceiver<EngineCommand>,
    monitors: Vec<crate::settings::MonitorSpec>,
) {
    let (session_tx, mut session_rx) = mpsc::unbounded_channel();
    let (pending, cancel) = router::start(cmd_rx, session_tx.clone());
    // Pre-connect work (device discovery, audio probe, keyboard layout helpers) runs off
    // the async threads, is bounded to 5 s each and ends early on Disconnect.
    let rdpdr = Arc::new(
        bounded(&cancel, super::rdpdr::prepare(&settings))
            .await
            .unwrap_or_default(),
    );
    let _ = bounded(&cancel, super::audio::warm_probe(&settings)).await;
    // Fills the process-wide cache so the later `ConfigOptions::detect` is instant.
    let _ = bounded(&cancel, async {
        let _ = tokio::task::spawn_blocking(crate::keymap::detect_keyboard_layout).await;
    })
    .await;
    let ctx = EngineContext {
        egfx: EngineContext::egfx_allowed(&settings),
        rdpdr,
        settings: Arc::new(settings),
        events,
        session_tx,
        monitors: Arc::new(monitors),
    };
    let reason = drive(&ctx, credentials, &pending, cancel, &mut session_rx).await;
    info!(%reason, "engine finished");
    let _ = ctx.events.send(EngineEvent::Disconnected(reason)).await;
}

async fn drive(
    ctx: &EngineContext,
    credentials: Option<Credentials>,
    pending: &Arc<Pending>,
    cancel: watch::Receiver<bool>,
    rx: &mut mpsc::UnboundedReceiver<SessionInput>,
) -> DisconnectReason {
    let settings = Arc::clone(&ctx.settings);

    let mut creds = if needs_credentials(&settings, credentials.as_ref()) {
        let mut c = cancel.clone();
        let reply = tokio::select! {
            r = pending.request_credentials(&ctx.events, "Enter your credentials to connect.") => r,
            _ = c.wait_for(|v| *v) => None,
        };
        match reply {
            Some(c) => c,
            None => return DisconnectReason::UserInitiated,
        }
    } else {
        credentials.unwrap_or_else(|| Credentials {
            username: settings.username.clone(),
            domain: settings.domain.clone(),
            ..Credentials::default()
        })
    };

    let base_creds = creds.clone();
    let original_target = Target::from_settings(&settings);
    let initial = if super::config::wants_monitors(&settings)
        && let Some((_, size)) = super::config::initial_monitor_layout(&ctx.monitors)
    {
        size
    } else {
        initial_desktop(&settings)
    };
    let max = reconnect::max_retries(settings.autoreconnect_max_retries);
    let mut state = SessionState::default();
    let mut target = original_target.clone();
    let mut attempt: u32 = 0; // > 0 while reconnecting after a loss
    let mut redirects = 0u32;
    let mut ever_connected = false;
    let mut last_lost = String::new();

    loop {
        if *cancel.borrow() {
            return DisconnectReason::UserInitiated;
        }
        if attempt > 0 {
            if attempt > max {
                return DisconnectReason::ConnectionLost(last_lost);
            }
            let _ = ctx
                .events
                .send(EngineEvent::Reconnecting { attempt, max })
                .await;
            let delay = reconnect::backoff_delay(attempt);
            info!(attempt, max, ?delay, "reconnecting");
            let mut c = cancel.clone();
            let sleep = tokio::time::sleep(delay);
            tokio::pin!(sleep);
            let mut held = Vec::new();
            loop {
                tokio::select! {
                    () = &mut sleep => break,
                    _ = c.wait_for(|v| *v) => return DisconnectReason::UserInitiated,
                    item = rx.recv() => match item {
                        Some(i) => held.extend(filter_stale(vec![i])),
                        None => return DisconnectReason::UserInitiated,
                    },
                }
            }
            if held
                .iter()
                .any(|i| matches!(i, SessionInput::Command(EngineCommand::Disconnect)))
            {
                return DisconnectReason::UserInitiated;
            }
            for i in held {
                let _ = ctx.session_tx.send(i);
            }
        }
        // Input that piled up while connecting or backing off is dropped.
        if drain_stale(ctx, rx) {
            return DisconnectReason::UserInitiated;
        }

        let desktop = match &state.wanted_display {
            Some(DisplayRequest::Resize { width, height, .. }) => {
                clamp_desktop(u32::from(*width), u32::from(*height))
            }
            _ => initial,
        };
        let result = connect::connect(ConnectArgs {
            ctx,
            pending,
            cancel: cancel.clone(),
            creds: &creds,
            target: target.clone(),
            cookie: state.cookie.clone(),
            desktop,
        })
        .await;

        let est = match result {
            Ok(e) => e,
            Err(ConnectError::Cancelled) => return DisconnectReason::UserInitiated,
            Err(e @ (ConnectError::CertificateRejected | ConnectError::Auth(_))) => {
                return e.into_reason();
            }
            Err(e) if !ever_connected => return e.into_reason(),
            Err(e) => {
                warn!("reconnect attempt {attempt} failed: {e}");
                last_lost = e.to_string();
                attempt += 1;
                continue;
            }
        };

        let was_reconnect = attempt > 0;
        attempt = 0;
        let first_connect = !ever_connected;
        ever_connected = true;
        let size = est.result.desktop_size;
        // A redirect (or consumed password cookie) applies to one connection only.
        target = original_target.clone();
        creds = base_creds.clone();
        if drain_stale(ctx, rx) {
            return DisconnectReason::UserInitiated;
        }
        let connected_at = Instant::now();
        let _ = ctx
            .events
            .send(EngineEvent::Connected {
                width: size.width,
                height: size.height,
                session_id: state.session_id,
                server_name: est.host.clone(),
            })
            .await;
        // Tell the user once per connection (not per reconnect) which requested devices
        // this platform cannot redirect; nothing on Unix.
        if first_connect
            && let Some(notice) = super::devices::platform_unsupported_notice(&ctx.settings)
        {
            let _ = ctx.events.send(EngineEvent::Warning(notice)).await;
        }

        match run_session(est, ctx, rx, &mut state, was_reconnect).await {
            SessionEnd::User => return DisconnectReason::UserInitiated,
            SessionEnd::Server(r) => return r,
            SessionEnd::Redirect(pdu) => {
                if connected_at.elapsed() >= Duration::from_secs(30) {
                    redirects = 0; // a long-lived session earns a fresh redirect budget
                }
                redirects += 1;
                if redirects > 3 {
                    return DisconnectReason::Error("too many server redirections".into());
                }
                info!("server redirection received in session");
                target = target.redirected(&pdu);
                if let Some((u, d)) = target.redirect_identity.clone() {
                    creds.username = u;
                    if let Some(d) = d {
                        creds.domain = d;
                    }
                }
                state.cookie = None;
            }
            SessionEnd::Lost(msg) => {
                warn!("connection lost: {msg}");
                if !settings.autoreconnection_enabled {
                    return DisconnectReason::ConnectionLost(msg);
                }
                last_lost = msg;
                attempt = 1;
                debug!("stale input is dropped before the next session");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_defaults_and_clamp() {
        let mut s = ConnectionSettings::default();
        assert_eq!(initial_desktop(&s), (1024, 768));
        s.desktop_width = Some(1920);
        s.desktop_height = Some(1080);
        assert_eq!(initial_desktop(&s), (1920, 1080));
        s.desktop_width = Some(100_000);
        s.desktop_height = Some(0);
        assert_eq!(initial_desktop(&s), (8192, 768));
    }

    #[test]
    fn credential_prompt_rules() {
        let mut s = ConnectionSettings::default();
        assert!(needs_credentials(&s, None), "nothing known: prompt");
        s.username = "bob".into();
        assert!(needs_credentials(&s, None), "username only: prompt");
        let user_only = Credentials {
            username: "bob".into(),
            ..Credentials::default()
        };
        assert!(needs_credentials(&s, Some(&user_only)));
        let with_pw = Credentials {
            password: Some(String::new()),
            ..user_only.clone()
        };
        assert!(!needs_credentials(&s, Some(&with_pw)));
        let with_pin = Credentials {
            smartcard_pin: Some("1".into()),
            ..user_only
        };
        assert!(!needs_credentials(&s, Some(&with_pin)));
    }

    #[test]
    fn stale_input_filter() {
        use crate::engine::MouseButton;
        let c = |c| SessionInput::Command(c);
        let items = vec![
            c(EngineCommand::Key {
                scancode: 1,
                extended: false,
                pressed: true,
            }),
            c(EngineCommand::Unicode {
                ch: 'a',
                pressed: true,
            }),
            c(EngineCommand::MouseMove { x: 1, y: 2 }),
            c(EngineCommand::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            }),
            c(EngineCommand::Wheel {
                vertical: true,
                units: 120,
            }),
            c(EngineCommand::SyncLocks {
                scroll: false,
                num: true,
                caps: false,
                kana: false,
            }),
            c(EngineCommand::ReleaseAllKeys),
            c(EngineCommand::Resize {
                width: 800,
                height: 600,
                scale_percent: 100,
                physical_mm: None,
            }),
            c(EngineCommand::MonitorLayout(vec![])),
            c(EngineCommand::RefreshScreen),
            c(EngineCommand::Disconnect),
        ];
        let kept = filter_stale(items);
        assert_eq!(kept.len(), 4);
        assert!(matches!(
            kept[0],
            SessionInput::Command(EngineCommand::Resize { .. })
        ));
        assert!(matches!(
            kept[3],
            SessionInput::Command(EngineCommand::Disconnect)
        ));
    }
}
