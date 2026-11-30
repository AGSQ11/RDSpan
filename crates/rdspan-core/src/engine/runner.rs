//! Engine orchestration: credentials, connect, session, redirection, auto-reconnect.

use std::sync::Arc;

use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use super::channels::{EngineContext, SessionInput};
use super::config::DEFAULT_DESKTOP;
use super::connect::{self, ConnectArgs, ConnectError, Target};
use super::reconnect;
use super::router::{self, Pending};
use super::session::{DisplayRequest, SessionEnd, SessionState, run_session};
use super::{DisconnectReason, EngineCommand, EngineEvent};
use crate::settings::{ConnectionSettings, Credentials};

/// Desktop size from the settings (clamped to u16), or the placeholder.
pub fn initial_desktop(s: &ConnectionSettings) -> (u16, u16) {
    let clamp = |v: Option<u32>, d: u16| {
        v.and_then(|v| u16::try_from(v).ok())
            .filter(|v| *v > 0)
            .unwrap_or(d)
    };
    (
        clamp(s.desktop_width, DEFAULT_DESKTOP.0),
        clamp(s.desktop_height, DEFAULT_DESKTOP.1),
    )
}

/// Whether the engine must ask the UI for credentials before connecting.
pub fn needs_credentials(s: &ConnectionSettings, creds: Option<&Credentials>) -> bool {
    creds.is_none() && (s.prompt_for_credentials || s.username.is_empty())
}

/// Entry point of the engine task. Emits exactly one final `Disconnected`.
pub async fn run(
    settings: ConnectionSettings,
    credentials: Option<Credentials>,
    events: mpsc::UnboundedSender<EngineEvent>,
    cmd_rx: mpsc::UnboundedReceiver<EngineCommand>,
) {
    let (session_tx, mut session_rx) = mpsc::unbounded_channel();
    let (pending, cancel) = router::start(cmd_rx, session_tx.clone());
    let ctx = EngineContext {
        egfx: EngineContext::egfx_allowed(&settings),
        settings: Arc::new(settings),
        events,
        session_tx,
    };
    let reason = drive(&ctx, credentials, &pending, cancel, &mut session_rx).await;
    info!(%reason, "engine finished");
    let _ = ctx.events.send(EngineEvent::Disconnected(reason));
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

    let initial = initial_desktop(&settings);
    let max = reconnect::max_retries(settings.autoreconnect_max_retries);
    let mut state = SessionState::default();
    let mut target = Target::from_settings(&settings);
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
            let _ = ctx.events.send(EngineEvent::Reconnecting { attempt, max });
            let delay = reconnect::backoff_delay(attempt);
            info!(attempt, max, ?delay, "reconnecting");
            let mut c = cancel.clone();
            tokio::select! {
                () = tokio::time::sleep(delay) => {}
                _ = c.wait_for(|v| *v) => return DisconnectReason::UserInitiated,
            }
        }

        let desktop = match &state.wanted_display {
            Some(DisplayRequest::Resize { width, height, .. }) => (*width, *height),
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
        ever_connected = true;
        let size = est.result.desktop_size;
        let _ = ctx.events.send(EngineEvent::Connected {
            width: size.width,
            height: size.height,
            session_id: state.session_id,
            server_name: est.host.clone(),
        });

        match run_session(est, ctx, rx, &mut state, was_reconnect).await {
            SessionEnd::User => return DisconnectReason::UserInitiated,
            SessionEnd::Server(r) => return r,
            SessionEnd::Redirect(pdu) => {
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
                // Drop stale input; a queued Disconnect ends the engine.
                while let Ok(item) = rx.try_recv() {
                    if matches!(item, SessionInput::Command(EngineCommand::Disconnect)) {
                        return DisconnectReason::UserInitiated;
                    }
                }
                debug!("input queue drained before reconnect");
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
        assert_eq!(initial_desktop(&s), (1024, 768));
    }

    #[test]
    fn credential_prompt_rules() {
        let mut s = ConnectionSettings::default();
        assert!(needs_credentials(&s, None), "no username -> prompt");
        s.username = "bob".into();
        assert!(!needs_credentials(&s, None));
        s.prompt_for_credentials = true;
        assert!(needs_credentials(&s, None));
        assert!(!needs_credentials(&s, Some(&Credentials::default())));
    }
}
