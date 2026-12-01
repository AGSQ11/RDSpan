//! Connection establishment: name resolution and TCP, X.224 negotiation, TLS with a trust
//! policy, CredSSP, connection finalization and redirection.
//!
//! Certificate validation uses rustls with the system root store (`CertificateValidation::Strict`).
//! A certificate that validates normally is accepted without any prompt. Anything
//! else (self-signed, wrong name) goes through [`trust_outcome`]. Note: if the system
//! root store is empty or unreadable, validation fails for every server and the user
//! is prompted for each unknown certificate (TLS fails before any prompt only when the
//! handshake itself cannot proceed, for example on protocol errors).

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ironrdp_connector::credssp::KerberosConfig;
use ironrdp_connector::{
    ClientConnector, ConnectionOutcome, ConnectionResult, ConnectorError, ConnectorErrorKind,
    ServerName,
};
use ironrdp_pdu::gcc::{ClientClusterData, RedirectionFlags, RedirectionVersion};
use ironrdp_pdu::rdp::server_redirection::ServerRedirectionPdu;
use ironrdp_pdu::rdp::session_info::ServerAutoReconnect;
use ironrdp_tls::CertificateValidationCallback;
use ironrdp_tokio::TokioFramed;
use ironrdp_tokio::reqwest::ReqwestNetworkClient;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use super::channels::{self, EngineContext};
use super::config::{self, ConfigOptions};
use super::gateway::{self, Transport};
use super::router::Pending;
use super::{DisconnectReason, EngineEvent};
use crate::settings::{AuthenticationLevel, ConnectionSettings, Credentials};
use crate::trust::{PIN_REASON_PREFIX, Trust, TrustDecisionKind, TrustStore, decide};

/// Overall TCP connect budget (all addresses).
pub const TCP_TIMEOUT: Duration = Duration::from_secs(20);
/// Per-address TCP connect timeout.
pub const TCP_PER_ADDRESS: Duration = Duration::from_secs(5);
/// Limit for X.224 through finalization, extended by the time spent in UI prompts.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);
/// Maximum number of consecutive server redirections followed.
const MAX_REDIRECTS: u32 = 3;

/// Framed TLS transport after a successful handshake.
pub type TlsFramed = TokioFramed<ironrdp_tls::TlsStream<Transport>>;

/// A connected session ready for the active stage.
pub struct Established {
    /// Framed transport (leftover bytes preserved).
    pub framed: TlsFramed,
    /// Connector output.
    pub result: ConnectionResult,
    /// Host the session is connected to (after redirection).
    pub host: String,
}

/// Why connecting failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectError {
    /// `Disconnect` arrived while connecting.
    Cancelled,
    /// The user rejected the server certificate.
    CertificateRejected,
    /// Logon / CredSSP failure.
    Auth(String),
    /// Socket level failure or timeout.
    Network(String),
    /// The server refused the offered security protocols.
    Negotiation(String),
    /// Anything else.
    Other(String),
}

impl ConnectError {
    /// UI-facing reason.
    pub fn into_reason(self) -> DisconnectReason {
        match self {
            Self::Cancelled => DisconnectReason::UserInitiated,
            Self::CertificateRejected => DisconnectReason::CertificateRejected,
            Self::Auth(m) => DisconnectReason::AuthenticationFailed(m),
            Self::Network(m) => DisconnectReason::ConnectionLost(m),
            Self::Negotiation(m) | Self::Other(m) => DisconnectReason::Error(m),
        }
    }
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("cancelled"),
            Self::CertificateRejected => f.write_str("certificate rejected"),
            Self::Auth(m) | Self::Network(m) | Self::Negotiation(m) | Self::Other(m) => {
                f.write_str(m)
            }
        }
    }
}

/// Where to connect, including state carried over from a server redirection.
#[derive(Debug, Clone, Default)]
pub struct Target {
    /// Host name or address.
    pub host: String,
    /// TCP port.
    pub port: u16,
    /// Opaque load balance info for the X.224 request.
    pub load_balance_info: Option<String>,
    /// Cluster data for a redirected connection.
    pub cluster: Option<ClientClusterData>,
    /// Password cookie from a redirection PDU.
    pub password_cookie: Option<Vec<u8>>,
    /// Username/domain supplied by a redirection PDU.
    pub redirect_identity: Option<(String, Option<String>)>,
}

impl Target {
    /// Initial target from settings (`full_address` / `server_port`, `load_balance_info`).
    pub fn from_settings(s: &ConnectionSettings) -> Self {
        let (host, port) = config::parse_address(&s.full_address, s.server_port);
        Self {
            host,
            port,
            load_balance_info: (!s.load_balance_info.is_empty())
                .then(|| s.load_balance_info.clone()),
            ..Self::default()
        }
    }

    /// Follow a Server Redirection PDU ([MS-RDPBCGR] 2.2.13.1): reconnect to the target
    /// it names (its FQDN, else its IP address), sending its load balance info (lossy UTF-8) as routing token, its session
    /// id in the cluster data and its password cookie in the Client Info.
    pub fn redirected(&self, pdu: &ServerRedirectionPdu) -> Self {
        // The FQDN is preferred: it is what the certificate and the Kerberos SPN name.
        let host = pdu
            .target_fqdn
            .clone()
            .filter(|h| !h.is_empty())
            .or_else(|| pdu.target_net_address.clone().filter(|h| !h.is_empty()))
            .unwrap_or_else(|| self.host.clone());
        Self {
            host,
            port: self.port,
            load_balance_info: pdu.load_balance_info.as_ref().map(|b| {
                String::from_utf8_lossy(b)
                    .trim_end_matches(['\r', '\n', '\0'])
                    .to_owned()
            }),
            cluster: Some(ClientClusterData {
                flags: RedirectionFlags::REDIRECTION_SUPPORTED
                    | RedirectionFlags::REDIRECTED_SESSION_FIELD_VALID,
                redirection_version: RedirectionVersion::V4,
                redirected_session_id: pdu.session_id,
            }),
            password_cookie: pdu.password.clone(),
            redirect_identity: pdu.username.clone().map(|u| (u, pdu.domain.clone())),
        }
    }
}

/// Inputs for [`connect`].
pub struct ConnectArgs<'a> {
    /// Shared context (settings, event channel).
    pub ctx: &'a EngineContext,
    /// Prompt registry.
    pub pending: &'a Arc<Pending>,
    /// Cancel flag from the router.
    pub cancel: watch::Receiver<bool>,
    /// Logon credentials.
    pub creds: &'a Credentials,
    /// Where to connect.
    pub target: Target,
    /// Latest auto-reconnect cookie.
    pub cookie: Option<ServerAutoReconnect>,
    /// Requested desktop size.
    pub desktop: (u16, u16),
}

async fn status(ctx: &EngineContext, msg: &str) {
    info!("{msg}");
    let _ = ctx.events.send(EngineEvent::Status(msg.to_owned())).await;
}

async fn cancelled(mut rx: watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

fn kerberos_config(settings: &ConnectionSettings) -> Option<KerberosConfig> {
    let url = super::gateway::kdc_proxy_url(settings)?;
    match KerberosConfig::new(Some(url), config::client_name()) {
        Ok(k) => Some(k),
        Err(e) => {
            warn!("ignoring invalid KDC proxy: {e}");
            None
        }
    }
}

fn classify(e: &ConnectorError, flags: &TlsFlags) -> ConnectError {
    if flags.rejected.load(Ordering::SeqCst) {
        return ConnectError::CertificateRejected;
    }
    let msg = e.report().to_string();
    if let Some(m) = strict_nla_message(&msg) {
        return ConnectError::Other(m);
    }
    match e.kind() {
        ConnectorErrorKind::Credssp(_) | ConnectorErrorKind::AccessDenied => {
            ConnectError::Auth(msg)
        }
        ConnectorErrorKind::Negotiation(_) => ConnectError::Negotiation(msg),
        _ => ConnectError::Other(msg),
    }
}

/// Clear message for the connector's "client advertised HYBRID ..., but server selected SSL"
/// failure, which only happens in strict mode (NLA required, TLS not offered).
pub fn strict_nla_message(connector_error: &str) -> Option<String> {
    (connector_error.contains("client advertised") && connector_error.contains("server selected SSL"))
        .then(|| {
            "The server does not support Network Level Authentication and negotiation is disabled (strict mode)."
                .to_owned()
        })
}

/// Status and warning text when CredSSP was offered but the server chose TLS only.
pub const NLA_DOWNGRADE_STATUS: &str =
    "Network Level Authentication is not in use; the password will be sent inside TLS";

/// True when CredSSP/NLA was offered (loose mode) and the server selected SSL only, so
/// the connector will not run CredSSP. Call right after the TLS upgrade is marked done.
fn nla_downgraded(settings: &ConnectionSettings, connector: &ClientConnector) -> bool {
    let (_, offered_credssp) = config::security_policy(settings);
    offered_credssp && !connector.should_perform_credssp() && !connector.should_perform_entra_auth()
}

enum Outcome {
    Connected(Box<Established>),
    Redirected(Box<ServerRedirectionPdu>),
}

/// Connect, following up to `MAX_REDIRECTS` (3) redirections. The security policy comes
/// from the settings only (see [`config::security_policy`]); there is no retry with a
/// weaker policy.
pub async fn connect(args: ConnectArgs<'_>) -> Result<Established, ConnectError> {
    let settings = Arc::clone(&args.ctx.settings);
    let mut target = args.target.clone();
    let mut creds = args.creds.clone();
    let mut opts = ConfigOptions::detect(&settings, args.desktop, args.ctx.egfx);
    opts.monitors = args.ctx.monitors.to_vec();
    for _ in 0..=MAX_REDIRECTS {
        match guarded(&args, &target, &creds, &opts).await? {
            Outcome::Connected(e) => return Ok(*e),
            Outcome::Redirected(pdu) => {
                info!(target = ?pdu.target_net_address, "following server redirection");
                status(args.ctx, "Redirecting to the remote session host...").await;
                target = target.redirected(&pdu);
                if let Some((u, d)) = target.redirect_identity.clone() {
                    creds.username = u;
                    if let Some(d) = d {
                        creds.domain = d;
                    }
                }
            }
        }
    }
    Err(ConnectError::Other("too many server redirections".into()))
}

async fn guarded(
    args: &ConnectArgs<'_>,
    target: &Target,
    creds: &Credentials,
    opts: &ConfigOptions,
) -> Result<Outcome, ConnectError> {
    tokio::select! {
        r = attempt(args, target, creds, opts) => r,
        () = cancelled(args.cancel.clone()) => Err(ConnectError::Cancelled),
    }
}

/// Order addresses so that families alternate, starting with the family of the first
/// resolved address (Happy-Eyeballs-lite, but sequential).
pub fn interleave(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let Some(first) = addrs.first() else {
        return addrs;
    };
    let first_is_v6 = first.is_ipv6();
    let (mut a, mut b): (Vec<_>, Vec<_>) =
        addrs.into_iter().partition(|x| x.is_ipv6() == first_is_v6);
    a.reverse();
    b.reverse();
    let mut out = Vec::with_capacity(a.len() + b.len());
    loop {
        match (a.pop(), b.pop()) {
            (None, None) => break,
            (x, y) => {
                out.extend(x);
                out.extend(y);
            }
        }
    }
    out
}

/// Keepalive 30 s / 10 s x3 and `TCP_USER_TIMEOUT` 45 s, plus `TCP_NODELAY`, so a dead
/// peer is noticed in under a minute instead of hours.
fn tune_socket(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
    let sock = socket2::SockRef::from(stream);
    let ka = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(30))
        .with_interval(Duration::from_secs(10))
        .with_retries(3);
    if let Err(e) = sock.set_tcp_keepalive(&ka) {
        warn!("cannot set TCP keepalive: {e}");
    }
    #[cfg(target_os = "linux")]
    if let Err(e) = sock.set_tcp_user_timeout(Some(Duration::from_secs(45))) {
        warn!("cannot set TCP_USER_TIMEOUT: {e}");
    }
}

/// Resolve and connect. Worst case before giving up: 20 s for name resolution plus 20 s
/// of sequential TCP attempts (5 s per address), i.e. 40 s, then the 60 s handshake limit.
async fn tcp_connect(host: &str, port: u16) -> Result<TcpStream, ConnectError> {
    let net = |m: String| ConnectError::Network(m);
    let addrs: Vec<SocketAddr> =
        tokio::time::timeout(TCP_TIMEOUT, tokio::net::lookup_host((host, port)))
            .await
            .map_err(|_| net(format!("timed out resolving {host}")))?
            .map_err(|e| net(format!("cannot resolve {host}: {e}")))?
            .collect();
    if addrs.is_empty() {
        return Err(net(format!("{host} has no addresses")));
    }
    let deadline = Instant::now() + TCP_TIMEOUT;
    let mut last = format!("timed out connecting to {host}:{port}");
    for addr in interleave(addrs) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match tokio::time::timeout(left.min(TCP_PER_ADDRESS), TcpStream::connect(addr)).await {
            Ok(Ok(s)) => {
                tune_socket(&s);
                return Ok(s);
            }
            Ok(Err(e)) => last = format!("cannot connect to {addr}: {e}"),
            Err(_) => last = format!("timed out connecting to {addr}"),
        }
        debug!("{last}");
    }
    Err(net(last))
}

/// Run `fut` with a `limit` that is extended by the time the UI spent in prompts
/// (`pending.prompt_time()`), so a user thinking about a certificate cannot time out
/// the handshake. `None` on timeout.
pub async fn with_prompt_pause<T>(
    pending: &Pending,
    limit: Duration,
    fut: impl Future<Output = T>,
) -> Option<T> {
    let start = Instant::now();
    // Prompt time already accumulated before this call must not extend this budget.
    let base = pending.prompt_time();
    let extra = || pending.prompt_time().saturating_sub(base);
    tokio::pin!(fut);
    loop {
        let deadline = start + limit + extra();
        tokio::select! {
            r = &mut fut => return Some(r),
            () = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                if Instant::now() >= start + limit + extra() {
                    return None;
                }
            }
        }
    }
}

/// What the trust policy decided for a certificate that failed normal validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustOutcome {
    /// Connect.
    Accept,
    /// Refuse without asking (authentication level 1, pinned certificate changed).
    Reject,
    /// Authentication level 1, host not pinned: ask, and proceed only when the
    /// answer is accept plus remember (see [`decide`]).
    Pin {
        /// Text for `TrustRequest::reason`, starting with [`PIN_REASON_PREFIX`].
        reason: String,
    },
    /// Ask the user, with this reason text.
    Ask {
        /// Text for `TrustRequest::reason`.
        reason: String,
    },
}

/// `host:port` key as used in the trust store (IPv6 hosts bracketed).
pub fn trust_key(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Apply the authentication level and the trust store to a presented certificate.
/// Only level 0 (connect without warning) skips the lookup. `validation_error` is the
/// TLS error text shown to the user.
pub fn trust_outcome(
    level: AuthenticationLevel,
    store: &TrustStore,
    host_port: &str,
    fingerprint: &str,
    validation_error: &str,
) -> TrustOutcome {
    if level == AuthenticationLevel::ConnectWithoutWarning {
        return TrustOutcome::Accept;
    }
    let trust = store.lookup(host_port, fingerprint);
    // Show both fingerprints in the store's format (`sha256:` + lowercase hex).
    let fingerprint = &format!(
        "sha256:{}",
        fingerprint.replace(':', "").to_ascii_lowercase()
    );
    match decide(level, &trust) {
        TrustDecisionKind::Accept => TrustOutcome::Accept,
        TrustDecisionKind::Reject => TrustOutcome::Reject,
        TrustDecisionKind::PinRequired => TrustOutcome::Pin {
            reason: format!("{PIN_REASON_PREFIX} {validation_error}"),
        },
        TrustDecisionKind::AskUser { warn_mismatch } => {
            let reason = match (&trust, warn_mismatch) {
                (Trust::Mismatch { stored }, true) => format!(
                    "WARNING: the certificate changed since it was last trusted; stored fingerprint {stored}, presented {fingerprint}. {validation_error}"
                ),
                _ => validation_error.to_owned(),
            };
            TrustOutcome::Ask { reason }
        }
    }
}

/// Message emitted when level 1 refuses an untrusted certificate.
pub const POLICY_REJECT_TEXT: &str = "authentication level 1: the certificate is not trusted and the policy does not allow prompting";

#[derive(Default)]
struct TlsFlags {
    rejected: AtomicBool,
    policy_reject: AtomicBool,
}

/// Refusal text for `/restrictedAdmin` and `/remoteGuard`.
pub const RESTRICTED_UNSUPPORTED: &str = "Restricted Admin and Remote Credential Guard are not supported by this client; disable the option to connect with password delegation";

async fn attempt(
    args: &ConnectArgs<'_>,
    target: &Target,
    creds: &Credentials,
    opts: &ConfigOptions,
) -> Result<Outcome, ConnectError> {
    let ctx = args.ctx;
    let settings = &ctx.settings;
    status(ctx, "Initiating remote connection...").await;

    // The connector exposes no X.224 RequestFlags for these, so the password would be
    // delegated to the server although the user asked for it not to be: refuse.
    if settings.restricted_admin || settings.remote_guard {
        let _ = ctx
            .events
            .send(EngineEvent::Warning(RESTRICTED_UNSUPPORTED.to_owned()))
            .await;
        return Err(ConnectError::Other(RESTRICTED_UNSUPPORTED.to_owned()));
    }

    // Direct TCP or an RD Gateway tunnel, depending on the gateway settings.
    let (stream, client_addr) =
        gateway::open_transport(args, target, creds, tcp_connect(&target.host, target.port))
            .await?;
    debug!(%client_addr, transport = stream.kind(), "transport connected");

    let cfg = config::build_config(settings, creds, opts)
        .map_err(|e| ConnectError::Other(e.to_string()))?;
    let mut connector = ClientConnector::new(cfg, client_addr);
    channels::attach_all(&mut connector, ctx);
    if let Some(cookie) = args.cookie.clone() {
        connector = connector.with_auto_reconnect_cookie(cookie);
    }
    if let Some(lb) = target.load_balance_info.clone() {
        connector = connector.with_load_balance_info(lb);
    }
    // `/admin` (console session): the FreeRDP technique is cluster data with
    // REDIRECTED_SESSION_FIELD_VALID and session id 0. A redirect target replaces it.
    let cluster = match (&target.cluster, settings.administrative_session) {
        (Some(c), _) => Some(c.clone()),
        (None, true) => {
            info!("requesting console session");
            Some(ClientClusterData {
                flags: RedirectionFlags::REDIRECTION_SUPPORTED
                    | RedirectionFlags::REDIRECTED_SESSION_FIELD_VALID,
                redirection_version: RedirectionVersion::V4,
                redirected_session_id: 0,
            })
        }
        (None, false) => None,
    };
    if let Some(cluster) = cluster {
        connector = connector.with_cluster_data(cluster);
    }
    if let Some(pc) = target.password_cookie.clone() {
        connector = connector.with_redirection_password_cookie(pc);
    }

    let flags = Arc::new(TlsFlags::default());
    let result = with_prompt_pause(
        args.pending,
        HANDSHAKE_TIMEOUT,
        handshake(args, target, connector, stream, &flags),
    )
    .await
    .unwrap_or_else(|| {
        Err(ConnectError::Network(
            "the connection handshake timed out".into(),
        ))
    });
    if matches!(result, Err(ConnectError::CertificateRejected))
        && flags.policy_reject.load(Ordering::SeqCst)
    {
        let _ = ctx
            .events
            .send(EngineEvent::Error(POLICY_REJECT_TEXT.into()))
            .await;
    }
    result
}

async fn handshake(
    args: &ConnectArgs<'_>,
    target: &Target,
    mut connector: ClientConnector,
    stream: Transport,
    flags: &Arc<TlsFlags>,
) -> Result<Outcome, ConnectError> {
    let ctx = args.ctx;
    let mut framed = TokioFramed::new(stream);
    let should_upgrade = ironrdp_tokio::connect_begin(&mut framed, &mut connector)
        .await
        .map_err(|e| classify(&e, flags))?;

    status(ctx, "Securing remote connection...").await;
    let (stream, leftover) = framed.into_inner();
    let endpoint = format!("{}:{}", target.host, target.port);
    let (tls, cert) = ironrdp_tls::upgrade_with_certificate_validation_callback_for_endpoint(
        stream,
        &target.host,
        &endpoint,
        trust_callback(args, target, Arc::clone(flags)),
    )
    .await
    .map_err(|e| {
        if flags.rejected.load(Ordering::SeqCst) {
            ConnectError::CertificateRejected
        } else {
            ConnectError::Other(format!("TLS handshake failed: {e}"))
        }
    })?;
    let n = ironrdp_tls::negotiated(&tls);
    info!(version = ?n.version, cipher = ?n.cipher_suite, "TLS established");
    let upgraded = ironrdp_tokio::mark_as_upgraded(should_upgrade, &mut connector);
    if nla_downgraded(&ctx.settings, &connector) {
        status(ctx, NLA_DOWNGRADE_STATUS).await;
        let _ = ctx
            .events
            .send(EngineEvent::Warning(NLA_DOWNGRADE_STATUS.to_owned()))
            .await;
    }
    let mut framed = TokioFramed::new_with_leftover(tls, leftover);
    let server_public_key = ironrdp_tls::extract_tls_server_public_key(&cert)
        .ok_or_else(|| ConnectError::Other("cannot extract the server public key".into()))?
        .to_owned();

    status(ctx, "Configuring remote session...").await;
    let outcome = ironrdp_tokio::connect_finalize(
        upgraded,
        connector,
        &mut framed,
        &mut ReqwestNetworkClient::new(),
        ServerName::new(target.host.clone()),
        server_public_key,
        kerberos_config(&ctx.settings),
    )
    .await
    .map_err(|e| classify(&e, flags))?;

    match outcome {
        ConnectionOutcome::Connected(result) => Ok(Outcome::Connected(Box::new(Established {
            framed,
            result,
            host: target.host.clone(),
        }))),
        ConnectionOutcome::Redirected(pdu) => Ok(Outcome::Redirected(pdu)),
    }
}

/// Synchronous TLS validation callback (called only when normal validation failed).
/// Policy lives here: [`trust_outcome`] with the persistent [`TrustStore`]; the UI is
/// only asked when the policy says so, and a "remember" answer is saved here. The wait
/// for the UI uses `block_in_place`; the router task keeps running on the other worker.
fn trust_callback(
    args: &ConnectArgs<'_>,
    target: &Target,
    flags: Arc<TlsFlags>,
) -> CertificateValidationCallback {
    let host_port = trust_key(&target.host, target.port);
    gateway::make_trust_callback(
        Arc::clone(args.pending),
        args.ctx.events.clone(),
        args.ctx.settings.authentication_level,
        target.host.clone(),
        host_port,
        "",
        TrustStore::open_default,
        move |policy| {
            if policy {
                flags.policy_reject.store(true, Ordering::SeqCst);
            }
            flags.rejected.store(true, Ordering::SeqCst);
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trust::TrustStore;

    const FP: &str = "16:66:F0:C1:88:A6:38:91:51:E4:52:2A:12:62:03:AE:51:6C:11:8B:C6:48:71:4F:24:6D:FA:69:3F:41:69:B1";
    const FP2: &str = "AA:66:F0:C1:88:A6:38:91:51:E4:52:2A:12:62:03:AE:51:6C:11:8B:C6:48:71:4F:24:6D:FA:69:3F:41:69:B1";

    fn temp_store(name: &str) -> TrustStore {
        let p = std::env::temp_dir().join(format!("rdspan-trust-{name}-{}", std::process::id()));
        let _ = std::fs::remove_file(&p);
        TrustStore::open(p)
    }

    #[test]
    fn trust_policy_matrix() {
        use AuthenticationLevel::*;
        let store = temp_store("matrix");
        let hp = trust_key("srv.example", 3389);
        // unknown host
        assert_eq!(
            trust_outcome(ConnectWithoutWarning, &store, &hp, FP, "e"),
            TrustOutcome::Accept
        );
        let TrustOutcome::Pin { reason } = trust_outcome(DoNotConnect, &store, &hp, FP, "e") else {
            panic!("level 1, unknown host: expected Pin")
        };
        assert!(
            reason.starts_with(PIN_REASON_PREFIX) && reason.ends_with(" e"),
            "{reason}"
        );
        assert_eq!(
            trust_outcome(Warn, &store, &hp, FP, "e"),
            TrustOutcome::Ask { reason: "e".into() }
        );
        assert_eq!(
            trust_outcome(NoRequirement, &store, &hp, FP, "e"),
            TrustOutcome::Ask { reason: "e".into() }
        );
        // pinned: all levels accept
        store.remember(&hp, FP).unwrap();
        for l in [ConnectWithoutWarning, DoNotConnect, Warn, NoRequirement] {
            assert_eq!(
                trust_outcome(l, &store, &hp, FP, "e"),
                TrustOutcome::Accept,
                "{l:?}"
            );
        }
        // changed certificate: level 0 still connects, 1 rejects, 2/3 ask with a warning
        assert_eq!(
            trust_outcome(ConnectWithoutWarning, &store, &hp, FP2, "e"),
            TrustOutcome::Accept
        );
        assert_eq!(
            trust_outcome(DoNotConnect, &store, &hp, FP2, "e"),
            TrustOutcome::Reject
        );
        for l in [Warn, NoRequirement] {
            let TrustOutcome::Ask { reason } = trust_outcome(l, &store, &hp, FP2, "bad name")
            else {
                panic!("expected Ask")
            };
            assert!(reason.starts_with("WARNING: the certificate changed since it was last trusted; stored fingerprint sha256:"), "{reason}");
            assert!(reason.ends_with("bad name"));
        }
        let _ = std::fs::remove_file(store.path().unwrap());
    }

    #[test]
    fn trust_keys() {
        assert_eq!(trust_key("h", 3390), "h:3390");
        assert_eq!(trust_key("::1", 3389), "[::1]:3389");
    }

    #[test]
    fn target_from_settings() {
        let s = ConnectionSettings {
            full_address: "srv.example:3390".into(),
            load_balance_info: "tsv://x".into(),
            ..ConnectionSettings::default()
        };
        let t = Target::from_settings(&s);
        assert_eq!((t.host.as_str(), t.port), ("srv.example", 3390));
        assert_eq!(t.load_balance_info.as_deref(), Some("tsv://x"));
        let s = ConnectionSettings {
            full_address: "h".into(),
            server_port: 4000,
            ..ConnectionSettings::default()
        };
        assert_eq!(Target::from_settings(&s).port, 4000);
    }

    #[test]
    fn error_reasons() {
        assert_eq!(
            ConnectError::Cancelled.into_reason(),
            DisconnectReason::UserInitiated
        );
        assert_eq!(
            ConnectError::CertificateRejected.into_reason(),
            DisconnectReason::CertificateRejected
        );
        assert!(matches!(
            ConnectError::Auth("x".into()).into_reason(),
            DisconnectReason::AuthenticationFailed(_)
        ));
        assert!(matches!(
            ConnectError::Network("x".into()).into_reason(),
            DisconnectReason::ConnectionLost(_)
        ));
        assert!(matches!(
            ConnectError::Negotiation("x".into()).into_reason(),
            DisconnectReason::Error(_)
        ));
    }

    #[test]
    fn redirection_prefers_fqdn_over_ip() {
        let base = Target {
            host: "gw.example".into(),
            port: 3390,
            ..Target::default()
        };
        let mut pdu = ServerRedirectionPdu {
            target_net_address: Some("10.0.0.5".into()),
            target_fqdn: Some("host5.corp.example".into()),
            ..Default::default()
        };
        let t = base.redirected(&pdu);
        assert_eq!((t.host.as_str(), t.port), ("host5.corp.example", 3390));
        pdu.target_fqdn = Some(String::new());
        assert_eq!(base.redirected(&pdu).host, "10.0.0.5");
        pdu.target_net_address = None;
        assert_eq!(base.redirected(&pdu).host, "gw.example");
    }

    #[test]
    fn kerberos_only_with_kdc_proxy() {
        let mut s = ConnectionSettings::default();
        assert!(kerberos_config(&s).is_none());
        s.kdc_proxy_name = "kdc.example.com".into();
        let k = kerberos_config(&s).unwrap();
        assert_eq!(
            k.kdc_proxy_url.unwrap().as_str(),
            "https://kdc.example.com/KdcProxy"
        );
    }

    #[test]
    fn address_interleaving() {
        let a = |s: &str| s.parse::<SocketAddr>().unwrap();
        let out = interleave(vec![
            a("[::1]:1"),
            a("[::2]:1"),
            a("1.1.1.1:1"),
            a("2.2.2.2:1"),
            a("[::3]:1"),
        ]);
        let s: Vec<String> = out.iter().map(ToString::to_string).collect();
        assert_eq!(
            s,
            ["[::1]:1", "1.1.1.1:1", "[::2]:1", "2.2.2.2:1", "[::3]:1"]
        );
        let out = interleave(vec![a("1.1.1.1:1"), a("[::1]:1")]);
        assert!(out[0].is_ipv4() && out[1].is_ipv6());
        assert!(interleave(vec![]).is_empty());
    }

    #[test]
    fn strict_nla_error_is_explained() {
        let raw =
            "[Initiation] reason: client advertised HYBRID | HYBRID_EX, but server selected SSL";
        let m = strict_nla_message(raw).unwrap();
        assert!(m.contains("does not support Network Level Authentication"));
        assert!(strict_nla_message("something else").is_none());
    }

    #[tokio::test]
    async fn earlier_prompts_do_not_extend_the_budget() {
        let p = Pending::default();
        // a finished prompt of ~60 ms before the handshake starts
        let (etx, mut erx) = tokio::sync::mpsc::channel(4);
        let p = std::sync::Arc::new(p);
        let p2 = std::sync::Arc::clone(&p);
        let t = std::thread::spawn(move || p2.request_trust_blocking(&etx, "h", b"d", "r"));
        let Some(EngineEvent::TrustRequest { request_id, .. }) = erx.recv().await else {
            panic!()
        };
        tokio::time::sleep(Duration::from_millis(60)).await;
        p.resolve_trust(request_id, crate::engine::router::TrustAnswer::REJECT);
        t.join().unwrap();
        assert!(p.prompt_time() >= Duration::from_millis(50));
        let start = Instant::now();
        let r = with_prompt_pause(&p, Duration::from_millis(50), async {
            tokio::time::sleep(Duration::from_millis(400)).await;
        })
        .await;
        assert!(r.is_none());
        assert!(
            start.elapsed() < Duration::from_millis(200),
            "old prompt time must not count: {:?}",
            start.elapsed()
        );
    }

    #[tokio::test]
    async fn handshake_timeout_and_pause() {
        let p = Pending::default();
        let r = with_prompt_pause(&p, Duration::from_millis(80), async {
            tokio::time::sleep(Duration::from_millis(400)).await;
        })
        .await;
        assert!(r.is_none(), "times out without a prompt");
        let r = with_prompt_pause(&p, Duration::from_millis(300), async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            7
        })
        .await;
        assert_eq!(r, Some(7));
    }
}
