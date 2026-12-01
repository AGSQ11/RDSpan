//! Remote Desktop Gateway (MS-TSGU) support: the connection policy ([`GatewayPlan`]),
//! the tunnel transport ([`Transport`], [`connect_gateway`]) and error mapping.
//!
//! # Policy (mstsc "Advanced" tab, "Connect from anywhere")
//!
//! | `gatewayprofileusagemethod` | `gatewayusagemethod` | plan |
//! |---|---|---|
//! | any | any, but `gatewayhostname` empty | [`GatewayPlan::Direct`] |
//! | 0 (automatic detection, group policy; none here) | any | `Direct` |
//! | 1 (explicit settings) | 0 never, 3 default profile, 4 none | `Direct` |
//! | 1 | 1 always | [`GatewayPlan::Gateway`] |
//! | 1 | 2 bypass for local / detect | [`GatewayPlan::BypassLocalThenGateway`] (direct TCP for 5 s, then the gateway) |
//!
//! The gateway logon uses the same credentials as the remote computer when
//! `promptcredentialonce` is set and a password is known, otherwise the UI is asked
//! through [`EngineEvent::GatewayCredentialsRequest`]. Smart card gateway logon is not
//! implemented and fails with a clear error when the gateway would be used.
//!
//! # Transport
//!
//! [`connect_gateway`] opens the tunnel with `ironrdp-mstsgu`: [`GwClient`] (HTTPS
//! WebSocket first, then legacy dual-channel HTTP, both chosen inside the crate), and
//! when the gateway answers 400/404/405/501 to those, RPC-over-HTTP ([`RpchStream`]).
//! `HTTPS_PROXY` / `NO_PROXY` are honoured by the crate. The tunnel is wrapped in
//! [`Transport`], which feeds the same `TokioFramed` / TLS / CredSSP path as a direct
//! `TcpStream`; the RDP TLS handshake inside the tunnel uses the RDP host name.
//!
//! The gateway's own TLS certificate is validated strictly (system roots); anything
//! else goes through the same trust policy and prompt as the RDP host, keyed by
//! `gateway-host:port` in the trust store.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use ironrdp_mstsgu::{GwClient, GwConnectTarget, GwErrorKind, RpchStream};
use ironrdp_tls::{CertificateValidation, CertificateValidationCallback};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use super::connect::{
    ConnectArgs, ConnectError, Target, TrustOutcome, trust_key, trust_outcome, with_prompt_pause,
};
use super::router::{Pending, fingerprint_sha256};
use super::{EngineEvent, config};
use crate::settings::{
    AuthenticationLevel, ConnectionSettings, Credentials, GatewayCredentialsSource,
    GatewayUsageMethod,
};
use crate::trust::TrustStore;

/// How long the direct attempt of [`GatewayPlan::BypassLocalThenGateway`] may take.
pub const BYPASS_DIRECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Budget for opening the tunnel (extended by the time spent in UI prompts).
pub const GATEWAY_TIMEOUT: Duration = Duration::from_secs(60);
/// Default RD Gateway port.
pub const DEFAULT_GATEWAY_PORT: u16 = 443;

/// Why the gateway could not be used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GatewayError {
    /// `gatewayhostname` is not a valid `host[:port]`.
    #[error("invalid RD Gateway address: {0}")]
    InvalidEndpoint(String),
    /// A requested feature is not implemented.
    #[error("{0}")]
    Unsupported(String),
    /// The gateway refused the logon or the policy (HTTP 401/403, access denied codes).
    #[error("RD Gateway {gateway}: authentication failed: {detail}")]
    Auth {
        /// `host:port` of the gateway.
        gateway: String,
        /// Underlying error text.
        detail: String,
    },
    /// The user (or the policy) rejected the gateway certificate.
    #[error("the certificate of RD Gateway {gateway} was rejected")]
    CertificateRejected {
        /// `host:port` of the gateway.
        gateway: String,
    },
    /// Socket, TLS or protocol failure.
    #[error("cannot connect through RD Gateway {gateway}: {detail}")]
    Network {
        /// `host:port` of the gateway.
        gateway: String,
        /// Underlying error text.
        detail: String,
    },
    /// Any other gateway refusal (policy, consent declined, ...).
    #[error("RD Gateway {gateway}: {detail}")]
    Other {
        /// `host:port` of the gateway.
        gateway: String,
        /// Underlying error text.
        detail: String,
    },
    /// The user cancelled the credentials prompt or disconnected.
    #[error("cancelled")]
    Cancelled,
}

impl GatewayError {
    /// The engine-level error for this failure (and from there the UI's
    /// `DisconnectReason`: auth failures map to `AuthenticationFailed`, socket
    /// problems to `ConnectionLost`, the rest to `Error`).
    pub fn into_connect_error(self) -> ConnectError {
        match self {
            Self::Cancelled => ConnectError::Cancelled,
            Self::CertificateRejected { .. } => ConnectError::CertificateRejected,
            Self::Auth { .. } => ConnectError::Auth(self.to_string()),
            Self::Network { .. } => ConnectError::Network(self.to_string()),
            Self::InvalidEndpoint(_) | Self::Unsupported(_) | Self::Other { .. } => {
                ConnectError::Other(self.to_string())
            }
        }
    }
}

/// Classify a crate error by its kind. `text` is the full error report.
pub fn classify_error(gateway: &str, kind: &GwErrorKind, text: &str) -> GatewayError {
    let g = gateway.to_owned();
    let detail = text.to_owned();
    match kind {
        GwErrorKind::HttpStatus(401 | 403 | 407) => GatewayError::Auth { gateway: g, detail },
        GwErrorKind::GatewayCode(code) if gateway_code_is_auth(*code) => {
            GatewayError::Auth { gateway: g, detail }
        }
        GwErrorKind::UnsupportedFeature | GwErrorKind::UnsupportedExtendedAuthentication(_) => {
            GatewayError::Unsupported(format!("RD Gateway {gateway}: {text}"))
        }
        GwErrorKind::Connect | GwErrorKind::PacketEof | GwErrorKind::HttpStatus(_) => {
            GatewayError::Network { gateway: g, detail }
        }
        GwErrorKind::Custom if custom_is_network(text) => {
            GatewayError::Network { gateway: g, detail }
        }
        _ => GatewayError::Other { gateway: g, detail },
    }
}

/// `Custom` crate errors that are really TLS / transport failures.
fn custom_is_network(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    t.starts_with("tls connect") || t.contains("handshake")
}

/// HRESULT / Win32 codes from MS-TSGU that mean "not allowed / bad logon".
pub fn gateway_code_is_auth(code: u32) -> bool {
    if code == 0x8009_030C {
        return true; // SEC_E_LOGON_DENIED
    }
    if code >> 16 != 0 && code >> 16 != 0x8007 {
        return false;
    }
    matches!(
        code & 0xFFFF,
        0x0005 // ERROR_ACCESS_DENIED
        | 0x59DA // E_PROXY_RAP_ACCESSDENIED
        | 0x59DB // E_PROXY_NAP_ACCESSDENIED
        | 0x59ED // E_PROXY_QUARANTINE_ACCESSDENIED
        | 0x59F8 // E_PROXY_COOKIE_AUTHENTICATION_ACCESS_DENIED
        | 0x59F9 // E_PROXY_UNSUPPORTED_AUTHENTICATION_METHOD
    )
}

/// Whether a failed [`GwClient`] attempt justifies trying RPC-over-HTTP: the gateway
/// answered the RDG HTTP methods with "not found / not allowed / not implemented".
pub fn rpch_fallback_allowed(kind: &GwErrorKind) -> bool {
    matches!(kind, GwErrorKind::HttpStatus(400 | 404 | 405 | 501))
}

/// A parsed `host[:port]` gateway address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayEndpoint {
    /// Host name or IP literal, without brackets.
    pub host: String,
    /// TCP port (default 443).
    pub port: u16,
}

impl GatewayEndpoint {
    /// Parse `host`, `host:port`, `[v6]`, `[v6]:port` or a bare IPv6 literal.
    /// A leading `https://` and a trailing `/` are tolerated.
    pub fn parse(input: &str) -> Result<Self, GatewayError> {
        let bad = |m: &str| GatewayError::InvalidEndpoint(format!("{input:?}: {m}"));
        let s = input.trim();
        let s = s.strip_prefix("https://").unwrap_or(s);
        let s = s.trim_end_matches('/');
        if s.contains('@') {
            return Err(bad("user information (user@) is not allowed"));
        }
        if s.contains(['/', '?', '#']) {
            return Err(bad("a path, query or fragment is not allowed"));
        }
        if s.is_empty() {
            return Err(bad("empty"));
        }
        let port = |p: &str| match p.parse::<u16>() {
            Ok(p) if p != 0 => Ok(p),
            _ => Err(bad("invalid port")),
        };
        if let Some(rest) = s.strip_prefix('[') {
            let (host, tail) = rest
                .split_once(']')
                .ok_or_else(|| bad("unclosed bracket"))?;
            if host.is_empty() {
                return Err(bad("empty address in brackets"));
            }
            let port = match tail {
                "" => DEFAULT_GATEWAY_PORT,
                t => port(t.strip_prefix(':').ok_or_else(|| bad("junk after ]"))?)?,
            };
            return Ok(Self {
                host: host.to_owned(),
                port,
            });
        }
        let (host, port) = match s.matches(':').count() {
            0 => (s, DEFAULT_GATEWAY_PORT),
            1 => {
                let (h, p) = s.split_once(':').unwrap_or((s, ""));
                (h, port(p)?)
            }
            _ => (s, DEFAULT_GATEWAY_PORT), // bare IPv6 literal
        };
        if host.is_empty() || host.contains(char::is_whitespace) {
            return Err(bad("invalid host"));
        }
        Ok(Self {
            host: host.to_owned(),
            port,
        })
    }

    /// `host:port` with IPv6 literals bracketed: the form `ironrdp-mstsgu` expects and
    /// the key used in the trust store.
    pub fn authority(&self) -> String {
        trust_key(&self.host, self.port)
    }
}

/// Which credentials the gateway logon uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatewayAuth {
    /// NTLM / Negotiate with a password (`gatewaycredentialssource` 0).
    Password,
    /// Smart card (1). Not implemented.
    SmartCard,
    /// Ask at connect time (4, and the values 2, 3, 5 which have no separate UI here).
    AskLater,
}

impl GatewayAuth {
    fn from_source(s: GatewayCredentialsSource) -> Self {
        match s {
            GatewayCredentialsSource::NtlmPassword => Self::Password,
            GatewayCredentialsSource::SmartCard => Self::SmartCard,
            GatewayCredentialsSource::CurrentUser
            | GatewayCredentialsSource::Prompt
            | GatewayCredentialsSource::AskLater
            | GatewayCredentialsSource::Cookie => Self::AskLater,
        }
    }
}

/// How the engine reaches the remote computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatewayPlan {
    /// Plain TCP to the RDP host.
    Direct,
    /// Always tunnel through the gateway.
    Gateway {
        /// Where the gateway listens.
        endpoint: GatewayEndpoint,
        /// Credential source.
        auth: GatewayAuth,
        /// `promptcredentialonce`: the logon credentials also serve the gateway.
        use_remote_creds: bool,
    },
    /// Try a direct connection for [`BYPASS_DIRECT_TIMEOUT`], then the gateway.
    BypassLocalThenGateway {
        /// Where the gateway listens.
        endpoint: GatewayEndpoint,
        /// Credential source.
        auth: GatewayAuth,
        /// `promptcredentialonce`: the logon credentials also serve the gateway.
        use_remote_creds: bool,
    },
}

impl GatewayPlan {
    /// Decide the transport from the settings (see the module docs for the matrix).
    /// `target_host` is currently unused (reserved for local-address detection).
    pub fn from_settings(s: &ConnectionSettings, target_host: &str) -> Result<Self, GatewayError> {
        let host = s.gateway_hostname.trim();
        if host.is_empty() {
            return Ok(Self::Direct);
        }
        // gatewayprofileusagemethod is deliberately ignored: third-party .rdp files omit it
        // and FreeRDP decides on the usage method alone; usage 3 (policy) has no policy here.
        let _ = target_host;
        let bypass = match s.gateway_usage_method {
            GatewayUsageMethod::Never
            | GatewayUsageMethod::DefaultSettings
            | GatewayUsageMethod::BypassLocal => return Ok(Self::Direct),
            GatewayUsageMethod::Always => false,
            GatewayUsageMethod::AutoDetect => true,
        };
        let endpoint = GatewayEndpoint::parse(host)?;
        let auth = GatewayAuth::from_source(s.gateway_credentials_source);
        let use_remote_creds = s.prompt_credential_once;
        Ok(if bypass {
            Self::BypassLocalThenGateway {
                endpoint,
                auth,
                use_remote_creds,
            }
        } else {
            Self::Gateway {
                endpoint,
                auth,
                use_remote_creds,
            }
        })
    }

    /// The gateway endpoint, when the plan can use one.
    pub fn endpoint(&self) -> Option<&GatewayEndpoint> {
        match self {
            Self::Direct => None,
            Self::Gateway { endpoint, .. } | Self::BypassLocalThenGateway { endpoint, .. } => {
                Some(endpoint)
            }
        }
    }
}

/// URL of the KDC proxy for the CredSSP Kerberos exchange, if one is configured:
/// `kdcproxyname` (a host or a URL), else the gateway itself when `rdgiskdcproxy` is set.
pub fn kdc_proxy_url(s: &ConnectionSettings) -> Option<String> {
    let name = s.kdc_proxy_name.trim();
    if !name.is_empty() {
        return Some(if name.contains("://") {
            name.to_owned()
        } else {
            format!("https://{name}/KdcProxy")
        });
    }
    if s.rdg_is_kdc_proxy {
        let ep = GatewayEndpoint::parse(&s.gateway_hostname).ok()?;
        let host = if ep.host.contains(':') {
            format!("[{}]", ep.host)
        } else {
            ep.host.clone()
        };
        return Some(if ep.port == DEFAULT_GATEWAY_PORT {
            format!("https://{host}/KdcProxy")
        } else {
            format!("https://{host}:{}/KdcProxy", ep.port)
        });
    }
    None
}

/// What to do about gateway credentials.
#[derive(Debug, Clone, PartialEq)]
pub enum GatewayCredentialsChoice {
    /// Use the remote computer's logon credentials for the gateway too.
    Reuse,
    /// Ask the UI.
    Prompt,
}

/// `promptcredentialonce` semantics: reuse the logon credentials when asked to and a
/// password is available; otherwise prompt.
pub fn credentials_choice(use_remote_creds: bool, logon: &Credentials) -> GatewayCredentialsChoice {
    if use_remote_creds && logon.password.is_some() {
        GatewayCredentialsChoice::Reuse
    } else {
        GatewayCredentialsChoice::Prompt
    }
}

/// `DOMAIN\user` for the crate's `gw_user` (which has no separate domain field); a name
/// that already carries a domain (`\` or `@`) is passed through.
pub fn gateway_user(c: &Credentials) -> String {
    if c.domain.is_empty() || c.username.contains(['\\', '@']) {
        c.username.clone()
    } else {
        format!("{}\\{}", c.domain, c.username)
    }
}

/// Byte stream to the RDP host: a direct socket or one of the gateway tunnels.
pub enum Transport {
    /// Direct TCP.
    Tcp(TcpStream),
    /// MS-TSGU over HTTPS (WebSocket or legacy HTTP).
    Gateway(Box<GwClient>),
    /// MS-TSGU over RPC-over-HTTP.
    Rpch(Box<RpchStream>),
}

impl Transport {
    /// Short name for logs.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Tcp(_) => "direct TCP",
            Self::Gateway(_) => "RD Gateway (HTTPS WebSocket/HTTP)",
            Self::Rpch(_) => "RD Gateway (RPC-over-HTTP)",
        }
    }
}

impl AsyncRead for Transport {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_read(cx, buf),
            Self::Gateway(s) => Pin::new(&mut **s).poll_read(cx, buf),
            Self::Rpch(s) => Pin::new(&mut **s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Transport {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_write(cx, buf),
            Self::Gateway(s) => Pin::new(&mut **s).poll_write(cx, buf),
            Self::Rpch(s) => Pin::new(&mut **s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_flush(cx),
            Self::Gateway(s) => Pin::new(&mut **s).poll_flush(cx),
            Self::Rpch(s) => Pin::new(&mut **s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_shutdown(cx),
            Self::Gateway(s) => Pin::new(&mut **s).poll_shutdown(cx),
            Self::Rpch(s) => Pin::new(&mut **s).poll_shutdown(cx),
        }
    }
}

/// Handles for talking to the user while connecting.
pub struct GatewayPrompt<'a> {
    /// Prompt registry (router).
    pub pending: &'a Arc<Pending>,
    /// Engine -> UI events.
    pub events: &'a mpsc::Sender<EngineEvent>,
    /// `authentication level:i` (applies to the gateway certificate as well).
    pub level: AuthenticationLevel,
}

#[derive(Default)]
struct CertFlags {
    rejected: AtomicBool,
}

/// Trust callback for the gateway certificate (called only when strict validation
/// failed), keyed by `gateway-host:port`; see [`make_trust_callback`].
fn gateway_trust_callback(
    prompt: &GatewayPrompt<'_>,
    endpoint: &GatewayEndpoint,
    flags: Arc<CertFlags>,
) -> CertificateValidationCallback {
    make_trust_callback(
        Arc::clone(prompt.pending),
        prompt.events.clone(),
        prompt.level,
        endpoint.host.clone(),
        endpoint.authority(),
        "RD Gateway server certificate: ",
        TrustStore::open_default,
        move |_policy| flags.rejected.store(true, Ordering::SeqCst),
    )
}

/// The engine's certificate trust policy as a rustls validation callback: apply
/// [`trust_outcome`] with the store from `open_store`, ask the UI when the policy says
/// so and save a "remember" answer. The user's answer is memoised per fingerprint for
/// the lifetime of the callback, so several transports tried in one connect (WebSocket,
/// legacy HTTP, RPC) never prompt twice for the same certificate. `on_reject(policy)` is
/// called on a refusal; `policy` is true when authentication level 1 refused without
/// asking. `err_prefix` is prepended to the TLS error shown to the user. The wait for
/// the UI uses `block_in_place`, so a multi-thread runtime is required.
#[allow(clippy::too_many_arguments)]
pub(super) fn make_trust_callback(
    pending: Arc<Pending>,
    events: mpsc::Sender<EngineEvent>,
    level: AuthenticationLevel,
    host: String,
    key: String,
    err_prefix: &'static str,
    open_store: impl Fn() -> TrustStore + Send + Sync + 'static,
    on_reject: impl Fn(bool) + Send + Sync + 'static,
) -> CertificateValidationCallback {
    let memo: Mutex<HashMap<String, bool>> = Mutex::new(HashMap::new());
    Arc::new(move |der: &[u8], _endpoint: &str, err: &str| {
        let fp = fingerprint_sha256(der);
        if let Some(v) = memo.lock().unwrap_or_else(|e| e.into_inner()).get(&fp) {
            debug!(%fp, %key, accepted = *v, "reusing the earlier certificate decision");
            if !*v {
                on_reject(false);
            }
            return *v;
        }
        let store = open_store();
        let err = format!("{err_prefix}{err}");
        let accepted = match trust_outcome(level, &store, &key, &fp, &err) {
            TrustOutcome::Accept => {
                info!(%fp, %key, reason = %err, "accepting server certificate");
                true
            }
            TrustOutcome::Reject => {
                warn!(%fp, %key, "rejecting untrusted server certificate (authentication level 1)");
                on_reject(true);
                false
            }
            TrustOutcome::Pin { reason } => {
                info!(%fp, %key, "asking the user to pin the server certificate (authentication level 1)");
                let answer = tokio::task::block_in_place(|| {
                    pending.request_trust_blocking(&events, &host, der, &reason)
                });
                // Accept without remember is refused: level 1 connects only to pinned certificates.
                if answer.accept && answer.remember {
                    match store.remember(&key, &fp) {
                        Ok(()) => true,
                        Err(e) => {
                            warn!("cannot pin the certificate, refusing: {e}");
                            on_reject(false);
                            false
                        }
                    }
                } else {
                    if answer.accept {
                        warn!(%key, "level 1: accepted without remembering; refusing");
                    }
                    on_reject(false);
                    false
                }
            }
            TrustOutcome::Ask { reason } => {
                info!(%fp, %key, "asking the user to trust the server certificate");
                let answer = tokio::task::block_in_place(|| {
                    pending.request_trust_blocking(&events, &host, der, &reason)
                });
                if !answer.accept {
                    on_reject(false);
                    false
                } else {
                    if answer.remember
                        && let Err(e) = store.remember(&key, &fp)
                    {
                        warn!("cannot save the certificate fingerprint: {e}");
                    }
                    true
                }
            }
        };
        memo.lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(fp, accepted);
        accepted
    })
}

/// Open the tunnel to `target` (`host`, RDP port) through the gateway of `plan`.
///
/// Returns the byte stream and the local address (for `ClientConnector::new`).
/// `logon` are the credentials for the remote computer, used for the gateway too
/// when the plan says so; otherwise the UI is asked.
///
/// # Errors
///
/// [`GatewayError`]; smart card logon yields [`GatewayError::Unsupported`] before any
/// network traffic.
pub async fn connect_gateway(
    plan: &GatewayPlan,
    logon: &Credentials,
    server: &str,
    server_port: u16,
    prompt: &GatewayPrompt<'_>,
) -> Result<(Transport, SocketAddr), GatewayError> {
    let (endpoint, auth, use_remote_creds) = match plan {
        GatewayPlan::Gateway {
            endpoint,
            auth,
            use_remote_creds,
        }
        | GatewayPlan::BypassLocalThenGateway {
            endpoint,
            auth,
            use_remote_creds,
        } => (endpoint, *auth, *use_remote_creds),
        GatewayPlan::Direct => {
            return Err(GatewayError::Other {
                gateway: String::new(),
                detail: "no RD Gateway is configured".into(),
            });
        }
    };
    let gateway = endpoint.authority();
    if auth == GatewayAuth::SmartCard {
        return Err(GatewayError::Unsupported(
            "smart card gateway logon is not implemented".into(),
        ));
    }
    let flags = Arc::new(CertFlags::default());
    let cb = gateway_trust_callback(prompt, endpoint, Arc::clone(&flags));
    let mut creds = match credentials_choice(use_remote_creds, logon) {
        GatewayCredentialsChoice::Reuse => None,
        GatewayCredentialsChoice::Prompt => Some(
            ask_credentials(
                prompt,
                &gateway,
                &format!("Enter your credentials for the RD Gateway server {gateway}."),
            )
            .await?,
        ),
    };
    let mut attempt = 1;
    loop {
        let used = creds.as_ref().unwrap_or(logon);
        let gw_target = GwConnectTarget {
            gw_endpoint: gateway.clone(),
            gw_user: gateway_user(used),
            gw_pass: used.password.clone().unwrap_or_default(),
            smart_card: None,
            server: server.to_owned(),
        };
        match open_tunnel(&gw_target, &gateway, server_port, &cb, &flags).await {
            // Only credentials the user typed are worth asking for again.
            Err(GatewayError::Auth { .. }) if creds.is_some() && attempt < MAX_AUTH_ATTEMPTS => {
                attempt += 1;
                creds = Some(
                    ask_credentials(prompt, &gateway, "The user name or password is incorrect")
                        .await?,
                );
            }
            r => return r,
        }
    }
}

/// Logon attempts with prompted credentials before giving up.
pub const MAX_AUTH_ATTEMPTS: u32 = 3;

async fn ask_credentials(
    prompt: &GatewayPrompt<'_>,
    gateway: &str,
    reason: &str,
) -> Result<Credentials, GatewayError> {
    prompt
        .pending
        .request_gateway_credentials(prompt.events, gateway, reason)
        .await
        .ok_or(GatewayError::Cancelled)
}

/// One tunnel attempt: `GwClient` (WebSocket, legacy HTTP), then RPC-over-HTTP.
async fn open_tunnel(
    gw_target: &GwConnectTarget,
    gateway: &str,
    server_port: u16,
    cb: &CertificateValidationCallback,
    flags: &Arc<CertFlags>,
) -> Result<(Transport, SocketAddr), GatewayError> {
    let gateway = gateway.to_owned();
    let gw_target = gw_target.clone();
    let client_name = config::client_name();
    let rejected = |flags: &CertFlags| flags.rejected.load(Ordering::SeqCst);

    let first = GwClient::connect_with_port_and_certificate_validation(
        &gw_target,
        &client_name,
        server_port,
        CertificateValidation::Strict,
        Some(Arc::clone(cb)),
    )
    .await;
    let first_err = match first {
        Ok((client, addr)) => {
            info!(%gateway, auth = ?client.session_authentication(), "RD Gateway tunnel established (HTTPS WebSocket/HTTP)");
            return Ok((Transport::Gateway(Box::new(client)), addr));
        }
        Err(e) => {
            if rejected(flags) {
                return Err(GatewayError::CertificateRejected { gateway });
            }
            if !rpch_fallback_allowed(e.kind()) {
                return Err(classify_error(&gateway, e.kind(), &e.report().to_string()));
            }
            warn!(%gateway, error = %e.report(), "HTTP RD Gateway transports failed; trying RPC-over-HTTP");
            classify_error(&gateway, e.kind(), &e.report().to_string())
        }
    };
    debug!(%gateway, error = %first_err, "first RD Gateway transport error");
    let rpch = spawn_rpch(
        gw_target,
        client_name,
        server_port,
        Arc::clone(cb),
        gateway.clone(),
        first_err.to_string(),
    )
    .await;
    match rpch {
        Ok((stream, addr)) => {
            info!(%gateway, "RD Gateway tunnel established (RPC-over-HTTP)");
            Ok((Transport::Rpch(Box::new(stream)), addr))
        }
        Err(_) if rejected(flags) => Err(GatewayError::CertificateRejected { gateway }),
        Err(e) => Err(e),
    }
}

/// Run the RPC-over-HTTP connect on a blocking-pool thread with `Handle::block_on`.
///
/// `RpchStream::connect_*` returns a future that rustc cannot prove `Send` in a caller
/// that is itself spawned ("implementation of `RpchStreamProvider` is not general
/// enough"), so it can neither be awaited inside the engine task nor `tokio::spawn`ed.
/// `block_on` needs no `Send`; tasks the stream spawns land on the engine runtime, and
/// the trust callback's `block_in_place` degrades to a plain blocking call on this
/// thread. Dropping the returned future cancels the attempt.
async fn spawn_rpch(
    target: GwConnectTarget,
    client_name: String,
    server_port: u16,
    cb: CertificateValidationCallback,
    gateway: String,
    first_err: String,
) -> Result<(RpchStream, SocketAddr), GatewayError> {
    let handle = tokio::runtime::Handle::current();
    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
    let gw = gateway.clone();
    let job = tokio::task::spawn_blocking(move || {
        handle.block_on(async move {
            let connect = RpchStream::connect_with_port_and_certificate_validation(
                &target,
                &client_name,
                server_port,
                CertificateValidation::Strict,
                Some(cb),
            );
            tokio::select! {
                r = connect => r.map_err(|e| {
                    let detail = format!("{} (RPC-over-HTTP); earlier: {first_err}", e.report());
                    classify_error(&gw, e.kind(), &detail)
                }),
                _ = cancel_rx => Err(GatewayError::Cancelled),
            }
        })
    });
    let r = job.await;
    drop(cancel_tx); // alive until here: dropping this future earlier cancels the attempt
    match r {
        Ok(r) => r,
        Err(e) => Err(GatewayError::Other {
            gateway,
            detail: format!("RPC-over-HTTP task failed: {e}"),
        }),
    }
}

/// Create the byte stream to the RDP host for one connection attempt, following
/// `plan`. `direct` connects a plain `TcpStream` (and tunes the socket); it is only
/// polled when the plan allows a direct connection.
pub(super) async fn open_transport<F>(
    args: &ConnectArgs<'_>,
    target: &Target,
    creds: &Credentials,
    direct: F,
) -> Result<(Transport, SocketAddr), ConnectError>
where
    F: Future<Output = Result<TcpStream, ConnectError>>,
{
    let settings = &args.ctx.settings;
    let plan = GatewayPlan::from_settings(settings, &target.host)
        .map_err(GatewayError::into_connect_error)?;
    let tcp = |s: TcpStream| -> Result<(Transport, SocketAddr), ConnectError> {
        let addr = s
            .local_addr()
            .map_err(|e| ConnectError::Network(e.to_string()))?;
        Ok((Transport::Tcp(s), addr))
    };
    match &plan {
        GatewayPlan::Direct => return tcp(direct.await?),
        GatewayPlan::BypassLocalThenGateway { .. } => {
            match tokio::time::timeout(BYPASS_DIRECT_TIMEOUT, direct).await {
                Ok(Ok(s)) => return tcp(s),
                Ok(Err(e)) => info!(error = %e, "direct connection failed; using the RD Gateway"),
                Err(_) => info!("direct connection timed out; using the RD Gateway"),
            }
        }
        GatewayPlan::Gateway { .. } => {}
    }
    let gw = plan
        .endpoint()
        .map(GatewayEndpoint::authority)
        .unwrap_or_default();
    let msg = format!("Connecting to RD Gateway server {gw}...");
    info!("{msg}");
    let _ = args.ctx.events.send(EngineEvent::Status(msg)).await;
    let prompt = GatewayPrompt {
        pending: args.pending,
        events: &args.ctx.events,
        level: settings.authentication_level,
    };
    let r = with_prompt_pause(
        args.pending,
        GATEWAY_TIMEOUT,
        connect_gateway(&plan, creds, &target.host, target.port, &prompt),
    )
    .await
    .unwrap_or_else(|| {
        Err(GatewayError::Network {
            gateway: gw.clone(),
            detail: "timed out opening the tunnel".into(),
        })
    })
    .map_err(GatewayError::into_connect_error)?;
    info!(transport = r.0.kind(), client_addr = %r.1, "transport ready");
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::GatewayCredentialsSource as Src;
    use crate::settings::GatewayUsageMethod as Use;

    fn settings(profile: u8, usage: Use, src: Src, once: bool) -> ConnectionSettings {
        ConnectionSettings {
            gateway_hostname: "gw.example.com".into(),
            gateway_profile_usage_method: profile,
            gateway_usage_method: usage,
            gateway_credentials_source: src,
            prompt_credential_once: once,
            ..ConnectionSettings::default()
        }
    }

    fn ep(host: &str, port: u16) -> GatewayEndpoint {
        GatewayEndpoint {
            host: host.into(),
            port,
        }
    }

    #[test]
    fn plan_matrix() {
        let all_usage = [
            Use::Never,
            Use::Always,
            Use::AutoDetect,
            Use::DefaultSettings,
            Use::BypassLocal,
        ];
        let all_src = [
            Src::NtlmPassword,
            Src::SmartCard,
            Src::CurrentUser,
            Src::Prompt,
            Src::AskLater,
            Src::Cookie,
        ];
        for usage in all_usage {
            for src in all_src {
                for once in [true, false] {
                    let auth = match src {
                        Src::NtlmPassword => GatewayAuth::Password,
                        Src::SmartCard => GatewayAuth::SmartCard,
                        _ => GatewayAuth::AskLater,
                    };
                    // the profile key is ignored (third-party .rdp files omit it)
                    for profile in [0u8, 1] {
                        let plan =
                            GatewayPlan::from_settings(&settings(profile, usage, src, once), "h")
                                .unwrap();
                        let want = match usage {
                            Use::Always => GatewayPlan::Gateway {
                                endpoint: ep("gw.example.com", 443),
                                auth,
                                use_remote_creds: once,
                            },
                            Use::AutoDetect => GatewayPlan::BypassLocalThenGateway {
                                endpoint: ep("gw.example.com", 443),
                                auth,
                                use_remote_creds: once,
                            },
                            _ => GatewayPlan::Direct,
                        };
                        assert_eq!(
                            plan, want,
                            "profile {profile} {usage:?} {src:?} once={once}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn no_hostname_is_direct() {
        let mut s = settings(1, Use::Always, Src::AskLater, true);
        s.gateway_hostname = "  ".into();
        assert_eq!(
            GatewayPlan::from_settings(&s, "h").unwrap(),
            GatewayPlan::Direct
        );
        assert_eq!(
            GatewayPlan::from_settings(&ConnectionSettings::default(), "h").unwrap(),
            GatewayPlan::Direct
        );
    }

    #[test]
    fn plan_endpoint_and_errors() {
        let mut s = settings(1, Use::Always, Src::AskLater, true);
        s.gateway_hostname = "gw.example.com:8443".into();
        let p = GatewayPlan::from_settings(&s, "h").unwrap();
        assert_eq!(p.endpoint(), Some(&ep("gw.example.com", 8443)));
        s.gateway_hostname = "gw:notaport".into();
        assert!(matches!(
            GatewayPlan::from_settings(&s, "h"),
            Err(GatewayError::InvalidEndpoint(_))
        ));
        // an invalid address is not an error when the gateway is not used
        s.gateway_usage_method = Use::Never;
        assert_eq!(
            GatewayPlan::from_settings(&s, "h").unwrap(),
            GatewayPlan::Direct
        );
    }

    #[test]
    fn endpoint_parsing() {
        let ok = |s: &str| GatewayEndpoint::parse(s).unwrap();
        assert_eq!(ok("gw.example.com"), ep("gw.example.com", 443));
        assert_eq!(ok(" gw.example.com:444 "), ep("gw.example.com", 444));
        assert_eq!(ok("https://gw.example.com/"), ep("gw.example.com", 443));
        assert_eq!(ok("[2001:db8::1]"), ep("2001:db8::1", 443));
        assert_eq!(ok("[2001:db8::1]:8443"), ep("2001:db8::1", 8443));
        assert_eq!(ok("2001:db8::1"), ep("2001:db8::1", 443));
        assert_eq!(ok("10.0.0.1:1").authority(), "10.0.0.1:1");
        assert_eq!(ok("[::1]:9").authority(), "[::1]:9");
        for bad in [
            "",
            " ",
            ":443",
            "gw:",
            "gw:0",
            "gw:65536",
            "[]",
            "[::1",
            "[::1]x",
            "[::1]:",
            "a b",
            "gw/path",
            "gw:443/rpc",
            "user@gw",
            "https://u:p@gw",
            "gw?x=1",
            "gw#f",
        ] {
            assert!(GatewayEndpoint::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn credentials_policy() {
        let with_pw = Credentials {
            username: "u".into(),
            domain: "D".into(),
            password: Some("p".into()),
            smartcard_pin: None,
        };
        let no_pw = Credentials {
            password: None,
            ..with_pw.clone()
        };
        assert_eq!(
            credentials_choice(true, &with_pw),
            GatewayCredentialsChoice::Reuse
        );
        assert_eq!(
            credentials_choice(true, &no_pw),
            GatewayCredentialsChoice::Prompt
        );
        assert_eq!(
            credentials_choice(false, &with_pw),
            GatewayCredentialsChoice::Prompt
        );
        assert_eq!(gateway_user(&with_pw), "D\\u");
        let upn = Credentials {
            username: "u@corp.example".into(),
            ..with_pw.clone()
        };
        assert_eq!(gateway_user(&upn), "u@corp.example");
        let dl = Credentials {
            username: "X\\u".into(),
            ..with_pw.clone()
        };
        assert_eq!(gateway_user(&dl), "X\\u");
        let nd = Credentials {
            domain: String::new(),
            ..with_pw
        };
        assert_eq!(gateway_user(&nd), "u");
    }

    #[test]
    fn kdc_proxy_urls() {
        let mut s = ConnectionSettings::default();
        assert_eq!(kdc_proxy_url(&s), None);
        s.rdg_is_kdc_proxy = true;
        assert_eq!(kdc_proxy_url(&s), None, "no gateway host");
        s.gateway_hostname = "gw.example.com".into();
        assert_eq!(
            kdc_proxy_url(&s).as_deref(),
            Some("https://gw.example.com/KdcProxy")
        );
        s.gateway_hostname = "[::1]:8443".into();
        assert_eq!(
            kdc_proxy_url(&s).as_deref(),
            Some("https://[::1]:8443/KdcProxy")
        );
        s.kdc_proxy_name = "kdc.example.com".into();
        assert_eq!(
            kdc_proxy_url(&s).as_deref(),
            Some("https://kdc.example.com/KdcProxy")
        );
        s.kdc_proxy_name = "https://k/p".into();
        assert_eq!(kdc_proxy_url(&s).as_deref(), Some("https://k/p"));
    }

    #[test]
    fn error_mapping() {
        use crate::engine::DisconnectReason as R;
        let c = |k: GwErrorKind| classify_error("gw:443", &k, "boom");
        assert!(matches!(
            c(GwErrorKind::HttpStatus(401)),
            GatewayError::Auth { .. }
        ));
        assert!(matches!(
            c(GwErrorKind::HttpStatus(403)),
            GatewayError::Auth { .. }
        ));
        assert!(matches!(
            c(GwErrorKind::HttpStatus(404)),
            GatewayError::Network { .. }
        ));
        assert!(matches!(
            c(GwErrorKind::Connect),
            GatewayError::Network { .. }
        ));
        assert!(matches!(
            c(GwErrorKind::ConsentDeclined),
            GatewayError::Other { .. }
        ));
        let cu = |t: &str| classify_error("gw:443", &GwErrorKind::Custom, t);
        assert!(matches!(
            cu("tls connect failed"),
            GatewayError::Network { .. }
        ));
        assert!(matches!(
            cu("websocket handshake: eof"),
            GatewayError::Network { .. }
        ));
        assert!(matches!(cu("something else"), GatewayError::Other { .. }));
        assert!(matches!(
            c(GwErrorKind::UnsupportedFeature),
            GatewayError::Unsupported(_)
        ));
        for code in [
            0x5,
            0x8007_0005,
            0x8007_59DA,
            0x59DB,
            0x8009_030C,
            0x8007_59F8,
        ] {
            assert!(gateway_code_is_auth(code), "{code:#x}");
            assert!(matches!(
                c(GwErrorKind::GatewayCode(code)),
                GatewayError::Auth { .. }
            ));
        }
        for code in [0x8007_59DD, 0x59E6, 0xC007_0005, 0x8008_0005] {
            assert!(!gateway_code_is_auth(code), "{code:#x}");
        }
        assert!(rpch_fallback_allowed(&GwErrorKind::HttpStatus(404)));
        assert!(!rpch_fallback_allowed(&GwErrorKind::HttpStatus(401)));
        assert!(!rpch_fallback_allowed(&GwErrorKind::Connect));

        let msg = c(GwErrorKind::HttpStatus(401))
            .into_connect_error()
            .into_reason();
        let R::AuthenticationFailed(m) = msg else {
            panic!("expected AuthenticationFailed")
        };
        assert!(m.contains("gw:443"), "{m}");
        assert!(matches!(
            c(GwErrorKind::Connect).into_connect_error().into_reason(),
            R::ConnectionLost(m) if m.contains("gw:443")
        ));
        assert!(matches!(
            c(GwErrorKind::ConsentDeclined)
                .into_connect_error()
                .into_reason(),
            R::Error(_)
        ));
        assert_eq!(
            GatewayError::CertificateRejected {
                gateway: "g".into()
            }
            .into_connect_error()
            .into_reason(),
            R::CertificateRejected
        );
        assert_eq!(
            GatewayError::Cancelled.into_connect_error().into_reason(),
            R::UserInitiated
        );
    }

    #[tokio::test]
    async fn smart_card_is_a_clear_error_without_network() {
        let plan = GatewayPlan::Gateway {
            endpoint: ep("gw.invalid", 443),
            auth: GatewayAuth::SmartCard,
            use_remote_creds: true,
        };
        let pending = Arc::new(Pending::default());
        let (tx, _rx) = mpsc::channel(4);
        let prompt = GatewayPrompt {
            pending: &pending,
            events: &tx,
            level: AuthenticationLevel::Warn,
        };
        let Err(e) = connect_gateway(&plan, &Credentials::default(), "h", 3389, &prompt).await
        else {
            panic!("must fail")
        };
        assert_eq!(
            e,
            GatewayError::Unsupported("smart card gateway logon is not implemented".into())
        );
        let Err(e) = connect_gateway(
            &GatewayPlan::Direct,
            &Credentials::default(),
            "h",
            1,
            &prompt,
        )
        .await
        else {
            panic!("must fail")
        };
        assert!(matches!(e, GatewayError::Other { .. }));
    }

    #[tokio::test]
    async fn prompt_cancelled_maps_to_cancelled() {
        let plan = GatewayPlan::Gateway {
            endpoint: ep("gw.invalid", 443),
            auth: GatewayAuth::AskLater,
            use_remote_creds: false,
        };
        let pending = Arc::new(Pending::default());
        pending.cancel_all();
        let (tx, _rx) = mpsc::channel(4);
        let prompt = GatewayPrompt {
            pending: &pending,
            events: &tx,
            level: AuthenticationLevel::Warn,
        };
        let Err(e) = connect_gateway(&plan, &Credentials::default(), "h", 3389, &prompt).await
        else {
            panic!("must fail")
        };
        assert_eq!(e, GatewayError::Cancelled);
    }

    type Fixture = (
        CertificateValidationCallback,
        Arc<Pending>,
        mpsc::Receiver<EngineEvent>,
        Arc<AtomicBool>,
        std::path::PathBuf,
    );

    fn cb_fixture(level: AuthenticationLevel, name: &str) -> Fixture {
        let path =
            std::env::temp_dir().join(format!("rdspan-gw-trust-{name}-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let pending = Arc::new(Pending::default());
        let (tx, rx) = mpsc::channel(8);
        let rejected = Arc::new(AtomicBool::new(false));
        let (r, p) = (Arc::clone(&rejected), path.clone());
        let cb = make_trust_callback(
            Arc::clone(&pending),
            tx,
            level,
            "gw.example.com".into(),
            "gw.example.com:443".into(),
            "RD Gateway server certificate: ",
            move || TrustStore::open(p.clone()),
            move |_| r.store(true, Ordering::SeqCst),
        );
        (cb, pending, rx, rejected, path)
    }

    async fn call(cb: &CertificateValidationCallback, der: &'static [u8]) -> bool {
        let cb = Arc::clone(cb);
        tokio::task::spawn_blocking(move || cb(der, "gw.example.com:443", "self signed"))
            .await
            .unwrap()
    }

    /// Answer the next trust prompt on a helper task.
    fn answer_next(
        pending: Arc<Pending>,
        mut rx: mpsc::Receiver<EngineEvent>,
        accept: bool,
        remember: bool,
    ) -> tokio::task::JoinHandle<(mpsc::Receiver<EngineEvent>, String)> {
        tokio::spawn(async move {
            let Some(EngineEvent::TrustRequest {
                request_id,
                reason,
                host,
                ..
            }) = rx.recv().await
            else {
                panic!("expected a trust prompt")
            };
            assert_eq!(host, "gw.example.com");
            pending.resolve_trust(
                request_id,
                crate::engine::router::TrustAnswer { accept, remember },
            );
            (rx, reason)
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gateway_cert_accept_reject_remember() {
        // accept + remember: one prompt (memo), a fresh callback then accepts silently
        let (cb, pending, rx, rejected, path) = cb_fixture(AuthenticationLevel::Warn, "ar");
        let h = answer_next(Arc::clone(&pending), rx, true, true);
        assert!(call(&cb, b"cert-der").await);
        let (mut rx, reason) = h.await.unwrap();
        assert!(
            reason.starts_with("RD Gateway server certificate: self signed"),
            "{reason}"
        );
        assert!(call(&cb, b"cert-der").await, "memoised accept");
        assert!(rx.try_recv().is_err(), "no second prompt");
        assert!(!rejected.load(Ordering::SeqCst));
        let p2 = path.clone();
        let (tx, mut rx2) = mpsc::channel(4);
        let fresh = make_trust_callback(
            Arc::clone(&pending),
            tx,
            AuthenticationLevel::Warn,
            "gw.example.com".into(),
            "gw.example.com:443".into(),
            "",
            move || TrustStore::open(p2.clone()),
            |_| {},
        );
        assert!(call(&fresh, b"cert-der").await, "remembered in the store");
        assert!(rx2.try_recv().is_err());
        let _ = std::fs::remove_file(path);

        // reject: false, flag set, memoised (no second prompt)
        let (cb, pending, rx, rejected, path) = cb_fixture(AuthenticationLevel::Warn, "rej");
        let h = answer_next(pending, rx, false, false);
        assert!(!call(&cb, b"other").await);
        let (mut rx, _) = h.await.unwrap();
        assert!(rejected.load(Ordering::SeqCst));
        assert!(!call(&cb, b"other").await);
        assert!(rx.try_recv().is_err());
        let _ = std::fs::remove_file(path);

        // level 1, unpinned: accept without remember is refused
        let (cb, pending, rx, rejected, path) = cb_fixture(AuthenticationLevel::DoNotConnect, "l1");
        let h = answer_next(pending, rx, true, false);
        assert!(!call(&cb, b"z").await);
        let (_rx, reason) = h.await.unwrap();
        assert!(
            reason.starts_with(crate::trust::PIN_REASON_PREFIX),
            "{reason}"
        );
        assert!(rejected.load(Ordering::SeqCst));
        let _ = std::fs::remove_file(path);

        // level 1, unpinned: accept plus remember pins and connects, later without a prompt
        let (cb, pending, rx, rejected, path) =
            cb_fixture(AuthenticationLevel::DoNotConnect, "l1b");
        let h = answer_next(pending, rx, true, true);
        assert!(call(&cb, b"z").await);
        let (mut rx, _) = h.await.unwrap();
        assert!(!rejected.load(Ordering::SeqCst));
        assert!(call(&cb, b"z").await);
        assert!(rx.try_recv().is_err());
        let _ = std::fs::remove_file(path);
    }
}
