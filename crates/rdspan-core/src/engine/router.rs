//! Command router: answers to trust and credential prompts must reach the code that
//! is blocked waiting for them even though the session loop is not running yet
//! (or is busy), so one task owns the UI command receiver for the engine's lifetime.
//! It resolves pending prompts, raises the cancel flag on `Disconnect`, and forwards
//! everything else to the session queue.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot, watch};

use super::channels::SessionInput;
use super::{EngineCommand, EngineEvent};
use crate::settings::Credentials;

enum Waiter {
    Trust(oneshot::Sender<bool>),
    Creds(oneshot::Sender<Option<Credentials>>),
}

/// Registry of outstanding prompts.
#[derive(Default)]
pub struct Pending {
    next_id: AtomicU64,
    waiters: Mutex<HashMap<u64, Waiter>>,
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

impl Pending {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Waiter>> {
        self.waiters.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn fresh_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Ask the UI whether to trust `der` and block the calling thread for the answer.
    /// Returns `false` when the engine is cancelled or the UI goes away.
    pub fn request_trust_blocking(
        &self,
        events: &mpsc::UnboundedSender<EngineEvent>,
        host: &str,
        der: &[u8],
        reason: &str,
    ) -> bool {
        let id = self.fresh_id();
        let (tx, rx) = oneshot::channel();
        self.lock().insert(id, Waiter::Trust(tx));
        let ev = EngineEvent::TrustRequest {
            request_id: id,
            host: host.to_owned(),
            der: der.to_vec(),
            fingerprint_sha256: fingerprint_sha256(der),
            reason: reason.to_owned(),
        };
        if events.send(ev).is_err() {
            self.lock().remove(&id);
            return false;
        }
        rx.blocking_recv().unwrap_or(false)
    }

    /// Ask the UI for credentials; `None` when cancelled.
    pub async fn request_credentials(
        &self,
        events: &mpsc::UnboundedSender<EngineEvent>,
        reason: &str,
    ) -> Option<Credentials> {
        let id = self.fresh_id();
        let (tx, rx) = oneshot::channel();
        self.lock().insert(id, Waiter::Creds(tx));
        if events
            .send(EngineEvent::CredentialsRequest {
                request_id: id,
                reason: reason.to_owned(),
            })
            .is_err()
        {
            self.lock().remove(&id);
            return None;
        }
        rx.await.unwrap_or(None)
    }

    /// Deliver a trust decision. Unknown ids are ignored.
    pub fn resolve_trust(&self, id: u64, accept: bool) {
        if let Some(Waiter::Trust(tx)) = self.lock().remove(&id) {
            let _ = tx.send(accept);
        }
    }

    /// Deliver a credentials reply. Unknown ids are ignored.
    pub fn resolve_credentials(&self, id: u64, creds: Option<Credentials>) {
        if let Some(Waiter::Creds(tx)) = self.lock().remove(&id) {
            let _ = tx.send(creds);
        }
    }

    /// Drop every waiter (they observe rejection / cancellation).
    pub fn cancel_all(&self) {
        self.lock().clear();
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
                    request_id, accept, ..
                } => p.resolve_trust(request_id, accept),
                EngineCommand::CredentialsReply {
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

    #[test]
    fn trust_roundtrip_and_cancel() {
        let p = Arc::new(Pending::default());
        let (etx, mut erx) = mpsc::unbounded_channel();
        let p2 = Arc::clone(&p);
        let t = std::thread::spawn(move || p2.request_trust_blocking(&etx, "h", b"der", "r"));
        let ev = loop {
            if let Ok(ev) = erx.try_recv() {
                break ev;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        let EngineEvent::TrustRequest {
            request_id,
            fingerprint_sha256,
            ..
        } = ev
        else {
            panic!("wrong event")
        };
        assert_eq!(fingerprint_sha256.len(), 32 * 3 - 1);
        p.resolve_trust(request_id, true);
        assert!(t.join().unwrap());

        // cancel_all makes a blocked request reject
        let (etx, mut erx) = mpsc::unbounded_channel();
        let p3 = Arc::clone(&p);
        let t = std::thread::spawn(move || p3.request_trust_blocking(&etx, "h", b"der", "r"));
        while erx.try_recv().is_err() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        p.cancel_all();
        assert!(!t.join().unwrap());
    }

    #[tokio::test]
    async fn router_resolves_and_forwards() {
        let (ctx_tx, ctx_rx) = mpsc::unbounded_channel();
        let (stx, mut srx) = mpsc::unbounded_channel();
        let (pending, cancel) = start(ctx_rx, stx);
        let (etx, mut erx) = mpsc::unbounded_channel();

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
