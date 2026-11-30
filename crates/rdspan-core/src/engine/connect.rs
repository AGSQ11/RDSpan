//! Connection establishment: TCP (20 s timeout), X.224 negotiation, TLS with a trust
//! callback, CredSSP, connection finalization, redirection and the NLA fallback.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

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
use super::router::{Pending, fingerprint_sha256};
use super::{DisconnectReason, EngineEvent};
use crate::settings::{AuthenticationLevel, ConnectionSettings, Credentials};

/// TCP connect timeout.
pub const TCP_TIMEOUT: Duration = Duration::from_secs(20);
/// Maximum number of consecutive server redirections followed.
const MAX_REDIRECTS: u32 = 3;

/// Framed TLS transport after a successful handshake.
pub type TlsFramed = TokioFramed<ironrdp_tls::TlsStream<TcpStream>>;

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
    /// it names, sending its load balance info (lossy UTF-8) as routing token, its session
    /// id in the cluster data and its password cookie in the Client Info.
    pub fn redirected(&self, pdu: &ServerRedirectionPdu) -> Self {
        let host = pdu
            .target_net_address
            .clone()
            .filter(|h| !h.is_empty())
            .or_else(|| pdu.target_fqdn.clone().filter(|h| !h.is_empty()))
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

/// Whether a certificate failure must be shown to the user for this authentication level.
/// Levels 0 (connect without warning) and 3 (no requirement) accept silently.
pub fn needs_trust_prompt(level: AuthenticationLevel) -> bool {
    !matches!(
        level,
        AuthenticationLevel::ConnectWithoutWarning | AuthenticationLevel::NoRequirement
    )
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

fn status(ctx: &EngineContext, msg: &str) {
    info!("{msg}");
    let _ = ctx.events.send(EngineEvent::Status(msg.to_owned()));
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
    let name = settings.kdc_proxy_name.trim();
    if name.is_empty() {
        return None;
    }
    let url = if name.contains("://") {
        name.to_owned()
    } else {
        format!("https://{name}/KdcProxy")
    };
    match KerberosConfig::new(Some(url), config::client_name()) {
        Ok(k) => Some(k),
        Err(e) => {
            warn!("ignoring invalid KDC proxy: {e}");
            None
        }
    }
}

fn classify(e: &ConnectorError, rejected: bool) -> ConnectError {
    if rejected {
        return ConnectError::CertificateRejected;
    }
    let msg = e.report().to_string();
    match e.kind() {
        ConnectorErrorKind::Credssp(_) | ConnectorErrorKind::AccessDenied => {
            ConnectError::Auth(msg)
        }
        ConnectorErrorKind::Negotiation(_) => ConnectError::Negotiation(msg),
        _ => ConnectError::Other(msg),
    }
}

enum Outcome {
    Connected(Box<Established>),
    Redirected(Box<ServerRedirectionPdu>),
}

/// Connect, following up to [`MAX_REDIRECTS`] redirections and retrying once without
/// NLA when the server refuses the negotiation and `negotiate_security_layer` is set.
pub async fn connect(args: ConnectArgs<'_>) -> Result<Established, ConnectError> {
    let settings = Arc::clone(&args.ctx.settings);
    let mut target = args.target.clone();
    let mut creds = args.creds.clone();
    let mut opts = ConfigOptions::detect(&settings, args.desktop, args.ctx.egfx);
    for _ in 0..=MAX_REDIRECTS {
        let first = guarded(&args, &target, &creds, &opts).await;
        let outcome = match first {
            Err(ConnectError::Negotiation(m))
                if opts.enable_credssp && settings.negotiate_security_layer =>
            {
                warn!("negotiation failed ({m}); retrying without NLA");
                status(args.ctx, "Falling back to TLS without NLA");
                opts.enable_credssp = false;
                guarded(&args, &target, &creds, &opts).await
            }
            other => other,
        }?;
        match outcome {
            Outcome::Connected(e) => return Ok(*e),
            Outcome::Redirected(pdu) => {
                info!(target = ?pdu.target_net_address, "following server redirection");
                status(args.ctx, "Redirecting to the remote session host...");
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

async fn attempt(
    args: &ConnectArgs<'_>,
    target: &Target,
    creds: &Credentials,
    opts: &ConfigOptions,
) -> Result<Outcome, ConnectError> {
    let ctx = args.ctx;
    let settings = &ctx.settings;
    status(ctx, "Initiating remote connection...");

    let stream = tokio::time::timeout(
        TCP_TIMEOUT,
        TcpStream::connect((target.host.as_str(), target.port)),
    )
    .await
    .map_err(|_| {
        ConnectError::Network(format!(
            "timed out connecting to {}:{}",
            target.host, target.port
        ))
    })?
    .map_err(|e| {
        ConnectError::Network(format!(
            "cannot connect to {}:{}: {e}",
            target.host, target.port
        ))
    })?;
    let _ = stream.set_nodelay(true);
    let client_addr = stream
        .local_addr()
        .map_err(|e| ConnectError::Network(e.to_string()))?;
    debug!(%client_addr, "TCP connected");

    let cfg = config::build_config(settings, creds, opts)
        .map_err(|e| ConnectError::Other(e.to_string()))?;
    if settings.administrative_session || settings.restricted_admin {
        warn!("console/admin session flags are not exposed by the connector; connecting normally");
    }
    let mut connector = ClientConnector::new(cfg, client_addr);
    channels::attach_all(&mut connector, ctx);
    if let Some(cookie) = args.cookie.clone() {
        connector = connector.with_auto_reconnect_cookie(cookie);
    }
    if let Some(lb) = target.load_balance_info.clone() {
        connector = connector.with_load_balance_info(lb);
    }
    if let Some(cluster) = target.cluster.clone() {
        connector = connector.with_cluster_data(cluster);
    }
    if let Some(pc) = target.password_cookie.clone() {
        connector = connector.with_redirection_password_cookie(pc);
    }

    let rejected = Arc::new(AtomicBool::new(false));
    let mut framed = TokioFramed::new(stream);
    let should_upgrade = ironrdp_tokio::connect_begin(&mut framed, &mut connector)
        .await
        .map_err(|e| classify(&e, false))?;

    status(ctx, "Securing remote connection...");
    let (stream, leftover) = framed.into_inner();
    let endpoint = format!("{}:{}", target.host, target.port);
    let (tls, cert) = ironrdp_tls::upgrade_with_certificate_validation_callback_for_endpoint(
        stream,
        &target.host,
        &endpoint,
        trust_callback(args, target.host.clone(), Arc::clone(&rejected)),
    )
    .await
    .map_err(|e| {
        if rejected.load(Ordering::SeqCst) {
            ConnectError::CertificateRejected
        } else {
            ConnectError::Other(format!("TLS handshake failed: {e}"))
        }
    })?;
    if let Some(n) = Some(ironrdp_tls::negotiated(&tls)) {
        info!(version = ?n.version, cipher = ?n.cipher_suite, "TLS established");
    }
    let upgraded = ironrdp_tokio::mark_as_upgraded(should_upgrade, &mut connector);
    let mut framed = TokioFramed::new_with_leftover(tls, leftover);
    let server_public_key = ironrdp_tls::extract_tls_server_public_key(&cert)
        .ok_or_else(|| ConnectError::Other("cannot extract the server public key".into()))?
        .to_owned();

    status(ctx, "Configuring remote session...");
    let outcome = ironrdp_tokio::connect_finalize(
        upgraded,
        connector,
        &mut framed,
        &mut ReqwestNetworkClient::new(),
        ServerName::new(target.host.clone()),
        server_public_key,
        kerberos_config(settings),
    )
    .await
    .map_err(|e| classify(&e, rejected.load(Ordering::SeqCst)))?;

    match outcome {
        ConnectionOutcome::Connected(result) => Ok(Outcome::Connected(Box::new(Established {
            framed,
            result,
            host: target.host.clone(),
        }))),
        ConnectionOutcome::Redirected(pdu) => Ok(Outcome::Redirected(pdu)),
    }
}

/// Synchronous TLS validation callback. It runs on a runtime worker thread, so the wait
/// for the UI answer uses `block_in_place`; the router task keeps running on the other worker.
fn trust_callback(
    args: &ConnectArgs<'_>,
    host: String,
    rejected: Arc<AtomicBool>,
) -> CertificateValidationCallback {
    let pending = Arc::clone(args.pending);
    let events = args.ctx.events.clone();
    let level = args.ctx.settings.authentication_level;
    Arc::new(move |der: &[u8], _endpoint: &str, err: &str| {
        let fp = fingerprint_sha256(der);
        if !needs_trust_prompt(level) {
            warn!(%fp, reason = err, "accepting unverified server certificate (authentication level {level:?})");
            return true;
        }
        info!(%fp, reason = err, "asking the user to trust the server certificate");
        let accept = tokio::task::block_in_place(|| {
            pending.request_trust_blocking(&events, &host, der, err)
        });
        if !accept {
            rejected.store(true, Ordering::SeqCst);
        }
        accept
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_levels() {
        assert!(!needs_trust_prompt(
            AuthenticationLevel::ConnectWithoutWarning
        ));
        assert!(!needs_trust_prompt(AuthenticationLevel::NoRequirement));
        assert!(needs_trust_prompt(AuthenticationLevel::Warn));
        assert!(needs_trust_prompt(AuthenticationLevel::DoNotConnect));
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
}
