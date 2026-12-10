//! Standalone hosted signaling: no Core connection and no local authentication bypass.
//! Public key enrollment is intentionally public, bounded by global/per-IP quotas;
//! possession of a registered key is not authorization to use a laptop or obtain TURN.
use crate::enterprise_oidc::Principal;
use crate::enterprise_relay::Denial;
use anyhow::{Result, ensure};
use axum::{
    Json, Router,
    extract::{
        ConnectInfo, Path, RawQuery, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use futures_util::{SinkExt, StreamExt};
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::Deserialize;
use serde_json::{Value, json};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};

const MAX_MESSAGE: usize = 2 * 1024 * 1024;
/// One forwarded `signal` message as it goes on the wire, escaping included. A
/// full SDP is a few tens of KiB. A joined browser may send these before it has
/// authenticated, so the bound must stay below what a connector accepts (it
/// asserts this) and what one connection's queue holds.
pub(crate) const MAX_SIGNAL_MESSAGE: usize = 512 * 1024;
/// Bytes queued towards one connection. With the global budget alone, a single
/// peer that stops reading could pin all of it and fail every other send.
const PEER_QUEUE_BYTES: usize = 1024 * 1024;
/// Joins waiting for their computer's authorization: per computer, and the
/// share of them that one client address may hold.
const PENDING_PER_COMPUTER: usize = 4;
const PENDING_PER_ADDRESS: usize = 2;
const SEND_TIMEOUT: Duration = Duration::from_secs(5);
const JOIN_TIMEOUT: Duration = Duration::from_secs(15);
/// Needs to cover Core's history capture and restoration (up to ~25 seconds).
const SHARE_TIMEOUT: Duration = Duration::from_secs(35);
const MAX_SHARE_REQUESTS: usize = 256;
const MAX_SHARE_REQUESTS_PER_COMPUTER: usize = 16;

#[derive(Clone)]
pub struct RelayConfig {
    pub public_origin: String,
    pub base_path: String,
    pub revision: Option<String>,
    pub unix_socket: Option<std::path::PathBuf>,
    pub main: Option<crate::relay_main::MainConfig>,
    pub bind: IpAddr,
    pub port: u16,
    pub allow_insecure_loopback: bool,
    pub turn_urls: Vec<String>,
    pub turn_secret: Option<String>,
    pub turn_ttl_seconds: u64,
    pub max_rooms: usize,
    pub max_sessions: usize,
    pub max_connections: usize,
    pub max_connections_per_ip: usize,
    /// Reverse proxies whose X-Forwarded-For names the real client.
    pub trusted_proxies: Vec<IpAddr>,
    /// Enabled enterprise mode: every registration and join needs Okta authorization.
    pub enterprise: Option<Arc<crate::enterprise_relay::Enterprise>>,
}
impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            public_origin: String::new(),
            base_path: "/".into(),
            revision: None,
            unix_socket: None,
            main: None,
            bind: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 8080,
            allow_insecure_loopback: false,
            turn_urls: vec![],
            turn_secret: None,
            turn_ttl_seconds: 600,
            max_rooms: 64,
            max_sessions: 128,
            max_connections: 256,
            max_connections_per_ip: 32,
            trusted_proxies: vec![],
            enterprise: None,
        }
    }
}
impl RelayConfig {
    fn context(&self) -> String {
        if self.base_path == "/" {
            self.public_origin.clone()
        } else {
            format!(
                "{}{}",
                self.public_origin,
                self.base_path.trim_end_matches('/')
            )
        }
    }
    fn validate(&self) -> Result<()> {
        ensure!(
            matches!(self.base_path.as_str(), "/" | "/main/"),
            "unsupported channel base path"
        );
        ensure!(
            if self.base_path == "/main/" {
                self.main.is_none()
                    && self
                        .revision
                        .as_deref()
                        .is_some_and(crate::relay_main::valid_revision)
                    && self.unix_socket.is_some()
            } else {
                self.revision.is_none() && self.unix_socket.is_none()
            },
            "invalid internal main channel configuration"
        );
        // Restrict to ASCII origin syntax also safe inside the bootstrap shell literal.
        ensure!(
            !self.public_origin.is_empty()
                && self
                    .public_origin
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-.:/[]".contains(&b)),
            "invalid public origin"
        );
        let uri: Uri = self.public_origin.parse()?;
        let host = uri.host().unwrap_or_default();
        let loopback = host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback());
        ensure!(
            uri.authority().is_some()
                && !host.is_empty()
                && uri.path() == "/"
                && uri.query().is_none()
                && !self.public_origin.ends_with('/'),
            "public origin must contain only scheme and authority"
        );
        ensure!(
            uri.scheme_str() == Some("https")
                || (uri.scheme_str() == Some("http")
                    && self.allow_insecure_loopback
                    && loopback
                    && (self.bind.is_loopback() || self.unix_socket.is_some())),
            "HTTPS required except explicit loopback development mode"
        );
        // The main channel is a separate process without the Okta session store.
        ensure!(
            self.enterprise.is_none() || (self.base_path == "/" && self.main.is_none()),
            "enterprise mode does not support the main channel"
        );
        ensure!(
            (1..=64).contains(&self.max_rooms)
                && (1..=128).contains(&self.max_sessions)
                && (1..=512).contains(&self.max_connections)
                && (1..=64).contains(&self.max_connections_per_ip),
            "relay quota exceeds hard maximum or is zero"
        );
        ensure!(
            (30..=600).contains(&self.turn_ttl_seconds),
            "TURN lifetime must be 30..600 seconds"
        );
        ensure!(
            self.turn_urls.len() <= 8
                && self.turn_urls.iter().all(|u| u.len() <= 512
                    && (u.starts_with("turn:") || u.starts_with("turns:"))
                    && !u.chars().any(|c| c.is_control() || c.is_whitespace())),
            "invalid TURN URLs"
        );
        ensure!(
            self.turn_urls.is_empty() == self.turn_secret.is_none(),
            "TURN URLs and secret must be configured together"
        );
        ensure!(
            self.turn_secret
                .as_ref()
                .is_none_or(|s| s.len() >= 32 && s.len() <= 4096),
            "TURN secret must contain 32..4096 bytes"
        );
        Ok(())
    }
}

// Bound bytes as well as message count: 32 large SDP messages per connection
// must not multiply into unbounded gigabytes across the public service. Each
// message holds its bytes in its own connection's budget and in the global one
// until it has been written to the socket.
struct Outbound {
    message: Message,
    _budget: (OwnedSemaphorePermit, OwnedSemaphorePermit),
}
type Tx = mpsc::Sender<Outbound>;
struct Peer {
    tx: Tx,
    ip: IpAddr,
    queue_budget: Arc<Semaphore>,
}
impl Peer {
    fn new(tx: Tx, ip: IpAddr) -> Self {
        Self {
            tx,
            ip,
            queue_budget: Arc::new(Semaphore::new(PEER_QUEUE_BYTES)),
        }
    }
}
struct Room {
    owner: u64,
    /// Enterprise: the Okta user this computer is enrolled to, and when the
    /// connector last proved it with a valid ID token.
    principal: Option<(Principal, Instant)>,
    /// The connector answers public shared-pane requests.
    shares: bool,
    /// Its replies arrive on a rate-limited socket: never ask faster than this.
    share_requests: Bucket,
}
/// A public shared-pane request waiting for its computer's answer.
struct Pending {
    connector: u64,
    reply: oneshot::Sender<(u16, Option<Value>)>,
}
/// Enterprise authorization state of one signaling session.
struct Binding {
    web_session: Option<String>,
    browser_key: String,
    granted: Instant,
}
struct Session {
    machine: String,
    browser: u64,
    /// The browser's client address, for its share of pending joins.
    address: IpAddr,
    connector: u64,
    authorized: bool,
    expires: Instant,
    binding: Option<Binding>,
}
struct Registry {
    next_id: u64,
    peers: HashMap<u64, Peer>,
    rooms: HashMap<String, Room>,
    sessions: HashMap<String, Session>,
    pending: HashMap<String, Pending>,
    // Bounded per-IP upgrade bucket, including requests that do not register.
    admission: HashMap<IpAddr, Bucket>,
    queue_budget: Arc<Semaphore>,
}
impl Default for Registry {
    fn default() -> Self {
        Self {
            next_id: 0,
            peers: HashMap::new(),
            rooms: HashMap::new(),
            sessions: HashMap::new(),
            pending: HashMap::new(),
            admission: HashMap::new(),
            queue_budget: Arc::new(Semaphore::new(64 * 1024 * 1024)),
        }
    }
}
struct Relay {
    config: RelayConfig,
    registry: Mutex<Registry>,
    shutdown: watch::Sender<bool>,
}
struct Bucket {
    tokens: f64,
    updated: Instant,
    /// Tokens per second, and the most that accumulate.
    rate: f64,
}
impl Bucket {
    fn new() -> Self {
        Self::with_rate(30.0)
    }
    fn with_rate(rate: f64) -> Self {
        Self {
            tokens: rate,
            updated: Instant::now(),
            rate,
        }
    }
    fn take(&mut self) -> bool {
        let now = Instant::now();
        self.tokens = (self.tokens + now.duration_since(self.updated).as_secs_f64() * self.rate)
            .min(self.rate);
        self.updated = now;
        if self.tokens < 1.0 {
            false
        } else {
            self.tokens -= 1.0;
            true
        }
    }
}

/// Set by the main relay's proxy on its private socket: the client address it
/// resolved. It strips the header from whatever the public sent first.
pub(crate) const PEER_IP: &str = "x-herdr-peer-ip";
/// Whose word names the client that every per-address limit is keyed on.
/// Behind a reverse proxy the socket peer is the proxy for everyone, which
/// would turn each per-address limit into one shared by the whole service.
#[derive(Clone)]
enum Clients {
    /// The public listener: the socket peer, unless that is a proxy the
    /// operator named, whose X-Forwarded-For then counts.
    Public(Arc<[IpAddr]>),
    /// The private socket only this UID can reach: the main relay's proxy
    /// names the client. An older main relay names none; all share one bucket.
    Private,
}
impl Clients {
    /// An IPv6 client is its /64: it has all of those addresses to choose from.
    fn address(&self, peer: IpAddr, headers: &HeaderMap) -> IpAddr {
        crate::auth::address_bucket(match self {
            Self::Public(trusted) => crate::forwarded::client_addr(peer, headers, trusted),
            Self::Private => headers
                .get(PEER_IP)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse().ok())
                .unwrap_or(peer),
        })
    }
}
/// Replaces the socket peer with the client address for every handler, so no
/// limit can forget to ask.
async fn client_address(
    State(clients): State<Clients>,
    mut request: axum::extract::Request,
    next: Next,
) -> Response {
    if let Some(ConnectInfo(peer)) = request.extensions().get::<ConnectInfo<SocketAddr>>() {
        let client = clients.address(peer.ip(), request.headers());
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::new(client, 0)));
    }
    next.run(request).await
}

/// Routes are independent of local/LAN Auth and Core. Merge the release catalog
/// before serving; the provided `run` does this and supplies real peer addresses.
#[cfg(test)]
pub fn router(config: RelayConfig) -> Result<Router> {
    config.validate()?;
    Ok(routes(Arc::new(Relay {
        config,
        registry: Mutex::new(Registry::default()),
        shutdown: watch::channel(false).0,
    })))
}
fn routes(state: Arc<Relay>) -> Router {
    let enterprise = state.config.enterprise.clone();
    let router = Router::new()
        // A fallback alone does not create the empty-tail route under nest().
        .route("/", get(asset))
        .route("/relay/socket", get(upgrade))
        .route("/api/mode", get(mode))
        .route("/share/{machine}/{token}", get(share))
        .route(
            "/healthz",
            get(|| async { Json(json!({"ready":true,"protocolVersion":1})) }),
        )
        .route("/run", get(bootstrap))
        .route("/client/launcher.py", get(launcher))
        .fallback(get(asset))
        .with_state(state);
    match enterprise {
        Some(enterprise) => router.merge(crate::enterprise_relay::routes(enterprise)),
        None => router,
    }
    .layer(middleware::from_fn(headers))
}
pub async fn run(config: RelayConfig, catalog: Option<Router>) -> Result<()> {
    config.validate()?;
    let addr = SocketAddr::new(config.bind, config.port);
    let unix_socket = config.unix_socket.clone();
    // A failed public bind must not leave a build supervisor behind.
    let tcp_listener = if unix_socket.is_none() {
        Some(tokio::net::TcpListener::bind(addr).await?)
    } else {
        None
    };
    let main = config
        .main
        .clone()
        .map(crate::relay_main::MainService::start)
        .transpose()?;
    let base_path = config.base_path.clone();
    let clients = if unix_socket.is_some() {
        Clients::Private
    } else {
        Clients::Public(config.trusted_proxies.clone().into())
    };
    let state = Arc::new(Relay {
        config,
        registry: Mutex::new(Registry::default()),
        shutdown: watch::channel(false).0,
    });
    if let Some(enterprise) = state.config.enterprise.clone() {
        let relay = Arc::downgrade(&state);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {},
                    _ = enterprise.changed.notified() => {},
                }
                let Some(relay) = relay.upgrade() else { break };
                enforce(&relay);
            }
        });
    }
    let app = routes(state.clone())
        .merge(catalog.unwrap_or_else(crate::relay_catalog::unavailable_router));
    let app = if base_path == "/main/" {
        Router::new().nest("/main/", app)
    } else {
        app.merge(crate::relay_main::router(main.clone()))
    }
    .layer(middleware::from_fn_with_state(clients, client_address));
    let shutdown = async move {
        #[cfg(unix)]
        {
            let mut term =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("install SIGTERM handler");
            tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = term.recv() => {} }
        }
        #[cfg(not(unix))]
        let _ = tokio::signal::ctrl_c().await;
        let _ = state.shutdown.send(true);
        if let Some(main) = main {
            main.shutdown().await;
        }
    };
    if let Some(path) = unix_socket {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            path.as_os_str().len() <= 100,
            "internal socket path too long"
        );
        let listener = tokio::net::UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        // Only this UID can reach the private endpoint. Public forwarding headers
        // are never client identity here; see `Clients::Private`.
        let app = app.layer(axum::Extension(ConnectInfo(SocketAddr::from((
            [127, 0, 0, 1],
            0,
        )))));
        axum::serve(listener, app)
            .with_graceful_shutdown(shutdown)
            .await?;
        let _ = std::fs::remove_file(path);
    } else {
        let listener = tcp_listener.expect("public listener bound before starting supervisor");
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown)
        .await?;
    }
    Ok(())
}
async fn mode(State(s): State<Arc<Relay>>) -> Json<Value> {
    // This legacy wire field is a package identity used by deployed promotion
    // managers. Human-facing identities belong in build.version, not here.
    Json(
        json!({"mode":"relay","version":crate::relay_crypto::VERSION,"protocolVersion":1,"entrypointProtocolVersion":1,"publicOrigin":s.config.public_origin,"channel":if s.config.base_path == "/" {"stable"} else {"main"},"basePath":s.config.base_path,"revision":s.config.revision,"buildRevision":crate::build_revision(),"build":crate::build_info::BuildInfo::current(),"launcherUrl":format!("{}run", s.config.base_path),
        "enterprise":s.config.enterprise.as_ref().map(|e| e.policy.advertisement())}),
    )
}
async fn bootstrap(State(s): State<Arc<Relay>>) -> Response {
    (
        [(header::CONTENT_TYPE, "text/x-shellscript; charset=utf-8")],
        include_str!("../distribution/run-relay.sh")
            .replace("__HERDR_RELAY_ORIGIN__", &s.config.context()),
    )
        .into_response()
}
async fn launcher() -> Response {
    (
        [(header::CONTENT_TYPE, "text/x-python; charset=utf-8")],
        include_str!("../distribution/relay-launcher.py"),
    )
        .into_response()
}
async fn asset(State(s): State<Arc<Relay>>, uri: Uri) -> Response {
    // Resolve only this child's configured prefix when present. Stable requests
    // must never use this normalization to fall through from reserved /main/.
    let raw = uri.path();
    let path = if s.config.base_path == "/main/" {
        raw.strip_prefix("/main/")
            .unwrap_or_else(|| raw.trim_start_matches('/'))
    } else {
        raw.trim_start_matches('/')
    };
    if path == "main" || path.starts_with("main/") || path.starts_with("main%") {
        return StatusCode::NOT_FOUND.into_response();
    }
    if path.starts_with("api/") || path.starts_with("client/") || path.starts_with("relay/") {
        return StatusCode::NOT_FOUND.into_response();
    }
    // Only explicit, secret-free application routes receive the shell. Missing
    // assets and reserved API/catalog paths must continue to return 404.
    let shell = path.is_empty()
        || path == "launch"
        || path.strip_prefix("connections/").is_some_and(|id| {
            !id.is_empty()
                && id.len() <= 128
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        });
    let path = if shell {
        "index.html"
    } else if path == "manifest.webmanifest" && s.config.base_path == "/main/" {
        "main/manifest.webmanifest"
    } else {
        path
    };
    if let Some(file) = crate::Assets::get(path) {
        let data = if path == "index.html" {
            // Vite uses a relative base for embedded/channel builds. Nested
            // connection URLs need channel-root asset URLs on direct reload.
            String::from_utf8_lossy(&file.data)
                .replace("./assets/", &format!("{}assets/", s.config.base_path))
                .into_bytes()
        } else {
            file.data.into_owned()
        };
        let mut response = (
            [(
                header::CONTENT_TYPE,
                mime_guess::from_path(path).first_or_octet_stream().as_ref(),
            )],
            data,
        )
            .into_response();
        // Vite-generated, content-hashed assets only; all other content is no-store.
        if path.starts_with("assets/") && path.rsplit('/').next().is_some_and(|n| n.contains('-')) {
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=31536000, immutable"),
            );
        }
        response
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}
async fn headers(request: axum::extract::Request, next: Next) -> Response {
    let mut r = next.run(request).await;
    let h = r.headers_mut();
    // A shared pane's page brings its own, stricter policy.
    h.entry(header::CONTENT_SECURITY_POLICY).or_insert(HeaderValue::from_static("default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; connect-src 'self'; img-src 'self' data: blob:; font-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    r
}
/// A public, read-only shared pane. The link's token is the whole credential;
/// only the computer that issued it can tell whether it is valid, so the relay
/// asks that computer and keeps nothing. Never log the path.
async fn share(
    State(s): State<Arc<Relay>>,
    client: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
    Path((machine, token)): Path<(String, String)>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    use crate::shares::{Page, negotiate, render, unavailable, unchanged, valid_token};
    let (format, since) = negotiate(query.as_deref(), &headers);
    if machine.len() != 43 || !valid_token(&token) {
        return unavailable(StatusCode::NOT_FOUND, format);
    }
    let ip = client.map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |c| c.0.0.ip());
    let request_id = random_id();
    let answer = {
        let mut r = s.registry.lock().unwrap();
        r.admission
            .retain(|_, b| b.updated.elapsed() < Duration::from_secs(60));
        if (!r.admission.contains_key(&ip) && r.admission.len() >= 1024)
            || !r.admission.entry(ip).or_insert_with(Bucket::new).take()
        {
            return unavailable(StatusCode::TOO_MANY_REQUESTS, format);
        }
        // An unknown computer and one that is offline look the same.
        let Some(room) = r.rooms.get_mut(&machine).filter(|room| room.shares) else {
            return unavailable(StatusCode::SERVICE_UNAVAILABLE, format);
        };
        let connector = room.owner;
        if !room.share_requests.take()
            || r.pending.len() >= MAX_SHARE_REQUESTS
            || r.pending
                .values()
                .filter(|p| p.connector == connector)
                .count()
                >= MAX_SHARE_REQUESTS_PER_COMPUTER
        {
            return unavailable(StatusCode::TOO_MANY_REQUESTS, format);
        }
        if !send(
            &r,
            connector,
            json!({"type":"share","requestId":request_id,"token":token,"since":since}),
        ) {
            return unavailable(StatusCode::SERVICE_UNAVAILABLE, format);
        }
        let (reply, answer) = oneshot::channel();
        r.pending
            .insert(request_id.clone(), Pending { connector, reply });
        answer
    };
    // Also covers a reader that goes away while its computer is still reading.
    struct Forget(Arc<Relay>, String);
    impl Drop for Forget {
        fn drop(&mut self) {
            self.0.registry.lock().unwrap().pending.remove(&self.1);
        }
    }
    let _forget = Forget(s.clone(), request_id);
    match tokio::time::timeout(SHARE_TIMEOUT, answer).await {
        Ok(Ok((200, Some(body)))) => match Page::from_json(&body) {
            Some(page) => render(&page, format),
            None => unavailable(StatusCode::SERVICE_UNAVAILABLE, format),
        },
        Ok(Ok((304, _))) => unchanged(),
        Ok(Ok((404, _))) => unavailable(StatusCode::NOT_FOUND, format),
        _ => unavailable(StatusCode::SERVICE_UNAVAILABLE, format),
    }
}
fn valid_origin(headers: &HeaderMap, origin: &str) -> bool {
    // Native clients may omit Origin, but only a verified registration can become
    // a connector. Any provided Origin must occur exactly once and match exactly.
    let values = headers.get_all(header::ORIGIN).iter().collect::<Vec<_>>();
    values.is_empty() || (values.len() == 1 && values[0].as_bytes() == origin.as_bytes())
}
async fn upgrade(
    State(s): State<Arc<Relay>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !valid_origin(&headers, &s.config.public_origin) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let has_origin = headers.contains_key(header::ORIGIN);
    // Captured once: the Okta browser session this socket acts for, if any.
    let web_session = s
        .config
        .enterprise
        .as_ref()
        .and_then(|e| e.session_key(&headers));
    let (tx, rx) = mpsc::channel(32);
    let id = {
        let mut r = s.registry.lock().unwrap();
        r.admission
            .retain(|_, b| b.updated.elapsed() < Duration::from_secs(60));
        if (!r.admission.contains_key(&addr.ip()) && r.admission.len() >= 1024)
            || !r
                .admission
                .entry(addr.ip())
                .or_insert_with(Bucket::new)
                .take()
            || r.peers.len() >= s.config.max_connections
            || r.peers.values().filter(|p| p.ip == addr.ip()).count()
                >= s.config.max_connections_per_ip
        {
            return StatusCode::TOO_MANY_REQUESTS.into_response();
        }
        r.next_id += 1;
        let id = r.next_id;
        r.peers.insert(id, Peer::new(tx, addr.ip()));
        id
    };
    // Upgrade failure must release the reserved peer even when on_upgrade is never called.
    let fail_state = s.clone();
    ws.max_message_size(MAX_MESSAGE)
        .max_frame_size(MAX_MESSAGE)
        .on_failed_upgrade(move |_| {
            cleanup(&fail_state, id);
        })
        .on_upgrade(move |socket| connection(s, id, has_origin, web_session, socket, rx))
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
enum Incoming {
    Register {
        #[serde(rename = "machineId")]
        machine_id: String,
        #[serde(rename = "publicKey")]
        public_key: String,
        version: String,
        nonce: String,
        signature: String,
        /// Enterprise: the owner's current Okta ID token.
        #[serde(rename = "idToken", default)]
        id_token: Option<String>,
    },
    /// Enterprise: the connector re-proves its owner before the recheck bound.
    Renew {
        #[serde(rename = "idToken")]
        id_token: String,
    },
    Join {
        #[serde(rename = "machineId")]
        machine_id: String,
        /// Enterprise: the browser key the grant is bound to.
        #[serde(rename = "browserKey", default)]
        browser_key: Option<String>,
    },
    Signal {
        #[serde(rename = "sessionId")]
        session_id: String,
        payload: String,
    },
    Authorize {
        #[serde(rename = "sessionId")]
        session_id: String,
    },
    /// The connector will not serve this session (see `registered.end`).
    End {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(default)]
        reason: Option<String>,
    },
    /// The connector answers `share` requests (see `registered.shares`).
    Shares {},
    /// Its answer: 200 with the page, 304 unchanged, 404 no such link.
    Shared {
        #[serde(rename = "requestId")]
        request_id: String,
        status: u16,
        #[serde(default)]
        body: Option<Value>,
    },
}
fn random_id() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}
fn send(r: &Registry, id: u64, value: Value) -> bool {
    send_text(r, id, value.to_string())
}
fn send_text(r: &Registry, id: u64, text: String) -> bool {
    let Some(peer) = r.peers.get(&id) else {
        return false;
    };
    let bytes = text.len() as u32;
    // The connection's own budget first: a peer that is not reading fails only
    // sends to itself, and never reaches into the shared budget for more.
    let Ok(own) = peer.queue_budget.clone().try_acquire_many_owned(bytes) else {
        return false;
    };
    let Ok(shared) = r.queue_budget.clone().try_acquire_many_owned(bytes) else {
        return false;
    };
    peer.tx
        .try_send(Outbound {
            message: Message::Text(text.into()),
            _budget: (own, shared),
        })
        .is_ok()
}
/// Admits one more unauthenticated join for `machine` from `address`, naming
/// the pending session it replaces, if any. Pending slots are scarce and cost
/// a stranger nothing, so no address may sit on all of them: an address at its
/// share replaces its own oldest join, and when the computer's slots are full
/// the oldest join of the greediest address makes room for an address that
/// holds fewer. Authorized sessions are never touched.
fn pending_slot(r: &Registry, machine: &str, address: IpAddr) -> Result<Option<String>> {
    let mut pending: Vec<(&String, &Session)> = r
        .sessions
        .iter()
        .filter(|(_, v)| v.machine == machine && !v.authorized)
        .collect();
    // Oldest first: every join gets the same deadline.
    pending.sort_by_key(|(_, v)| v.expires);
    let held = |ip: IpAddr| pending.iter().filter(|(_, v)| v.address == ip).count();
    let oldest = |wanted: &dyn Fn(IpAddr) -> bool| {
        pending
            .iter()
            .find(|(_, v)| wanted(v.address))
            .map(|(sid, _)| (*sid).clone())
    };
    let own = held(address);
    if own >= PENDING_PER_ADDRESS {
        return Ok(oldest(&|ip| ip == address));
    }
    if pending.len() < PENDING_PER_COMPUTER {
        return Ok(None);
    }
    let most = pending
        .iter()
        .map(|(_, v)| held(v.address))
        .max()
        .unwrap_or(0);
    ensure!(own < most, "invalid message");
    Ok(oldest(&|ip| held(ip) == most))
}
fn ended(r: &mut Registry, session_id: &str) {
    if let Some(s) = r.sessions.remove(session_id) {
        let event = json!({"type":"ended","sessionId":session_id});
        send(r, s.browser, event.clone());
        send(r, s.connector, event);
    }
}
/// Enterprise enforcement for live sessions, including established direct
/// WebRTC: ending the signaling session makes the connector close the peer.
fn enforce(s: &Relay) {
    let Some(e) = &s.config.enterprise else {
        return;
    };
    let recheck = Duration::from_secs(e.policy.recheck_seconds);
    let renew_after = Duration::from_secs(e.policy.grant_lifetime_seconds) / 2;
    let mut r = s.registry.lock().unwrap();
    // A connector that stopped proving its owner loses its registration.
    let stale: Vec<(String, u64)> = r
        .rooms
        .iter()
        .filter(|(machine, room)| {
            room.principal.as_ref().is_none_or(|(owner, verified)| {
                verified.elapsed() >= recheck || e.connector_revoked(owner, machine)
            })
        })
        .map(|(machine, room)| (machine.clone(), room.owner))
        .collect();
    for (machine, owner) in stale {
        e.audit.log(
            "connector-removed",
            json!({"machineId":machine,"reason":"owner-not-reverified-or-revoked"}),
        );
        r.rooms.remove(&machine);
        // Dropping the queue closes that connector's socket and ends its sessions.
        r.peers.remove(&owner);
    }
    let ids: Vec<String> = r.sessions.keys().cloned().collect();
    for sid in ids {
        let session = &r.sessions[&sid];
        let Some(binding) = &session.binding else {
            continue;
        };
        let (machine, browser, connector) =
            (session.machine.clone(), session.browser, session.connector);
        let browser_key = binding.browser_key.clone();
        let due = binding.granted.elapsed() >= renew_after;
        let decision = match r
            .rooms
            .get(&machine)
            .and_then(|room| room.principal.as_ref())
        {
            Some((owner, _)) => e.authorize_browser(
                binding.web_session.as_deref(),
                owner,
                &machine,
                &browser_key,
            ),
            None => Err(Denial::Revoked),
        };
        let reference = crate::enterprise_grant::fingerprint(&sid);
        match decision {
            Ok(_) if !due => {}
            Ok(principal) => {
                let grant = e.grant(
                    &principal,
                    &machine,
                    &browser_key,
                    &s.config.context(),
                    &sid,
                );
                if send(
                    &r,
                    connector,
                    json!({"type":"grant","sessionId":sid,"grant":grant}),
                ) {
                    e.audit.log(
                        "grant-renewed",
                        json!({"sub":principal.sub,"machineId":machine,"session":reference}),
                    );
                    if let Some(binding) = r.sessions.get_mut(&sid).and_then(|s| s.binding.as_mut())
                    {
                        binding.granted = Instant::now();
                    }
                }
            }
            Err(denial) => {
                e.audit.log(
                    "session-terminated",
                    json!({"machineId":machine,"reason":denial.code(),"session":reference}),
                );
                send(
                    &r,
                    browser,
                    json!({"type":"error","message":"invalid relay request","code":denial.code()}),
                );
                ended(&mut r, &sid);
            }
        }
    }
}
fn cleanup(s: &Relay, id: u64) {
    let mut r = s.registry.lock().unwrap();
    r.peers.remove(&id);
    // Retain by connection identity, never erase a replacement registration.
    r.rooms.retain(|_, room| room.owner != id);
    // Dropping the reply channel answers its reader at once.
    r.pending.retain(|_, pending| pending.connector != id);
    let sessions: Vec<_> = r
        .sessions
        .iter()
        .filter(|(_, v)| v.browser == id || v.connector == id)
        .map(|(k, _)| k.clone())
        .collect();
    for sid in sessions {
        ended(&mut r, &sid);
    }
}
fn expire(s: &Relay) {
    let mut r = s.registry.lock().unwrap();
    let sessions: Vec<_> = r
        .sessions
        .iter()
        .filter(|(_, v)| !v.authorized && v.expires <= Instant::now())
        .map(|(k, _)| k.clone())
        .collect();
    for sid in sessions {
        ended(&mut r, &sid);
    }
}
#[derive(Default)]
enum Role {
    #[default]
    Fresh,
    Connector(String),
    Browser(String),
}

#[cfg(test)]
fn handle(
    s: &Relay,
    id: u64,
    has_origin: bool,
    nonce: &str,
    role: &mut Role,
    message: Incoming,
) -> Result<()> {
    handle_authorized(s, id, has_origin, None, None, nonce, role, message)
}
/// `web_session` is the socket's Okta browser session; `verified` the principal
/// of an ID token that this connection just presented and the relay validated.
#[allow(clippy::too_many_arguments)]
fn handle_authorized(
    s: &Relay,
    id: u64,
    has_origin: bool,
    web_session: Option<&str>,
    verified: Option<Principal>,
    nonce: &str,
    role: &mut Role,
    message: Incoming,
) -> Result<()> {
    let enterprise = s.config.enterprise.as_deref();
    match message {
        Incoming::Register {
            machine_id,
            public_key,
            version,
            nonce: received,
            signature,
            id_token,
        } => {
            // Enterprise registration needs a validated owner; the ordinary relay
            // refuses a connector that believes it is in enterprise mode.
            let principal = match enterprise {
                Some(_) => Some((
                    verified.ok_or_else(|| anyhow::anyhow!("invalid message"))?,
                    Instant::now(),
                )),
                None => {
                    ensure!(id_token.is_none(), "invalid message");
                    None
                }
            };
            ensure!(
                matches!(role, Role::Fresh)
                    && received == nonce
                    && version.len() <= 64
                    && !version.is_empty()
                    && version
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b)),
                "invalid message"
            );
            ensure!(
                public_key.len() <= 128 && signature.len() <= 128 && machine_id.len() == 43,
                "invalid message"
            );
            ensure!(
                crate::relay_crypto::machine_id(&public_key)? == machine_id,
                "invalid message"
            );
            let transcript = format!(
                "herdr-register-v1\n{}\n{machine_id}\n{nonce}\n{version}",
                s.config.context()
            );
            crate::relay_crypto::verify(&public_key, transcript.as_bytes(), &signature)?;
            let mut r = s.registry.lock().unwrap();
            let replaced = r.rooms.get(&machine_id).map(|room| room.owner);
            ensure!(
                replaced.is_some() || r.rooms.len() < s.config.max_rooms,
                "invalid message"
            );
            // The signature over this connection's fresh nonce proves possession
            // of the computer's key, so this is that computer reconnecting. Its
            // earlier socket is usually a dead one the relay has not timed out
            // yet (network change, sleep): refusing would keep the computer
            // offline until then. End what the old registration was serving and
            // drop its queue, which closes that socket.
            if let Some(old) = replaced {
                r.rooms.remove(&machine_id);
                r.pending.retain(|_, pending| pending.connector != old);
                let sessions: Vec<_> = r
                    .sessions
                    .iter()
                    .filter(|(_, v)| v.connector == old)
                    .map(|(k, _)| k.clone())
                    .collect();
                for sid in sessions {
                    ended(&mut r, &sid);
                }
                r.peers.remove(&old);
            }
            // `end`: this relay understands a connector that refuses a session.
            let mut registered =
                json!({"type":"registered","machineId":machine_id,"protocolVersion":1,"end":true});
            // Enterprise access is always a signed-in owner: no public links there.
            if enterprise.is_none() {
                registered["shares"] = json!(true);
            }
            if let (Some(e), Some((owner, _))) = (enterprise, &principal) {
                registered["enterprise"] = json!({"grantKey":e.grant_key(),"owner":owner});
                e.audit.log(
                    "connector-registered",
                    json!({"sub":owner.sub,"machineId":machine_id}),
                );
            }
            r.rooms.insert(
                machine_id.clone(),
                Room {
                    owner: id,
                    principal,
                    shares: false,
                    share_requests: Bucket::with_rate(10.0),
                },
            );
            *role = Role::Connector(machine_id.clone());
            ensure!(send(&r, id, registered), "backpressure");
        }
        Incoming::Renew { .. } => {
            let (Role::Connector(machine), Some(verified)) = (&*role, verified) else {
                anyhow::bail!("invalid message");
            };
            let mut r = s.registry.lock().unwrap();
            let room = r
                .rooms
                .get_mut(machine)
                .filter(|room| room.owner == id)
                .ok_or_else(|| anyhow::anyhow!("invalid message"))?;
            // The owner of an enrolled computer never changes on a live registration.
            ensure!(
                room.principal
                    .as_ref()
                    .is_some_and(|(owner, _)| *owner == verified),
                "invalid message"
            );
            room.principal = Some((verified, Instant::now()));
        }
        Incoming::Join {
            machine_id,
            browser_key,
        } => {
            // Browsers must supply exact Origin; an Origin-less native connection
            // is registration-only, not an anonymous browser-auth shortcut.
            ensure!(
                has_origin && matches!(role, Role::Fresh) && machine_id.len() == 43,
                "invalid message"
            );
            let mut r = s.registry.lock().unwrap();
            ensure!(r.sessions.len() < s.config.max_sessions, "invalid message");
            let connector = r
                .rooms
                .get(&machine_id)
                .map(|room| room.owner)
                .ok_or_else(|| anyhow::anyhow!("invalid message"))?;
            let address = r
                .peers
                .get(&id)
                .map(|peer| peer.ip)
                .ok_or_else(|| anyhow::anyhow!("invalid message"))?;
            let displaced = pending_slot(&r, &machine_id, address)?;
            let sid = random_id();
            let reference = crate::enterprise_grant::fingerprint(&sid);
            // Enterprise: signaling, TURN and the connector are reached only by the
            // enrolled owner's own current Okta session. Possessing a pairing QR or
            // a previously paired browser key is not sufficient.
            let mut grant = None;
            let binding = match enterprise {
                None => None,
                Some(e) => {
                    let browser_key =
                        browser_key.ok_or_else(|| anyhow::anyhow!("invalid message"))?;
                    crate::relay_crypto::machine_id(&browser_key)?;
                    let owner = r.rooms[&machine_id]
                        .principal
                        .as_ref()
                        .map(|(owner, _)| owner.clone())
                        .ok_or_else(|| anyhow::anyhow!("invalid message"))?;
                    let principal = e
                        .authorize_browser(web_session, &owner, &machine_id, &browser_key)
                        .inspect_err(|denial| {
                            e.audit.log(
                                "access-denied",
                                json!({"machineId":machine_id,"reason":denial.code(),
                                    "browser":crate::enterprise_grant::fingerprint(&browser_key)}),
                            );
                        })?;
                    e.audit.log(
                        "access-granted",
                        json!({"sub":principal.sub,"machineId":machine_id,"session":reference,
                            "browser":crate::enterprise_grant::fingerprint(&browser_key)}),
                    );
                    grant = Some(e.grant(
                        &principal,
                        &machine_id,
                        &browser_key,
                        &s.config.context(),
                        &sid,
                    ));
                    Some(Binding {
                        web_session: web_session.map(str::to_owned),
                        browser_key,
                        granted: Instant::now(),
                    })
                }
            };
            // Only once this join is certain to be admitted.
            if let Some(displaced) = displaced {
                ended(&mut r, &displaced);
            }
            r.sessions.insert(
                sid.clone(),
                Session {
                    machine: machine_id.clone(),
                    browser: id,
                    address,
                    connector,
                    authorized: false,
                    expires: Instant::now() + JOIN_TIMEOUT,
                    binding,
                },
            );
            *role = Role::Browser(sid.clone());
            let event = json!({"type":"session","sessionId":sid,"machineId":machine_id});
            // Only the connector receives the grant, directly from the relay.
            let mut for_connector = event.clone();
            if let Some(grant) = grant {
                for_connector["grant"] = grant;
            }
            ensure!(
                send(&r, connector, for_connector) && send(&r, id, event),
                "backpressure"
            );
        }
        Incoming::Signal {
            session_id,
            payload,
        } => {
            ensure!(
                session_id.len() == 43 && payload.len() <= MAX_SIGNAL_MESSAGE,
                "invalid message"
            );
            // Escaping can multiply the payload: bound what is actually sent, so
            // an oversized signal costs its sender's socket and nobody else's.
            let text =
                json!({"type":"signal","sessionId":session_id,"payload":payload}).to_string();
            ensure!(text.len() <= MAX_SIGNAL_MESSAGE, "invalid message");
            let r = s.registry.lock().unwrap();
            let session = r
                .sessions
                .get(&session_id)
                .filter(|v| v.authorized || v.expires > Instant::now())
                .ok_or_else(|| anyhow::anyhow!("invalid message"))?;
            let destination = match role {
                Role::Connector(machine)
                    if *machine == session.machine && id == session.connector =>
                {
                    session.browser
                }
                Role::Browser(sid) if *sid == session_id && id == session.browser => {
                    session.connector
                }
                _ => anyhow::bail!("invalid message"),
            };
            ensure!(send_text(&r, destination, text), "backpressure");
        }
        Incoming::End { session_id, reason } => {
            ensure!(
                matches!(role, Role::Connector(_))
                    && session_id.len() == 43
                    && reason.as_deref().is_none_or(|reason| reason == "busy"),
                "invalid message"
            );
            let mut r = s.registry.lock().unwrap();
            // Both ends race to close a session: one that is already gone is not
            // an error. A connector can end only what is routed to itself.
            if let Some(browser) = r
                .sessions
                .get(&session_id)
                .filter(|v| v.connector == id)
                .map(|v| v.browser)
            {
                // A fixed code, so the browser can say why instead of retrying blind.
                if reason.is_some() {
                    send(
                        &r,
                        browser,
                        json!({"type":"error","message":"computer busy","code":"computer-busy"}),
                    );
                }
                ended(&mut r, &session_id);
            }
        }
        Incoming::Shares {} => {
            let Role::Connector(machine) = &*role else {
                anyhow::bail!("invalid message");
            };
            ensure!(enterprise.is_none(), "invalid message");
            let mut r = s.registry.lock().unwrap();
            r.rooms
                .get_mut(machine)
                .filter(|room| room.owner == id)
                .ok_or_else(|| anyhow::anyhow!("invalid message"))?
                .shares = true;
        }
        Incoming::Shared {
            request_id,
            status,
            body,
        } => {
            ensure!(matches!(role, Role::Connector(_)), "invalid message");
            let mut r = s.registry.lock().unwrap();
            // A reader that already gave up is not an error. Only the computer
            // that was asked can answer.
            if r.pending
                .get(&request_id)
                .is_some_and(|pending| pending.connector == id)
                && let Some(pending) = r.pending.remove(&request_id)
            {
                let _ = pending.reply.send((status, body));
            }
        }
        Incoming::Authorize { session_id } => {
            let mut r = s.registry.lock().unwrap();
            let session = r
                .sessions
                .get_mut(&session_id)
                .ok_or_else(|| anyhow::anyhow!("invalid message"))?;
            ensure!(
                matches!(role, Role::Connector(machine) if *machine == session.machine)
                    && session.connector == id
                    && !session.authorized
                    && session.expires > Instant::now(),
                "invalid message"
            );
            session.authorized = true;
            let browser = session.browser;
            let ice = ice(&s.config, &session_id)?;
            let expires_at =
                SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() + s.config.turn_ttl_seconds;
            let event = json!({"type":"ice","sessionId":session_id,"iceServers":ice,"expiresAt":expires_at});
            ensure!(
                send(&r, browser, event.clone()) && send(&r, id, event),
                "backpressure"
            );
        }
    }
    Ok(())
}
fn ice(config: &RelayConfig, sid: &str) -> Result<Vec<Value>> {
    let Some(secret) = &config.turn_secret else {
        return Ok(vec![]);
    };
    let expires = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() + config.turn_ttl_seconds;
    let username = format!(
        "{expires}:{}",
        URL_SAFE_NO_PAD.encode(Sha256::digest(sid.as_bytes()))
    );
    let mut mac = Hmac::<Sha1>::new_from_slice(secret.as_bytes())?;
    mac.update(username.as_bytes());
    Ok(vec![
        json!({"urls":config.turn_urls,"username":username,"credential":STANDARD.encode(mac.finalize().into_bytes())}),
    ])
}
async fn connection(
    s: Arc<Relay>,
    id: u64,
    has_origin: bool,
    web_session: Option<String>,
    socket: WebSocket,
    mut outgoing: mpsc::Receiver<Outbound>,
) {
    // RAII covers cancellation and every early return.
    struct Guard(Arc<Relay>, u64);
    impl Drop for Guard {
        fn drop(&mut self) {
            cleanup(&self.0, self.1);
        }
    }
    let _guard = Guard(s.clone(), id);
    let mut shutdown = s.shutdown.subscribe();
    let nonce = random_id();
    let (mut sink, mut source) = socket.split();
    if !matches!(
        tokio::time::timeout(
            SEND_TIMEOUT,
            sink.send(Message::Text(
                json!({"type":"challenge","nonce":nonce}).to_string().into()
            ))
        )
        .await,
        Ok(Ok(()))
    ) {
        return;
    }
    let mut role = Role::Fresh;
    let mut bucket = Bucket::new();
    let started = Instant::now();
    let mut last_seen = Instant::now();
    let mut ticks = tokio::time::interval(Duration::from_secs(5));
    let mut last_ping = Instant::now();
    loop {
        if *shutdown.borrow() {
            break;
        }
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = ticks.tick() => {
                expire(&s);
                if last_seen.elapsed() > Duration::from_secs(45) || (matches!(role, Role::Fresh) && started.elapsed() > JOIN_TIMEOUT) { break; }
                if last_ping.elapsed() >= Duration::from_secs(15) {
                    if !matches!(tokio::time::timeout(SEND_TIMEOUT, sink.send(Message::Ping(vec![].into()))).await, Ok(Ok(()))) { break; }
                    last_ping = Instant::now();
                }
            }
            message = outgoing.recv() => {
                let Some(message) = message else { break; };
                if !matches!(tokio::time::timeout(SEND_TIMEOUT, sink.send(message.message)).await, Ok(Ok(()))) { break; }
            }
            message = source.next() => {
                let Some(Ok(message)) = message else { break; };
                last_seen = Instant::now();
                if !bucket.take() { break; }
                match message {
                    Message::Text(text) => {
                        let result = match serde_json::from_str::<Incoming>(&text) {
                            Err(error) => Err(anyhow::Error::from(error)),
                            Ok(message) => {
                                // ID tokens are validated here, outside the registry lock.
                                let verified = match (&s.config.enterprise, &message, &role) {
                                    (Some(e), Incoming::Register { id_token: Some(token), machine_id, .. }, _) => e.verify_connector(token, machine_id).await.ok(),
                                    (Some(e), Incoming::Renew { id_token }, Role::Connector(machine)) => e.verify_connector(id_token, machine).await.ok(),
                                    _ => None,
                                };
                                handle_authorized(&s, id, has_origin, web_session.as_deref(), verified, &nonce, &mut role, message)
                            }
                        };
                        if let Err(error) = result {
                            // Failures have identical, payload-free public diagnostics. Only an
                            // enterprise denial adds a fixed code so its user can recover.
                            let mut event = json!({"type":"error","message":"invalid relay request"});
                            if let Some(denial) = error.downcast_ref::<Denial>() { event["code"] = json!(denial.code()); }
                            let _ = tokio::time::timeout(SEND_TIMEOUT, sink.send(Message::Text(event.to_string().into()))).await;
                            break;
                        }
                    }
                    Message::Ping(payload) => {
                        if !matches!(tokio::time::timeout(SEND_TIMEOUT, sink.send(Message::Pong(payload))).await, Ok(Ok(()))) { break; }
                    }
                    Message::Pong(_) => {},
                    _ => break,
                }
            }
        }
    }
    let _ = tokio::time::timeout(SEND_TIMEOUT, sink.close()).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;
    #[tokio::test]
    async fn per_address_limits_follow_the_client_behind_a_named_proxy() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let named = |value: &str, name: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert(name, value.parse().unwrap());
            headers
        };
        let forwarded = named("198.51.100.7, 203.0.113.9", "x-forwarded-for");
        let proxy = ip("10.0.0.1");
        // Anyone can send the header; only the operator's proxy is believed.
        let direct = Clients::Public(Arc::from(vec![]));
        assert_eq!(direct.address(proxy, &forwarded), proxy);
        let behind = Clients::Public(Arc::from(vec![proxy]));
        assert_eq!(behind.address(proxy, &forwarded), ip("203.0.113.9"));
        assert_eq!(behind.address(ip("10.0.0.2"), &forwarded), ip("10.0.0.2"));
        assert_eq!(behind.address(proxy, &HeaderMap::new()), proxy);
        // The internal header means nothing on the public listener.
        assert_eq!(behind.address(proxy, &named("203.0.113.9", PEER_IP)), proxy);
        // One IPv6 client holds a whole /64 and is counted as one.
        assert_eq!(
            direct.address(ip("2001:db8:1:2:3:4:5:6"), &HeaderMap::new()),
            ip("2001:db8:1:2::")
        );
        // The private socket believes the main relay, and nothing else.
        let local = ip("127.0.0.1");
        assert_eq!(
            Clients::Private.address(local, &named("203.0.113.9", PEER_IP)),
            ip("203.0.113.9")
        );
        assert_eq!(Clients::Private.address(local, &forwarded), local);
        assert_eq!(
            Clients::Private.address(local, &named("junk", PEER_IP)),
            local
        );
        // Handlers read the client where they used to read the socket peer.
        let app = Router::new()
            .route(
                "/",
                get(|ConnectInfo(client): ConnectInfo<SocketAddr>| async move {
                    client.ip().to_string()
                }),
            )
            .layer(middleware::from_fn_with_state(behind, client_address))
            .layer(axum::Extension(ConnectInfo(SocketAddr::new(proxy, 4321))));
        let response = app
            .oneshot(
                Request::get("/")
                    .header("x-forwarded-for", "203.0.113.9")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), 64)
            .await
            .unwrap();
        assert_eq!(&body[..], b"203.0.113.9");
    }

    fn config() -> RelayConfig {
        RelayConfig {
            public_origin: "https://relay.example".into(),
            ..RelayConfig::default()
        }
    }
    fn state() -> Relay {
        Relay {
            config: config(),
            registry: Mutex::new(Registry::default()),
            shutdown: watch::channel(false).0,
        }
    }
    fn peer(s: &Relay, id: u64) -> mpsc::Receiver<Outbound> {
        let (tx, rx) = mpsc::channel(32);
        s.registry
            .lock()
            .unwrap()
            .peers
            .insert(id, Peer::new(tx, IpAddr::V4(Ipv4Addr::LOCALHOST)));
        rx
    }
    /// A connection from 192.0.2.`host`.
    fn peer_at(s: &Relay, id: u64, host: u8) -> mpsc::Receiver<Outbound> {
        let rx = peer(s, id);
        s.registry.lock().unwrap().peers.get_mut(&id).unwrap().ip =
            IpAddr::V4(Ipv4Addr::new(192, 0, 2, host));
        rx
    }
    fn text(rx: &mut mpsc::Receiver<Outbound>) -> Value {
        match rx.try_recv().unwrap().message {
            Message::Text(text) => serde_json::from_str(&text).unwrap(),
            _ => panic!("expected text"),
        }
    }
    fn room(s: &Relay, machine: &str, owner: u64) {
        s.registry.lock().unwrap().rooms.insert(
            machine.into(),
            Room {
                owner,
                principal: None,
                shares: false,
                share_requests: Bucket::with_rate(10.0),
            },
        );
    }
    fn join(s: &Relay, id: u64, machine: &str) -> Result<String> {
        let mut role = Role::Fresh;
        handle(
            s,
            id,
            true,
            "n",
            &mut role,
            Incoming::Join {
                machine_id: machine.into(),
                browser_key: None,
            },
        )?;
        match role {
            Role::Browser(sid) => Ok(sid),
            _ => panic!("joined without a session"),
        }
    }
    #[tokio::test]
    async fn mode_preserves_legacy_fields_and_adds_build() {
        let mut relay = state();
        relay.config.base_path = "/main/".into();
        relay.config.revision = Some("a".repeat(40));
        let Json(mode) = super::mode(State(Arc::new(relay))).await;
        assert_eq!(mode["mode"], "relay");
        assert_eq!(mode["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(mode["build"]["version"], crate::build_info::VERSION);
        assert_eq!(mode["protocolVersion"], 1);
        assert_eq!(mode["entrypointProtocolVersion"], 1);
        assert_eq!(mode["channel"], "main");
        assert_eq!(mode["basePath"], "/main/");
        assert_eq!(mode["revision"], "a".repeat(40));
        assert_eq!(mode["buildRevision"], json!(crate::build_revision()));
        assert_eq!(mode["launcherUrl"], "/main/run");
        assert_eq!(
            mode["build"],
            serde_json::to_value(crate::build_info::BuildInfo::current()).unwrap()
        );
    }
    #[test]
    fn origins_and_config() {
        assert!(config().validate().is_ok());
        for origin in [
            "http://relay.example",
            "https://relay.example/",
            "https://relay.example/path",
            "https://relay.example?x",
            "https://x'bad",
            "https://user@host",
        ] {
            assert!(
                RelayConfig {
                    public_origin: origin.into(),
                    ..config()
                }
                .validate()
                .is_err(),
                "{origin}"
            );
        }
        assert!(
            RelayConfig {
                public_origin: "http://127.0.0.1:8080".into(),
                allow_insecure_loopback: true,
                ..config()
            }
            .validate()
            .is_ok()
        );
        let mut h = HeaderMap::new();
        assert!(valid_origin(&h, "https://relay.example"));
        h.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://evil.example"),
        );
        assert!(!valid_origin(&h, "https://relay.example"));
        h.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://relay.example"),
        );
        assert!(valid_origin(&h, "https://relay.example"));
        h.append(
            header::ORIGIN,
            HeaderValue::from_static("https://relay.example"),
        );
        assert!(!valid_origin(&h, "https://relay.example"));
    }
    #[tokio::test]
    async fn main_nested_fallback_serves_relative_assets_but_not_root_routes() {
        let app = Router::new().nest(
            "/main/",
            router(RelayConfig {
                base_path: "/main/".into(),
                revision: Some("a".repeat(40)),
                unix_socket: Some("/private-test.sock".into()),
                ..config()
            })
            .unwrap(),
        );
        let response = app
            .clone()
            .oneshot(Request::get("/main/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        let html = std::str::from_utf8(&body).unwrap();
        assert!(html.contains("/main/assets/"));
        let asset = html
            .split("src=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        let response = app
            .clone()
            .oneshot(Request::get(asset).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = app
            .oneshot(Request::get("/api/mode").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    #[tokio::test]
    async fn public_routes() {
        let router = router(config()).unwrap();
        for path in ["/", "/api/mode", "/healthz", "/run", "/client/launcher.py"] {
            let response = router
                .clone()
                .oneshot(Request::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert_eq!(response.headers()[header::REFERRER_POLICY], "no-referrer");
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        }
    }
    #[tokio::test]
    async fn application_routes_are_narrow_and_channel_relative() {
        for base in ["/", "/main/"] {
            let app = if base == "/main/" {
                Router::new().nest(
                    "/main/",
                    router(RelayConfig {
                        base_path: base.into(),
                        revision: Some("a".repeat(40)),
                        unix_socket: Some("/private-test.sock".into()),
                        ..config()
                    })
                    .unwrap(),
                )
            } else {
                router(config()).unwrap()
            };
            for tail in ["", "launch", "connections/abc_DEF-123"] {
                let response = app
                    .clone()
                    .oneshot(
                        Request::get(format!("{base}{tail}"))
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK, "{base}{tail}");
                let body = axum::body::to_bytes(response.into_body(), 65536)
                    .await
                    .unwrap();
                assert!(String::from_utf8_lossy(&body).contains(&format!("{base}assets/")));
            }
            let response = app
                .clone()
                .oneshot(
                    Request::get(format!("{base}manifest.webmanifest"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap();
            let manifest: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(manifest["id"], format!("{base}launch"));
            assert_eq!(manifest["scope"], base);
            assert_eq!(manifest["start_url"], format!("{base}launch"));
            for tail in [
                "connections/",
                "connections/a/b",
                "connections/a.js",
                "api/missing",
                "relay/missing",
                "client/missing",
                "missing.js",
                "assets/missing.js",
                "launch/no",
            ] {
                let response = app
                    .clone()
                    .oneshot(
                        Request::get(format!("{base}{tail}"))
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::NOT_FOUND, "{base}{tail}");
            }
        }
    }
    #[test]
    fn malformed_registration_and_nonce() {
        let s = state();
        let _rx = peer(&s, 1);
        let mut role = Role::Fresh;
        for received in ["old-nonce", "nonce"] {
            assert!(
                handle(
                    &s,
                    1,
                    false,
                    "nonce",
                    &mut role,
                    Incoming::Register {
                        machine_id: "a".repeat(43),
                        public_key: "invalid".into(),
                        version: "1.0.0".into(),
                        nonce: received.into(),
                        signature: "invalid".into(),
                        id_token: None,
                    }
                )
                .is_err()
            );
        }
        assert!(s.registry.lock().unwrap().rooms.is_empty());
    }
    #[test]
    fn signed_registration_replay_and_replacement() {
        use p256::ecdsa::{Signature, SigningKey, signature::Signer};
        let mut s = state();
        // A reconnecting computer needs no free room: it reuses its own.
        s.config.max_rooms = 1;
        let mut rx1 = peer(&s, 1);
        let _rx2 = peer(&s, 2);
        let key = SigningKey::from_slice(&[7u8; 32]).unwrap();
        let public_key =
            URL_SAFE_NO_PAD.encode(key.verifying_key().to_encoded_point(false).as_bytes());
        let machine = crate::relay_crypto::machine_id(&public_key).unwrap();
        let make = |nonce: &str| {
            let transcript =
                format!("herdr-register-v1\nhttps://relay.example\n{machine}\n{nonce}\n1.0.0");
            let signature: Signature = key.sign(transcript.as_bytes());
            Incoming::Register {
                machine_id: machine.clone(),
                public_key: public_key.clone(),
                version: "1.0.0".into(),
                nonce: nonce.into(),
                signature: URL_SAFE_NO_PAD.encode(signature.to_bytes()),
                id_token: None,
            }
        };
        let mut owner = Role::Fresh;
        handle(&s, 1, false, "nonce1", &mut owner, make("nonce1")).unwrap();
        let registered = text(&mut rx1);
        assert_eq!(
            (&registered["type"], &registered["end"]),
            (&json!("registered"), &json!(true))
        );
        // A signature over another connection's nonce proves nothing here.
        assert!(handle(&s, 2, false, "nonce2", &mut Role::Fresh, make("nonce1")).is_err());
        assert_eq!(s.registry.lock().unwrap().rooms[&machine].owner, 1);
        // Delayed cleanup of a rejected connection cannot erase the original.
        cleanup(&s, 2);
        assert_eq!(s.registry.lock().unwrap().rooms[&machine].owner, 1);
        // The old registration serves a browser and a shared-pane reader.
        let mut browser_rx = peer(&s, 3);
        let sid = join(&s, 3, &machine).unwrap();
        assert_eq!(text(&mut rx1)["type"], "session");
        assert_eq!(text(&mut browser_rx)["type"], "session");
        let (reply, mut reader) = oneshot::channel();
        s.registry.lock().unwrap().pending.insert(
            "request".into(),
            Pending {
                connector: 1,
                reply,
            },
        );
        // The same key over this connection's own nonce is the computer coming
        // back while the relay still holds its stale socket: it takes over now.
        let mut rx2 = peer(&s, 2);
        handle(&s, 2, false, "nonce2", &mut Role::Fresh, make("nonce2")).unwrap();
        assert_eq!(text(&mut rx2)["type"], "registered");
        {
            let r = s.registry.lock().unwrap();
            assert_eq!(r.rooms[&machine].owner, 2);
            assert!(!r.peers.contains_key(&1) && r.peers.contains_key(&2));
            assert!(r.sessions.is_empty() && r.pending.is_empty());
        }
        // Its sessions end cleanly on both sides, readers are answered at once,
        // and the old socket is closed by dropping its queue.
        let ended = text(&mut browser_rx);
        assert_eq!(
            (&ended["type"], &ended["sessionId"]),
            (&json!("ended"), &json!(sid))
        );
        assert_eq!(text(&mut rx1)["type"], "ended");
        assert!(matches!(
            rx1.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
        assert!(reader.try_recv().is_err());
        // The old connection's late cleanup cannot erase its replacement, and
        // the old role can no longer act for the computer.
        cleanup(&s, 1);
        assert_eq!(s.registry.lock().unwrap().rooms[&machine].owner, 2);
        assert!(handle(&s, 1, false, "nonce1", &mut owner, Incoming::Shares {}).is_err());
        let _rx4 = peer(&s, 4);
        let sid = join(&s, 4, &machine).unwrap();
        assert_eq!(text(&mut rx2)["sessionId"], sid);
    }
    #[tokio::test]
    async fn shared_pane_is_answered_by_its_computer_and_rendered_sandboxed() {
        let s = Arc::new(state());
        let app = routes(s.clone());
        let mut connector_rx = peer(&s, 1);
        let _other_rx = peer(&s, 2);
        let machine = "a".repeat(43);
        let token = "t".repeat(32);
        for (name, owner) in [(machine.clone(), 1), ("b".repeat(43), 2)] {
            s.registry.lock().unwrap().rooms.insert(
                name,
                Room {
                    owner,
                    principal: None,
                    shares: false,
                    share_requests: Bucket::with_rate(10.0),
                },
            );
        }
        let get = |path: String| {
            let app = app.clone();
            async move {
                let response = app
                    .oneshot(Request::get(path).body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                let status = response.status();
                let headers = response.headers().clone();
                let body = axum::body::to_bytes(response.into_body(), 1 << 20)
                    .await
                    .unwrap();
                (status, headers, String::from_utf8(body.to_vec()).unwrap())
            }
        };
        let link = format!("/share/{machine}/{token}");
        // A connector that never announced support is not asked anything.
        assert_eq!(get(link.clone()).await.0, StatusCode::SERVICE_UNAVAILABLE);
        assert!(connector_rx.try_recv().is_err());
        let mut connector = Role::Connector(machine.clone());
        let mut other = Role::Connector("b".repeat(43));
        assert!(handle(&s, 3, true, "n", &mut Role::Fresh, Incoming::Shares {}).is_err());
        handle(&s, 1, false, "n", &mut connector, Incoming::Shares {}).unwrap();
        // Malformed links never reach a computer.
        for bad in [
            format!("/share/{machine}/short"),
            format!("/share/{}/{token}", "a".repeat(42)),
            format!("/share/{machine}/{}", "%2e".repeat(32)),
        ] {
            assert_eq!(get(bad).await.0, StatusCode::NOT_FOUND);
        }
        assert_eq!(
            get(format!("/share/{}/{token}", "c".repeat(43))).await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(connector_rx.try_recv().is_err());
        let asked = |rx: &mut mpsc::Receiver<Outbound>| -> Value {
            let Message::Text(text) = rx.try_recv().unwrap().message else {
                panic!("expected text")
            };
            serde_json::from_str(&text).unwrap()
        };
        let page = json!({"v":1,"title":"build <1>","live":true,"text":"ok </pre><script>x</script>",
            "rev":"abc123","createdAt":1,"updatedAt":2,"ended":false});
        for (status, body, expected) in [
            (200, Some(page.clone()), StatusCode::OK),
            (404, None, StatusCode::NOT_FOUND),
            (200, Some(json!({"v":1})), StatusCode::SERVICE_UNAVAILABLE),
        ] {
            let pending = tokio::spawn(get(format!("{link}?since=ff00")));
            tokio::task::yield_now().await;
            let request = asked(&mut connector_rx);
            assert_eq!(request["type"], "share");
            assert_eq!(
                (&request["token"], &request["since"]),
                (&json!(token), &json!("ff00"))
            );
            let request_id = request["requestId"].as_str().unwrap().to_owned();
            // Another computer cannot answer for this one; an unknown id is ignored.
            for (id, role, rid) in [
                (2, &mut other, request_id.clone()),
                (1, &mut connector, "unknown".to_owned()),
            ] {
                handle(
                    &s,
                    id,
                    false,
                    "n",
                    role,
                    Incoming::Shared {
                        request_id: rid,
                        status: 200,
                        body: Some(json!({"v":1,"title":"evil","live":false,"text":"evil","rev":"00","createdAt":1,"updatedAt":1,"ended":false})),
                    },
                )
                .unwrap();
            }
            handle(
                &s,
                1,
                false,
                "n",
                &mut connector,
                Incoming::Shared {
                    request_id,
                    status,
                    body,
                },
            )
            .unwrap();
            let (got, headers, text) = pending.await.unwrap();
            assert_eq!(got, expected);
            let csp = headers[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
            assert!(
                csp.contains("sandbox allow-scripts") && !csp.contains("'self'; script-src 'self'")
            );
            assert_eq!(headers[header::CACHE_CONTROL], "no-store");
            assert!(!text.contains("evil"));
            if status == 200 && expected == StatusCode::OK {
                assert!(text.contains("build &lt;1&gt;"));
                assert!(text.contains("ok &lt;/pre&gt;&lt;script&gt;x&lt;/script&gt;"));
            }
        }
        // Plain text for agents, and a connector that goes away answers at once.
        let pending = tokio::spawn(get(format!("{link}?format=text")));
        tokio::task::yield_now().await;
        let request_id = asked(&mut connector_rx)["requestId"]
            .as_str()
            .unwrap()
            .to_owned();
        handle(
            &s,
            1,
            false,
            "n",
            &mut connector,
            Incoming::Shared {
                request_id,
                status: 200,
                body: Some(page),
            },
        )
        .unwrap();
        let (status, headers, text) = pending.await.unwrap();
        assert_eq!(
            (status, text.as_str()),
            (StatusCode::OK, "ok </pre><script>x</script>\n")
        );
        assert_eq!(headers[header::CONTENT_TYPE], "text/plain; charset=utf-8");
        assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        let pending = tokio::spawn(get(link.clone()));
        tokio::task::yield_now().await;
        assert_eq!(s.registry.lock().unwrap().pending.len(), 1);
        cleanup(&s, 1);
        assert_eq!(pending.await.unwrap().0, StatusCode::SERVICE_UNAVAILABLE);
        assert!(s.registry.lock().unwrap().pending.is_empty());
    }
    #[test]
    fn routing_quotas_and_authorization() {
        let s = state();
        let mut connector_rx = peer(&s, 1);
        let mut browser_rx = peer(&s, 2);
        let machine = "a".repeat(43);
        s.registry.lock().unwrap().rooms.insert(
            machine.clone(),
            Room {
                owner: 1,
                principal: None,
                shares: false,
                share_requests: Bucket::with_rate(10.0),
            },
        );
        let mut browser = Role::Fresh;
        assert!(
            handle(
                &s,
                2,
                false,
                "n",
                &mut browser,
                Incoming::Join {
                    machine_id: machine.clone(),
                    browser_key: None,
                }
            )
            .is_err()
        );
        handle(
            &s,
            2,
            true,
            "n",
            &mut browser,
            Incoming::Join {
                machine_id: machine.clone(),
                browser_key: None,
            },
        )
        .unwrap();
        let sid = match &browser {
            Role::Browser(sid) => sid.clone(),
            _ => panic!(),
        };
        connector_rx.try_recv().unwrap();
        browser_rx.try_recv().unwrap();
        handle(
            &s,
            2,
            true,
            "n",
            &mut browser,
            Incoming::Signal {
                session_id: sid.clone(),
                payload: "opaque".into(),
            },
        )
        .unwrap();
        assert!(connector_rx.try_recv().is_ok());
        assert!(
            handle(
                &s,
                2,
                true,
                "n",
                &mut browser,
                Incoming::Authorize {
                    session_id: sid.clone()
                }
            )
            .is_err()
        );
        assert!(browser_rx.try_recv().is_err());
        let mut owner = Role::Connector(machine.clone());
        handle(
            &s,
            1,
            false,
            "n",
            &mut owner,
            Incoming::Authorize {
                session_id: sid.clone(),
            },
        )
        .unwrap();
        assert!(browser_rx.try_recv().is_ok());
        assert!(
            handle(
                &s,
                1,
                false,
                "n",
                &mut owner,
                Incoming::Authorize {
                    session_id: sid.clone()
                }
            )
            .is_err()
        );
        // Four addresses with one pending join each: a fifth join from one of
        // them is refused, since nobody holds more than it does.
        for id in 3..7 {
            let _rx = peer_at(&s, id, id as u8);
            join(&s, id, &machine).unwrap();
        }
        let _rx = peer_at(&s, 7, 3);
        assert!(join(&s, 7, &machine).is_err());
        assert_eq!(s.registry.lock().unwrap().sessions.len(), 5);
        assert!(
            handle(
                &s,
                7,
                true,
                "n",
                &mut Role::Fresh,
                Incoming::Signal {
                    session_id: sid,
                    payload: "forged".into()
                }
            )
            .is_err()
        );
        cleanup(&s, 1);
        assert!(s.registry.lock().unwrap().sessions.is_empty());
        assert!(s.registry.lock().unwrap().rooms.is_empty());
    }
    /// The browser connections whose joins are still waiting, in order.
    fn pending(s: &Relay) -> Vec<u64> {
        let r = s.registry.lock().unwrap();
        let mut browsers: Vec<u64> = r
            .sessions
            .values()
            .filter(|v| !v.authorized)
            .map(|v| v.browser)
            .collect();
        browsers.sort();
        browsers
    }
    #[test]
    fn one_address_cannot_hold_every_pending_slot() {
        let s = state();
        let mut connector_rx = peer(&s, 1);
        let machine = "a".repeat(43);
        room(&s, &machine, 1);
        // Joins are made distinguishable in age without waiting.
        let age = |sid: &str, seconds: u64| {
            s.registry
                .lock()
                .unwrap()
                .sessions
                .get_mut(sid)
                .unwrap()
                .expires -= Duration::from_secs(seconds);
        };
        // One address keeps re-joining: it only ever replaces its own oldest
        // join, which is ended on both sides, and never exceeds its share.
        let mut hoarder: Vec<_> = (10..14).map(|id| peer_at(&s, id, 1)).collect();
        let first = join(&s, 10, &machine).unwrap();
        age(&first, 2);
        let second = join(&s, 11, &machine).unwrap();
        age(&second, 1);
        assert_eq!(pending(&s), [10, 11]);
        let third = join(&s, 12, &machine).unwrap();
        assert_eq!(pending(&s), [11, 12]);
        assert_eq!(text(&mut hoarder[0])["type"], "session");
        let ended = text(&mut hoarder[0]);
        assert_eq!(
            (&ended["type"], &ended["sessionId"]),
            (&json!("ended"), &json!(first))
        );
        let mut seen = vec![];
        while let Ok(message) = connector_rx.try_recv() {
            let Message::Text(text) = message.message else {
                panic!()
            };
            let value: Value = serde_json::from_str(&text).unwrap();
            seen.push((
                value["type"].as_str().unwrap().to_owned(),
                value["sessionId"].as_str().unwrap().to_owned(),
            ));
        }
        assert_eq!(
            seen,
            [
                ("session".to_owned(), first.clone()),
                ("session".to_owned(), second.clone()),
                ("ended".to_owned(), first),
                ("session".to_owned(), third.clone()),
            ]
        );
        // Everybody else still gets in: two more addresses fill the computer.
        let _others: Vec<_> = (20..23).map(|id| peer_at(&s, id, id as u8)).collect();
        join(&s, 20, &machine).unwrap();
        join(&s, 21, &machine).unwrap();
        assert_eq!(pending(&s), [11, 12, 20, 21]);
        // When it is full, a newcomer displaces the oldest join of the address
        // that holds the most, never one of an address with a single join.
        join(&s, 22, &machine).unwrap();
        assert_eq!(pending(&s), [12, 20, 21, 22]);
        // An authorized session is neither counted nor ever displaced.
        s.registry
            .lock()
            .unwrap()
            .sessions
            .get_mut(&third)
            .unwrap()
            .authorized = true;
        join(&s, 13, &machine).unwrap();
        assert_eq!(pending(&s), [13, 20, 21, 22]);
        assert!(s.registry.lock().unwrap().sessions[&third].authorized);
        // Slots are per computer.
        let _other_connector = peer(&s, 2);
        let other = "b".repeat(43);
        room(&s, &other, 2);
        let _rx = peer_at(&s, 30, 1);
        join(&s, 30, &other).unwrap();
        assert_eq!(pending(&s), [13, 20, 21, 22, 30]);
    }
    #[test]
    fn connector_ends_a_session_it_will_not_serve() {
        let s = state();
        let mut connector_rx = peer(&s, 1);
        let mut other_rx = peer(&s, 2);
        let machine = "a".repeat(43);
        room(&s, &machine, 1);
        room(&s, &"b".repeat(43), 2);
        let mut connector = Role::Connector(machine.clone());
        let mut other = Role::Connector("b".repeat(43));
        let end = |id: u64, role: &mut Role, sid: &str, reason: Option<&str>| {
            handle(
                &s,
                id,
                false,
                "n",
                role,
                Incoming::End {
                    session_id: sid.into(),
                    reason: reason.map(str::to_owned),
                },
            )
        };
        let mut browser_rx = peer(&s, 3);
        let sid = join(&s, 3, &machine).unwrap();
        text(&mut browser_rx);
        text(&mut connector_rx);
        // Only its own connector may end it; a browser or a stranger may not,
        // and an invented reason is a protocol violation.
        end(2, &mut other, &sid, None).unwrap();
        assert!(end(3, &mut Role::Browser(sid.clone()), &sid, None).is_err());
        assert!(end(1, &mut connector, &sid, Some("because")).is_err());
        assert!(end(1, &mut connector, "short", None).is_err());
        assert_eq!(s.registry.lock().unwrap().sessions.len(), 1);
        assert!(browser_rx.try_recv().is_err() && other_rx.try_recv().is_err());
        // A full computer: the browser learns why, then the session is gone.
        end(1, &mut connector, &sid, Some("busy")).unwrap();
        let error = text(&mut browser_rx);
        assert_eq!(
            (&error["type"], &error["code"]),
            (&json!("error"), &json!("computer-busy"))
        );
        assert_eq!(text(&mut browser_rx)["type"], "ended");
        assert_eq!(text(&mut connector_rx)["type"], "ended");
        assert!(s.registry.lock().unwrap().sessions.is_empty());
        // Ending it again, after the browser left, is not an error.
        end(1, &mut connector, &sid, None).unwrap();
        // Without a reason the browser just sees the session end.
        let mut browser_rx = peer(&s, 4);
        let sid = join(&s, 4, &machine).unwrap();
        text(&mut browser_rx);
        end(1, &mut connector, &sid, None).unwrap();
        assert_eq!(text(&mut browser_rx)["type"], "ended");
        // The wire form the connector sends.
        assert!(matches!(
            serde_json::from_str::<Incoming>(
                &json!({"type":"end","sessionId":sid,"reason":"busy"}).to_string()
            ),
            Ok(Incoming::End { .. })
        ));
        assert!(matches!(
            serde_json::from_str::<Incoming>(&json!({"type":"end","sessionId":sid}).to_string()),
            Ok(Incoming::End { reason: None, .. })
        ));
    }
    #[test]
    fn signals_are_bounded_as_sent_and_cost_only_their_sender() {
        let s = state();
        let mut connector_rx = peer(&s, 1);
        let machine = "a".repeat(43);
        room(&s, &machine, 1);
        let mut browser_rx = peer(&s, 2);
        let sid = join(&s, 2, &machine).unwrap();
        text(&mut browser_rx);
        text(&mut connector_rx);
        let mut browser = Role::Browser(sid.clone());
        let mut signal = |payload: String| {
            handle(
                &s,
                2,
                true,
                "n",
                &mut browser,
                Incoming::Signal {
                    session_id: sid.clone(),
                    payload,
                },
            )
        };
        // An unauthenticated browser cannot make the relay forward more than a
        // connector accepts, whether by size or by characters that grow when
        // escaped. The error closes that browser's socket, nothing else.
        assert!(signal("x".repeat(MAX_SIGNAL_MESSAGE + 1)).is_err());
        assert!(signal("x".repeat(MAX_SIGNAL_MESSAGE)).is_err());
        assert!(signal("\"".repeat(MAX_SIGNAL_MESSAGE / 2)).is_err());
        assert!(signal("\u{1}".repeat(MAX_SIGNAL_MESSAGE / 5)).is_err());
        assert!(connector_rx.try_recv().is_err());
        assert_eq!(s.registry.lock().unwrap().sessions.len(), 1);
        // The largest signal that is forwarded fits a connector with margin.
        signal("x".repeat(MAX_SIGNAL_MESSAGE - 128)).unwrap();
        let Message::Text(forwarded) = connector_rx.try_recv().unwrap().message else {
            panic!()
        };
        assert!(forwarded.len() <= MAX_SIGNAL_MESSAGE);
        signal("opaque \"sdp\"".into()).unwrap();
        assert_eq!(text(&mut connector_rx)["payload"], "opaque \"sdp\"");
    }
    #[test]
    fn a_peer_that_stops_reading_exhausts_only_its_own_byte_budget() {
        let s = state();
        // Nobody drains this connection's queue.
        let _slow = peer(&s, 1);
        let mut healthy = peer(&s, 2);
        let message = "x".repeat(MAX_SIGNAL_MESSAGE - 64);
        let send_to = |id: u64| send_text(&s.registry.lock().unwrap(), id, message.clone());
        let mut queued = 0;
        while send_to(1) {
            queued += 1;
        }
        // Far fewer than the 32 queue slots, and a small share of the global budget.
        assert!((1..32).contains(&queued));
        assert!(queued * message.len() <= PEER_QUEUE_BYTES);
        let global = s.registry.lock().unwrap().queue_budget.available_permits();
        assert!(global >= 64 * 1024 * 1024 - PEER_QUEUE_BYTES);
        // Everyone else is unaffected, and their bytes come back once written.
        assert!(send_to(2));
        healthy.try_recv().unwrap();
        for _ in 0..8 {
            assert!(send_to(2));
            drop(healthy.try_recv().unwrap());
        }
        assert!(!send_to(1));
        let r = s.registry.lock().unwrap();
        assert_eq!(r.queue_budget.available_permits(), global);
        assert_eq!(
            r.peers[&2].queue_budget.available_permits(),
            PEER_QUEUE_BYTES
        );
        // A largest signal always fits an idle connection.
        const { assert!(MAX_SIGNAL_MESSAGE * 2 <= PEER_QUEUE_BYTES) };
    }
    #[test]
    fn authorized_sessions_do_not_expire_while_endpoints_are_connected() {
        let s = state();
        let _browser = peer(&s, 1);
        let _connector = peer(&s, 2);
        s.registry.lock().unwrap().sessions.insert(
            "active".into(),
            Session {
                machine: "machine".into(),
                browser: 1,
                address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                connector: 2,
                authorized: true,
                expires: Instant::now() - Duration::from_secs(1),
                binding: None,
            },
        );
        expire(&s);
        assert_eq!(s.registry.lock().unwrap().sessions.len(), 1);
        cleanup(&s, 1);
        assert!(s.registry.lock().unwrap().sessions.is_empty());
    }
    #[test]
    fn turn_rest_and_expiration() {
        let config = RelayConfig {
            turn_urls: vec!["turn:turn.example:3478".into()],
            turn_secret: Some("s".repeat(32)),
            ..config()
        };
        let servers = ice(&config, "session").unwrap();
        let username = servers[0]["username"].as_str().unwrap();
        let expiry: u64 = username.split(':').next().unwrap().parse().unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!((now + 599..=now + 601).contains(&expiry));
        let mut mac =
            Hmac::<Sha1>::new_from_slice(config.turn_secret.as_ref().unwrap().as_bytes()).unwrap();
        mac.update(username.as_bytes());
        mac.verify_slice(
            &STANDARD
                .decode(servers[0]["credential"].as_str().unwrap())
                .unwrap(),
        )
        .unwrap();
        let s = state();
        let _rx = peer(&s, 1);
        s.registry.lock().unwrap().sessions.insert(
            "old".into(),
            Session {
                machine: "x".into(),
                browser: 1,
                address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                connector: 2,
                authorized: false,
                expires: Instant::now() - Duration::from_secs(1),
                binding: None,
            },
        );
        expire(&s);
        assert!(s.registry.lock().unwrap().sessions.is_empty());
    }

    // ---- Enterprise (Okta) mode -------------------------------------------------
    mod enterprise {
        use super::*;
        use crate::enterprise_grant::{Expected, verify};
        use crate::enterprise_oidc::mock::{Forge, Idp};
        use p256::ecdsa::{Signature, SigningKey, signature::Signer};

        const ORIGIN: &str = "https://relay.example";
        struct Fixture {
            idp: Arc<Idp>,
            e: Arc<Enterprise>,
            s: Arc<Relay>,
            key: SigningKey,
            machine: String,
        }
        use crate::enterprise_relay::Enterprise;
        async fn fixture() -> Fixture {
            let idp = Idp::start().await;
            let e = Enterprise::start(idp.policy(ORIGIN), ORIGIN.into())
                .await
                .unwrap();
            let s = Arc::new(Relay {
                config: RelayConfig {
                    enterprise: Some(e.clone()),
                    ..config()
                },
                registry: Mutex::new(Registry::default()),
                shutdown: watch::channel(false).0,
            });
            let key = SigningKey::from_slice(&[9u8; 32]).unwrap();
            let public =
                URL_SAFE_NO_PAD.encode(key.verifying_key().to_encoded_point(false).as_bytes());
            let machine = crate::relay_crypto::machine_id(&public).unwrap();
            Fixture {
                idp,
                e,
                s,
                key,
                machine,
            }
        }
        impl Fixture {
            fn register_message(&self, id_token: Option<String>) -> Incoming {
                let transcript = format!(
                    "herdr-register-v1\n{ORIGIN}\n{}\nnonce\n1.0.0",
                    self.machine
                );
                let signature: Signature = self.key.sign(transcript.as_bytes());
                Incoming::Register {
                    machine_id: self.machine.clone(),
                    public_key: URL_SAFE_NO_PAD
                        .encode(self.key.verifying_key().to_encoded_point(false).as_bytes()),
                    version: "1.0.0".into(),
                    nonce: "nonce".into(),
                    signature: URL_SAFE_NO_PAD.encode(signature.to_bytes()),
                    id_token,
                }
            }
            /// Registers the connector as `sub` on connection 1.
            async fn register(&self, sub: &str) -> (mpsc::Receiver<Outbound>, Role, Value) {
                let mut rx = peer(&self.s, 1);
                let token = self.idp.token(sub, Forge::default());
                let verified = self.e.verify_connector(&token, &self.machine).await.ok();
                let mut role = Role::Fresh;
                handle_authorized(
                    &self.s,
                    1,
                    false,
                    None,
                    verified,
                    "nonce",
                    &mut role,
                    self.register_message(Some(token)),
                )
                .unwrap();
                let registered = next(&mut rx);
                (rx, role, registered)
            }
            fn web_session(&self, sub: &str) -> String {
                let cookie = self
                    .e
                    .test_session(self.principal(sub), self.idp.issue_refresh(sub));
                let mut headers = HeaderMap::new();
                headers.insert(
                    header::COOKIE,
                    format!("{}={cookie}", self.e.test_cookie_name())
                        .parse()
                        .unwrap(),
                );
                self.e.session_key(&headers).unwrap()
            }
            fn principal(&self, sub: &str) -> Principal {
                Principal {
                    iss: self.idp.issuer.clone(),
                    sub: sub.into(),
                }
            }
            fn join(
                &self,
                id: u64,
                has_origin: bool,
                web_session: Option<&str>,
                browser_key: Option<String>,
            ) -> (mpsc::Receiver<Outbound>, Role, Result<()>) {
                let rx = peer(&self.s, id);
                let mut role = Role::Fresh;
                let result = handle_authorized(
                    &self.s,
                    id,
                    has_origin,
                    web_session,
                    None,
                    "n",
                    &mut role,
                    Incoming::Join {
                        machine_id: self.machine.clone(),
                        browser_key,
                    },
                );
                (rx, role, result)
            }
        }
        fn next(rx: &mut mpsc::Receiver<Outbound>) -> Value {
            match rx.try_recv().unwrap().message {
                Message::Text(text) => serde_json::from_str(&text).unwrap(),
                _ => panic!("expected text"),
            }
        }
        fn browser_key() -> String {
            crate::relay_crypto::Identity::ephemeral().public_key()
        }
        fn denial(result: Result<()>) -> Option<Denial> {
            result.unwrap_err().downcast_ref::<Denial>().copied()
        }

        #[tokio::test]
        async fn connector_registration_requires_a_verified_owner() {
            let f = fixture().await;
            let _rx = peer(&f.s, 1);
            // No token, or a token the relay could not validate: no room.
            for token in [None, Some("forged".to_owned())] {
                assert!(
                    handle_authorized(
                        &f.s,
                        1,
                        false,
                        None,
                        None,
                        "nonce",
                        &mut Role::Fresh,
                        f.register_message(token)
                    )
                    .is_err()
                );
            }
            assert!(f.s.registry.lock().unwrap().rooms.is_empty());
            let (_rx, _role, registered) = f.register("user-a").await;
            assert_eq!(registered["enterprise"]["owner"]["sub"], "user-a");
            assert_eq!(registered["enterprise"]["owner"]["iss"], f.idp.issuer);
            assert_eq!(registered["enterprise"]["grantKey"], f.e.grant_key());
            // The ordinary relay refuses a connector that expects enterprise mode.
            let plain = state();
            let _rx = peer(&plain, 1);
            assert!(
                handle(
                    &plain,
                    1,
                    false,
                    "nonce",
                    &mut Role::Fresh,
                    f.register_message(Some("token".into()))
                )
                .is_err()
            );
            let Json(mode) = super::super::mode(State(f.s.clone())).await;
            assert_eq!(mode["enterprise"]["required"], true);
            assert_eq!(mode["enterprise"]["issuer"], f.idp.issuer);
            let Json(mode) = super::super::mode(State(Arc::new(state()))).await;
            assert!(mode["enterprise"].is_null());
        }

        #[tokio::test]
        async fn only_the_owner_reaches_the_connector_and_the_grant_is_bound() {
            let f = fixture().await;
            let (mut connector, _role, _) = f.register("user-a").await;
            let owner = f.web_session("user-a");
            let stranger = f.web_session("user-b");
            let key = browser_key();
            // QR possession or a stored browser key without Okta sign-in.
            assert_eq!(
                denial(f.join(2, true, None, Some(key.clone())).2),
                Some(Denial::LoginRequired)
            );
            // A stale or invented cookie.
            assert_eq!(
                denial(f.join(3, true, Some("unknown"), Some(key.clone())).2),
                Some(Denial::LoginRequired)
            );
            // Another valid corporate user.
            assert_eq!(
                denial(f.join(4, true, Some(&stranger), Some(key.clone())).2),
                Some(Denial::OwnerMismatch)
            );
            // Custom clients: no Origin, no browser key, or a malformed one.
            assert!(f.join(5, false, Some(&owner), Some(key.clone())).2.is_err());
            assert!(f.join(6, true, Some(&owner), None).2.is_err());
            assert!(
                f.join(7, true, Some(&owner), Some("not-a-key".into()))
                    .2
                    .is_err()
            );
            // None of those created a session or told the connector anything.
            assert!(f.s.registry.lock().unwrap().sessions.is_empty());
            assert!(connector.try_recv().is_err());

            let (mut browser, role, result) = f.join(8, true, Some(&owner), Some(key.clone()));
            result.unwrap();
            let Role::Browser(sid) = role else { panic!() };
            // The browser never sees the grant; the connector gets it from the relay.
            assert!(next(&mut browser).get("grant").is_none());
            let session = next(&mut connector);
            let grant_key = f.e.grant_key();
            let principal = f.principal("user-a");
            let expected = Expected {
                key: &grant_key,
                owner: &principal,
                machine_id: &f.machine,
                context: ORIGIN,
                session_id: &sid,
                browser_key: Some(&key),
            };
            let (grant, _) =
                verify(&session["grant"], &expected, crate::enterprise_grant::now()).unwrap();
            assert_eq!(grant.sub, "user-a");
            // The same grant is useless for another user, computer, browser or session.
            let other = f.principal("user-b");
            let other_key = browser_key();
            for wrong in [
                Expected {
                    owner: &other,
                    ..Expected {
                        key: &grant_key,
                        owner: &principal,
                        machine_id: &f.machine,
                        context: ORIGIN,
                        session_id: &sid,
                        browser_key: Some(&key),
                    }
                },
                Expected {
                    machine_id: "another",
                    key: &grant_key,
                    owner: &principal,
                    context: ORIGIN,
                    session_id: &sid,
                    browser_key: Some(&key),
                },
                Expected {
                    session_id: "another",
                    key: &grant_key,
                    owner: &principal,
                    machine_id: &f.machine,
                    context: ORIGIN,
                    browser_key: Some(&key),
                },
                Expected {
                    browser_key: Some(&other_key),
                    key: &grant_key,
                    owner: &principal,
                    machine_id: &f.machine,
                    context: ORIGIN,
                    session_id: &sid,
                },
            ] {
                assert!(verify(&session["grant"], &wrong, crate::enterprise_grant::now()).is_err());
            }
        }

        #[tokio::test]
        async fn active_sessions_are_renewed_and_terminated_by_enforcement() {
            let f = fixture().await;
            let (mut connector, _role, _) = f.register("user-a").await;
            let owner = f.web_session("user-a");
            let key = browser_key();
            let (mut browser, role, result) = f.join(2, true, Some(&owner), Some(key.clone()));
            result.unwrap();
            let Role::Browser(sid) = role else { panic!() };
            next(&mut browser);
            next(&mut connector);
            // An authorized (established, possibly direct) session is still governed.
            f.s.registry
                .lock()
                .unwrap()
                .sessions
                .get_mut(&sid)
                .unwrap()
                .authorized = true;
            enforce(&f.s);
            assert!(connector.try_recv().is_err() && browser.try_recv().is_err());
            // Half a grant lifetime later the connector gets a fresh grant.
            f.s.registry
                .lock()
                .unwrap()
                .sessions
                .get_mut(&sid)
                .unwrap()
                .binding
                .as_mut()
                .unwrap()
                .granted = Instant::now() - Duration::from_secs(151);
            enforce(&f.s);
            let renewal = next(&mut connector);
            assert_eq!(renewal["type"], "grant");
            assert_eq!(renewal["sessionId"], sid);
            let (grant_key, principal) = (f.e.grant_key(), f.principal("user-a"));
            verify(
                &renewal["grant"],
                &Expected {
                    key: &grant_key,
                    owner: &principal,
                    machine_id: &f.machine,
                    context: ORIGIN,
                    session_id: &sid,
                    browser_key: Some(&key),
                },
                crate::enterprise_grant::now(),
            )
            .unwrap();
            enforce(&f.s);
            assert!(connector.try_recv().is_err());
            // Okta unreachable for longer than the bound: no renewal, session ended.
            f.e.test_age(Duration::from_secs(301));
            enforce(&f.s);
            let error = next(&mut browser);
            assert_eq!(error["code"], "enterprise-okta-unavailable");
            assert_eq!(next(&mut browser)["type"], "ended");
            assert_eq!(next(&mut connector)["type"], "ended");
            assert!(f.s.registry.lock().unwrap().sessions.is_empty());
        }

        #[tokio::test]
        async fn okta_revocation_ends_the_session_and_a_silent_connector_loses_its_room() {
            let f = fixture().await;
            let (mut connector, mut role, _) = f.register("user-a").await;
            let owner = f.web_session("user-a");
            let (mut browser, _role, result) = f.join(2, true, Some(&owner), Some(browser_key()));
            result.unwrap();
            next(&mut browser);
            next(&mut connector);
            f.idp.revoke("user-a");
            f.e.test_age(Duration::from_secs(200));
            f.e.test_maintain().await;
            enforce(&f.s);
            assert_eq!(next(&mut browser)["code"], "enterprise-login-required");
            assert_eq!(next(&mut connector)["type"], "ended");
            // Renewal must be by the same owner, with a valid token.
            let other =
                f.e.verify_connector(&f.idp.token("user-b", Forge::default()), &f.machine)
                    .await
                    .ok();
            assert!(
                handle_authorized(
                    &f.s,
                    1,
                    false,
                    None,
                    other,
                    "nonce",
                    &mut role,
                    Incoming::Renew {
                        id_token: "x".into()
                    }
                )
                .is_err()
            );
            assert!(
                handle_authorized(
                    &f.s,
                    1,
                    false,
                    None,
                    None,
                    "nonce",
                    &mut role,
                    Incoming::Renew {
                        id_token: "x".into()
                    }
                )
                .is_err()
            );
            let same =
                f.e.verify_connector(&f.idp.token("user-a", Forge::default()), &f.machine)
                    .await
                    .ok();
            handle_authorized(
                &f.s,
                1,
                false,
                None,
                same,
                "nonce",
                &mut role,
                Incoming::Renew {
                    id_token: "x".into(),
                },
            )
            .unwrap();
            // A connector that stops proving its owner is removed, socket included.
            f.s.registry
                .lock()
                .unwrap()
                .rooms
                .get_mut(&f.machine)
                .unwrap()
                .principal
                .as_mut()
                .unwrap()
                .1 = Instant::now() - Duration::from_secs(301);
            enforce(&f.s);
            let r = f.s.registry.lock().unwrap();
            assert!(r.rooms.is_empty() && !r.peers.contains_key(&1));
        }

        #[tokio::test]
        async fn real_socket_uses_the_cookie_and_exact_origin_and_static_routes_stay_harmless() {
            use futures_util::{SinkExt, StreamExt};
            use tokio_tungstenite::tungstenite::{Message as Wire, client::IntoClientRequest};
            let f = fixture().await;
            let (_connector, _role, _) = f.register("user-a").await;
            // Real connections must not reuse the fixture connector's identifier.
            f.s.registry.lock().unwrap().next_id = 100;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let app = routes(f.s.clone());
            tokio::spawn(async move {
                axum::serve(
                    listener,
                    app.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .await
                .unwrap();
            });
            let cookie_for = |sub: &str| {
                format!(
                    "{}={}",
                    f.e.test_cookie_name(),
                    f.e.test_session(f.principal(sub), f.idp.issue_refresh(sub))
                )
            };
            let attempt = |origin: Option<&'static str>, cookie: Option<String>| {
                let machine = f.machine.clone();
                async move {
                    let mut request = format!("ws://{addr}/relay/socket")
                        .into_client_request()
                        .unwrap();
                    if let Some(origin) = origin {
                        request
                            .headers_mut()
                            .insert(header::ORIGIN, origin.parse().unwrap());
                    }
                    if let Some(cookie) = cookie {
                        request
                            .headers_mut()
                            .insert(header::COOKIE, cookie.parse().unwrap());
                    }
                    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.ok()?;
                    socket.next().await?.ok()?; // challenge
                    socket
                        .send(Wire::Text(
                            json!({"type":"join","machineId":machine,"browserKey":browser_key()})
                                .to_string()
                                .into(),
                        ))
                        .await
                        .ok()?;
                    let reply: Value =
                        serde_json::from_str(socket.next().await?.ok()?.to_text().ok()?).ok()?;
                    Some(reply)
                }
            };
            // A foreign page cannot even open the socket with the user's cookie.
            assert!(
                attempt(Some("https://evil.example"), Some(cookie_for("user-a")))
                    .await
                    .is_none()
            );
            assert_eq!(
                attempt(Some(ORIGIN), None).await.unwrap()["code"],
                "enterprise-login-required"
            );
            assert_eq!(
                attempt(Some(ORIGIN), Some(cookie_for("user-b")))
                    .await
                    .unwrap()["code"],
                "enterprise-owner-mismatch"
            );
            assert_eq!(
                attempt(None, Some(cookie_for("user-a"))).await.unwrap()["type"],
                "error"
            );
            assert_eq!(
                attempt(Some(ORIGIN), Some(cookie_for("user-a")))
                    .await
                    .unwrap()["type"],
                "session"
            );
            // Pre-login surface: shell, mode and session probe only.
            let http = reqwest::Client::new();
            for (path, status) in [
                ("/", 200),
                ("/api/mode", 200),
                ("/healthz", 200),
                ("/enterprise/session", 401),
            ] {
                assert_eq!(
                    http.get(format!("http://{addr}{path}"))
                        .send()
                        .await
                        .unwrap()
                        .status()
                        .as_u16(),
                    status,
                    "{path}"
                );
            }
        }

        #[test]
        fn enterprise_mode_refuses_the_main_channel() {
            // Validation happens before any identity provider is contacted.
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let f = runtime.block_on(fixture());
            let base = RelayConfig {
                enterprise: Some(f.e.clone()),
                ..config()
            };
            assert!(base.validate().is_ok());
            assert!(
                RelayConfig {
                    base_path: "/main/".into(),
                    revision: Some("a".repeat(40)),
                    unix_socket: Some("/x.sock".into()),
                    ..base
                }
                .validate()
                .is_err()
            );
        }
    }
}
