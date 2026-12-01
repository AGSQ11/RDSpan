//! Command router: answers to trust and credential prompts must reach the code that
//! is blocked waiting for them even though the session loop is not running yet
//! (or is busy), so one task owns the UI command receiver for the engine's lifetime.
//! It resolves pending prompts, raises the cancel flag on `Disconnect`, and forwards
//! everything else to the session queue.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot, watch};

use super::channels::SessionInput;
use super::{EngineCommand, EngineEvent};
use crate::settings::Credentials;

/// The user's answer to a trust prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrustAnswer {
    /// Connect to the server.
    pub accept: bool,
    /// Save the fingerprint in the trust store.
    pub remember: bool,
}

impl TrustAnswer {
    /// Rejection (also what a cancelled or abandoned prompt yields).
    pub const REJECT: Self = Self {
        accept: false,
        remember: false,
    };
}

enum Waiter {
    Trust(oneshot::Sender<TrustAnswer>),
    Creds(oneshot::Sender<Option<Credentials>>),
}

#[derive(Default)]
struct Inner {
    waiters: HashMap<u64, Waiter>,
    /// Set by `cancel_all`; later requests are refused immediately.
    cancelled: bool,
    /// Total time spent with a prompt outstanding (finished prompts).
    prompt_total: Duration,
    /// Outstanding prompt count and when the first one started.
    active: u32,
    active_since: Option<Instant>,
}

/// Registry of outstanding prompts.
#[derive(Default)]
pub struct Pending {
    next_id: AtomicU64,
    inner: Mutex<Inner>,
}

/// Uppercase, colon separated SHA-256 of a DER certificate (`AB:CD:...`).
pub fn fingerprint_sha256(der: &[u8]) -> String {
    let digest = Sha256::digest(der);
    let mut s = String::with_capacity(digest.len() * 3);
    for (i, b) in digest.iter().enumerate() {
        if i > 0 {
            s.push(':');
        }
        s.push_str(&format!("{b:02X}"));
    }
    s
}

/// Send an event from a synchronous (blocking) context: retry `try_send` until there
/// is room, the receiver is gone, or `give_up` returns true.
pub fn send_blocking(
    events: &mpsc::Sender<EngineEvent>,
    mut ev: EngineEvent,
    give_up: impl Fn() -> bool,
) -> bool {
    loop {
        match events.try_send(ev) {
            Ok(()) => return true,
            Err(mpsc::error::TrySendError::Closed(_)) => return false,
            Err(mpsc::error::TrySendError::Full(e)) => {
                if give_up() {
                    return false;
                }
                ev = e;
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

impl Pending {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn fresh_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn is_cancelled(&self) -> bool {
        self.lock().cancelled
    }

    /// Register a waiter unless cancelled (checked under the lock, so a concurrent
    /// `cancel_all` cannot be missed). Returns the id, starting the prompt clock.
    fn register(&self, w: Waiter) -> Option<u64> {
        let id = self.fresh_id();
        let mut g = self.lock();
        if g.cancelled {
            return None;
        }
        g.waiters.insert(id, w);
        if g.active == 0 {
            g.active_since = Some(Instant::now());
        }
        g.active += 1;
        Some(id)
    }

    fn finish(&self, id: u64) {
        let mut g = self.lock();
        g.waiters.remove(&id);
        g.active = g.active.saturating_sub(1);
        if g.active == 0
            && let Some(t) = g.active_since.take()
        {
            g.prompt_total += t.elapsed();
        }
    }

    /// Total time spent waiting for the user so far (finished plus outstanding prompts).
    /// The connect timeout is extended by this amount.
    pub fn prompt_time(&self) -> Duration {
        let g = self.lock();
        g.prompt_total + g.active_since.map_or(Duration::ZERO, |t| t.elapsed())
    }

    /// Ask the UI whether to trust `der` and block the calling thread for the answer.
    /// Returns [`TrustAnswer::REJECT`] when the engine is cancelled or the UI goes away.
    pub fn request_trust_blocking(
        &self,
        events: &mpsc::Sender<EngineEvent>,
        host: &str,
        der: &[u8],
        reason: &str,
    ) -> TrustAnswer {
        let (tx, rx) = oneshot::channel();
        let Some(id) = self.register(Waiter::Trust(tx)) else {
            return TrustAnswer::REJECT;
        };
        let ev = EngineEvent::TrustRequest {
            request_id: id,
            host: host.to_owned(),
            der: der.to_vec(),
            fingerprint_sha256: fingerprint_sha256(der),
            reason: reason.to_owned(),
        };
        if !send_blocking(events, ev, || self.is_cancelled()) {
            self.finish(id);
            return TrustAnswer::REJECT;
        }
        let answer = rx.blocking_recv().unwrap_or(TrustAnswer::REJECT);
        self.finish(id);
        answer
    }

    /// Ask the UI for credentials; `None` when cancelled.
    pub async fn request_credentials(
        &self,
        events: &mpsc::Sender<EngineEvent>,
        reason: &str,
    ) -> Option<Credentials> {
        let (tx, rx) = oneshot::channel();
        let id = self.register(Waiter::Creds(tx))?;
        let ev = EngineEvent::CredentialsRequest {
            request_id: id,
            reason: reason.to_owned(),
        };
        if events.send(ev).await.is_err() {
            self.finish(id);
            return None;
        }
        let r = rx.await.unwrap_or(None);
        self.finish(id);
        r
    }

    /// Ask the UI for the RD Gateway credentials; `None` when cancelled.
    pub async fn request_gateway_credentials(
        &self,
        events: &mpsc::Sender<EngineEvent>,
        gateway: &str,
        reason: &str,
    ) -> Option<Credentials> {
        let (tx, rx) = oneshot::channel();
        let id = self.register(Waiter::Creds(tx))?;
        let ev = EngineEvent::GatewayCredentialsRequest {
            request_id: id,
            gateway: gateway.to_owned(),
            reason: reason.to_owned(),
        };
        if events.send(ev).await.is_err() {
            self.finish(id);
            return None;
        }
        let r = rx.await.unwrap_or(None);
        self.finish(id);
        r
    }

    /// Deliver a trust decision. Unknown ids are ignored.
    pub fn resolve_trust(&self, id: u64, answer: TrustAnswer) {
        let w = self.lock().waiters.remove(&id);
        if let Some(Waiter::Trust(tx)) = w {
            let _ = tx.send(answer);
        }
    }

    /// Deliver a credentials reply. Unknown ids are ignored.
    pub fn resolve_credentials(&self, id: u64, creds: Option<Credentials>) {
        let w = self.lock().waiters.remove(&id);
        if let Some(Waiter::Creds(tx)) = w {
            let _ = tx.send(creds);
        }
    }

    /// Cancel: drop every waiter (they observe rejection / `None`) and refuse new requests.
    pub fn cancel_all(&self) {
        let mut g = self.lock();
        g.cancelled = true;
        g.waiters.clear();
    }
}

/// Start the router task. Returns the pending-prompt registry and the cancel flag
/// (set to `true` on `Disconnect` or when the UI drops its sender).
pub fn start(
    mut cmd_rx: mpsc::UnboundedReceiver<EngineCommand>,
    session_tx: mpsc::UnboundedSender<SessionInput>,
) -> (Arc<Pending>, watch::Receiver<bool>) {
    let pending = Arc::new(Pending::default());
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let p = Arc::clone(&pending);
    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                EngineCommand::TrustDecision {
                    request_id,
                    accept,
                    remember,
                } => p.resolve_trust(request_id, TrustAnswer { accept, remember }),
                EngineCommand::CredentialsReply {
                    request_id,
                    credentials,
                }
                | EngineCommand::GatewayCredentialsReply {
                    request_id,
                    credentials,
                } => {
                    p.resolve_credentials(request_id, credentials);
                }
                EngineCommand::Disconnect => {
                    let _ = cancel_tx.send(true);
                    p.cancel_all();
                    let _ = session_tx.send(SessionInput::Command(EngineCommand::Disconnect));
                }
                other => {
                    let _ = session_tx.send(SessionInput::Command(other));
                }
            }
        }
        // UI dropped its sender: behave like Disconnect.
        let _ = cancel_tx.send(true);
        p.cancel_all();
        let _ = session_tx.send(SessionInput::Command(EngineCommand::Disconnect));
    });
    (pending, cancel_rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_format() {
        let f = fingerprint_sha256(b"");
        assert_eq!(
            f,
            "E3:B0:C4:42:98:FC:1C:14:9A:FB:F4:C8:99:6F:B9:24:27:AE:41:E4:64:9B:93:4C:A4:95:99:1B:78:52:B8:55"
        );
    }

    fn wait_event(erx: &mut mpsc::Receiver<EngineEvent>) -> EngineEvent {
        loop {
            if let Ok(ev) = erx.try_recv() {
                return ev;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn trust_roundtrip_and_cancel() {
        let p = Arc::new(Pending::default());
        let (etx, mut erx) = mpsc::channel(8);
        let p2 = Arc::clone(&p);
        let t = std::thread::spawn(move || p2.request_trust_blocking(&etx, "h", b"der", "r"));
        let EngineEvent::TrustRequest {
            request_id,
            fingerprint_sha256,
            ..
        } = wait_event(&mut erx)
        else {
            panic!("wrong event")
        };
        assert_eq!(fingerprint_sha256.len(), 32 * 3 - 1);
        std::thread::sleep(Duration::from_millis(30));
        assert!(
            p.prompt_time() >= Duration::from_millis(20),
            "prompt clock runs"
        );
        p.resolve_trust(
            request_id,
            TrustAnswer {
                accept: true,
                remember: true,
            },
        );
        assert_eq!(
            t.join().unwrap(),
            TrustAnswer {
                accept: true,
                remember: true
            }
        );
        let after = p.prompt_time();
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(
            p.prompt_time(),
            after,
            "clock stopped with no prompt outstanding"
        );

        // cancel_all makes a blocked request reject
        let (etx, mut erx) = mpsc::channel(8);
        let p3 = Arc::clone(&p);
        let t = std::thread::spawn(move || p3.request_trust_blocking(&etx, "h", b"der", "r"));
        wait_event(&mut erx);
        p.cancel_all();
        assert_eq!(t.join().unwrap(), TrustAnswer::REJECT);
    }

    #[tokio::test]
    async fn requests_after_cancel_are_refused() {
        let p = Pending::default();
        p.cancel_all();
        let (etx, mut erx) = mpsc::channel(8);
        assert_eq!(
            p.request_trust_blocking(&etx, "h", b"d", "r"),
            TrustAnswer::REJECT
        );
        assert!(p.request_credentials(&etx, "r").await.is_none());
        assert!(
            erx.try_recv().is_err(),
            "no prompt may be shown after cancel"
        );
    }

    #[test]
    fn send_blocking_gives_up() {
        let (etx, _erx) = mpsc::channel(1);
        assert!(send_blocking(&etx, EngineEvent::Status("a".into()), || {
            false
        }));
        assert!(!send_blocking(
            &etx,
            EngineEvent::Status("b".into()),
            || true
        ));
    }

    #[tokio::test]
    async fn router_resolves_and_forwards() {
        let (ctx_tx, ctx_rx) = mpsc::unbounded_channel();
        let (stx, mut srx) = mpsc::unbounded_channel();
        let (pending, cancel) = start(ctx_rx, stx);
        let (etx, mut erx) = mpsc::channel(8);

        let pend = Arc::clone(&pending);
        let h = tokio::spawn(async move { pend.request_credentials(&etx, "need").await });
        let Some(EngineEvent::CredentialsRequest { request_id, .. }) = erx.recv().await else {
            panic!()
        };
        ctx_tx
            .send(EngineCommand::CredentialsReply {
                request_id,
                credentials: Some(Credentials {
                    username: "u".into(),
                    ..Credentials::default()
                }),
            })
            .unwrap();
        assert_eq!(h.await.unwrap().unwrap().username, "u");

        ctx_tx.send(EngineCommand::RefreshScreen).unwrap();
        assert!(matches!(
            srx.recv().await,
            Some(SessionInput::Command(EngineCommand::RefreshScreen))
        ));
        assert!(!*cancel.borrow());
        ctx_tx.send(EngineCommand::Disconnect).unwrap();
        assert!(matches!(
            srx.recv().await,
            Some(SessionInput::Command(EngineCommand::Disconnect))
        ));
        assert!(*cancel.borrow());
    }
}
