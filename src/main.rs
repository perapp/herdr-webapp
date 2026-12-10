mod access;
mod attachments;
mod auth;
mod build_info;
mod commands;
mod component_updates;
mod config;
mod core;
mod dashboard;
mod dashboard_graphics;
mod enterprise_config;
mod enterprise_connector;
mod enterprise_grant;
mod enterprise_oidc;
mod enterprise_relay;
mod forwarded;
mod lan;
mod main_catalog;
mod notifications;
mod peer_service;
mod relay_catalog;
mod relay_channel;
mod relay_connector;
mod relay_crypto;
mod relay_main;
mod relay_pairings;
mod relay_server;
mod relay_wire;
mod shares;
mod terminal;
mod topology;
mod update;

use auth::{ApiError, Auth, error};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode, Uri, header},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
};
use clap::Parser;
use config::Config;
use core::Core;
use rust_embed::Embed;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{convert::Infallible, sync::Arc, time::Duration};

#[derive(Embed)]
#[folder = "frontend/dist/"]
struct Assets;

pub struct App {
    pub core: Arc<Core>,
    pub auth: Auth,
    pub updates: Arc<update::Updater>,
}
pub type Shared = Arc<App>;

pub fn build_revision() -> Option<&'static str> {
    option_env!("HERDR_BUILD_REVISION").filter(|s| relay_main::valid_revision(s))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = Config::parse();
    if config.package_version {
        println!("herdr-webapp {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if config.build_version {
        println!("herdr-webapp {}", build_info::VERSION);
        return Ok(());
    }
    if config.build_revision {
        println!("{}", build_revision().unwrap_or("unversioned"));
        return Ok(());
    }
    if config.licenses {
        print!(
            "{}\nLocally modified dependency: webrtc-ice 0.17.3\n{}",
            include_str!("../LICENSE"),
            include_str!("../vendor/webrtc-ice/LICENSE-MIT")
        );
        return Ok(());
    }
    // Discovered on every start, without arguments. Anything present but invalid
    // stops here: an enabled enterprise deployment never falls back to another mode.
    let allow_http_loopback = match &config.mode {
        Some(config::Mode::ServeRelay(options)) => options.allow_http_loopback,
        Some(config::Mode::ConnectRelay(options)) => options.allow_http_loopback,
        _ => false,
    };
    let enterprise =
        enterprise_config::discover(config.config_file.as_deref(), allow_http_loopback)?;
    match &config.mode {
        Some(config::Mode::ServeRelay(options)) => {
            let origin = config
                .public_origin
                .as_deref()
                .or(enterprise.as_ref().map(|policy| policy.relay_url.as_str()))
                .ok_or_else(|| {
                    anyhow::anyhow!("serve-relay requires --public-origin https://host")
                })?;
            let origin = relay_crypto::origin(origin, options.allow_http_loopback)?;
            anyhow::ensure!(
                enterprise.is_none() || (!options.enable_main && options.channel_base_path == "/"),
                "enterprise mode does not support the main channel; remove --enable-main"
            );
            let enterprise = match enterprise.clone() {
                Some(policy) => {
                    Some(enterprise_relay::Enterprise::start(policy, origin.clone()).await?)
                }
                None => None,
            };
            let is_main = options.channel_base_path == "/main/";
            anyhow::ensure!(
                !options.enable_main || !is_main,
                "main child cannot recursively enable main"
            );
            if is_main {
                anyhow::ensure!(
                    options.channel_revision.as_deref() == build_revision()
                        && build_revision().is_some(),
                    "main child revision must match compiled source provenance"
                );
                if let Ok(parent) = std::env::var("HERDR_MAIN_PARENT_PID") {
                    let expected: u32 = parent.parse()?;
                    anyhow::ensure!(
                        expected > 1 && unsafe { libc::getppid() } as u32 == expected,
                        "main parent identity changed"
                    );
                    tokio::spawn(async move {
                        loop {
                            tokio::time::sleep(Duration::from_secs(1)).await;
                            if unsafe { libc::getppid() } as u32 != expected {
                                std::process::exit(0);
                            }
                        }
                    });
                }
            }
            let catalog = options
                .release_dir
                .as_ref()
                .map(|path| -> anyhow::Result<Router> {
                    if is_main {
                        Ok(main_catalog::router(Arc::new(
                            main_catalog::MainCatalog::load(
                                path,
                                options.channel_revision.as_deref().unwrap_or_default(),
                            )?,
                        )))
                    } else {
                        Ok(relay_catalog::router(Arc::new(
                            relay_catalog::ReleaseCatalog::load(path, env!("CARGO_PKG_VERSION"))?,
                        )))
                    }
                })
                .transpose()?;
            let turn_secret = options
                .turn_secret_file
                .as_ref()
                .map(|path| -> anyhow::Result<String> {
                    let bytes = relay_crypto::read_private(path, 4096)?;
                    Ok(String::from_utf8(bytes)?.trim().to_owned())
                })
                .transpose()?;
            let main = if options.enable_main {
                let state_dir = options.main_state_dir.clone().unwrap_or_else(|| {
                    let base = std::env::var_os("XDG_STATE_HOME")
                        .map(std::path::PathBuf::from)
                        .unwrap_or_else(|| {
                            std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                                .join(".local/state")
                        });
                    base.join("herdr-webapp/main")
                });
                Some(relay_main::MainConfig {
                    state_dir: std::path::absolute(state_dir)?,
                    source: options.main_source,
                    artifact_base_url: options.main_artifact_base_url.clone(),
                    repository: options.main_repository.clone(),
                    branch: options.main_branch.clone(),
                    interval_seconds: options.main_update_interval,
                    build_jobs: options.main_build_jobs,
                    public_origin: origin.clone(),
                    turn_urls: options.turn_urls.clone(),
                    turn_secret_file: options
                        .turn_secret_file
                        .as_ref()
                        .map(std::path::absolute)
                        .transpose()?,
                    turn_ttl_seconds: options.turn_ttl_seconds,
                    allow_http_loopback: options.allow_http_loopback,
                })
            } else {
                None
            };
            return relay_server::run(
                relay_server::RelayConfig {
                    public_origin: origin,
                    base_path: options.channel_base_path.clone(),
                    revision: options.channel_revision.clone(),
                    unix_socket: options
                        .unix_socket
                        .as_ref()
                        .map(std::path::absolute)
                        .transpose()?,
                    main,
                    bind: config.bind,
                    port: config.port.unwrap_or(8080),
                    allow_insecure_loopback: options.allow_http_loopback,
                    turn_urls: options.turn_urls.clone(),
                    turn_secret,
                    turn_ttl_seconds: options.turn_ttl_seconds,
                    trusted_proxies: config.trusted_proxies.clone(),
                    enterprise,
                    ..Default::default()
                },
                catalog,
            )
            .await;
        }
        Some(config::Mode::ConnectRelay(options)) => {
            use sha2::{Digest, Sha256};
            let relay_url = options
                .relay_url
                .as_deref()
                .or(enterprise.as_ref().map(|policy| policy.relay_url.as_str()))
                .ok_or_else(|| {
                    anyhow::anyhow!("connect-relay requires --relay-url https://host")
                })?;
            let endpoint =
                relay_channel::RelayEndpoint::parse(relay_url, options.allow_http_loopback)?;
            let origin = endpoint.url();
            let state_dir = match &options.state_dir {
                Some(path) => std::path::absolute(path)?,
                None => {
                    let base = std::env::var_os("XDG_STATE_HOME")
                        .map(std::path::PathBuf::from)
                        .unwrap_or(
                            std::path::PathBuf::from(
                                std::env::var_os("HOME")
                                    .ok_or_else(|| anyhow::anyhow!("HOME is required"))?,
                            )
                            .join(".local/state"),
                        );
                    base.join("herdr-webapp/relay").join(
                        Sha256::digest(origin.as_bytes())
                            .iter()
                            .map(|b| format!("{b:02x}"))
                            .collect::<String>(),
                    )
                }
            };
            // The relay states whether Okta is required; local policy can only add to
            // that, never remove it. The main channel has no enterprise mode.
            let policy = enterprise_connector::resolve_policy(
                &endpoint.origin,
                &endpoint.path("/api/mode"),
                enterprise,
                options.allow_http_loopback,
            )
            .await?;
            let enrollment = match policy {
                None => None,
                Some(policy) => {
                    anyhow::ensure!(
                        endpoint.base_path == "/",
                        "enterprise mode does not support the main channel"
                    );
                    relay_crypto::ensure_private_dir(&state_dir)?;
                    if options.reset_pairings {
                        enterprise_connector::Enrollment::reset(&state_dir)?;
                    }
                    eprintln!(
                        "Enterprise mode ({}): Okta sign-in by this computer's owner is required.",
                        policy.source.display()
                    );
                    let prompt_file = state_dir.join("enterprise-login.json");
                    let interactive = std::io::IsTerminal::is_terminal(&std::io::stderr());
                    let announce = |prompt: &enterprise_oidc::DevicePrompt| {
                        if interactive {
                            eprintln!(
                                "\nSign in with Okta to enroll this computer:\n  {}\n  Code: {}\n(valid for {} minutes; waiting…)",
                                prompt
                                    .verification_uri_complete
                                    .as_deref()
                                    .unwrap_or(&prompt.verification_uri),
                                prompt.user_code,
                                prompt.expires_in / 60
                            );
                        } else {
                            // Captured logs are not private: leave the one-time code in owner-only state.
                            let _ = relay_crypto::write_private(
                                &prompt_file,
                                &serde_json::to_vec(
                                    &json!({"verificationUri":prompt.verification_uri,
                                    "verificationUriComplete":prompt.verification_uri_complete,
                                    "userCode":prompt.user_code,"expiresIn":prompt.expires_in}),
                                )
                                .unwrap_or_default(),
                            );
                            eprintln!(
                                "Okta sign-in required to enroll this computer. Instructions: {}",
                                prompt_file.display()
                            );
                        }
                    };
                    let enrollment =
                        enterprise_connector::Enrollment::open(policy, &state_dir, announce).await;
                    let _ = std::fs::remove_file(&prompt_file);
                    Some(enrollment?)
                }
            };
            return relay_connector::run(relay_connector::ConnectorConfig {
                enterprise: enrollment,
                relay_url: origin,
                core_socket: std::path::absolute(config.socket()?)?,
                state_dir,
                ready_file: options
                    .ready_file
                    .as_ref()
                    .map(std::path::absolute)
                    .transpose()?,
                allow_http_loopback: options.allow_http_loopback,
                force_turn: options.force_turn,
                reset_pairings: options.reset_pairings,
                no_dashboard: config.no_dashboard,
            })
            .await;
        }
        Some(config::Mode::Local) | None => {}
    }
    // No alternate listener: the LAN server authenticates with a token, not Okta.
    if let Some(policy) = &enterprise {
        anyhow::bail!(
            "enterprise mode is enabled by {}: direct LAN access is disabled. \
             Use `herdr-webapp connect-relay` to reach this computer through {}.",
            policy.source.display(),
            policy.relay_url
        );
    }
    if let Some(plan) = &config.update_helper {
        // Deliberately do not expose plan paths or subprocess diagnostics.
        return update::helper(plan).map_err(|_| {
            anyhow::anyhow!(
                "Update helper failed; inspect managed installation backup and lock before recovery"
            )
        });
    }
    if let Some(origin) = &config.public_origin {
        let uri: Uri = origin.parse()?;
        anyhow::ensure!(
            matches!(uri.scheme_str(), Some("http" | "https"))
                && uri.authority().is_some()
                && uri.path() == "/"
                && !origin.ends_with('/')
                && uri.query().is_none(),
            "--public-origin must be exactly scheme://host[:port], without a trailing slash or path"
        );
    }
    let token = config.token()?;
    let socket = std::path::absolute(config.socket()?)?;
    let token_path = std::path::absolute(config.token_path()?)?;
    let updates = update::Updater::startup()?;
    let core = Core::new(socket.clone());
    let notification_dir = token_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Token parent missing"))?
        .join("web-push");
    let notifications = notifications::Notifications::open(&notification_dir)?;
    let _ = core.notifications.set(notifications.clone());
    // Served by this process at /share/<token>, to anyone who can reach it.
    let _ = core.shares.set(shares::Shares::open(
        notification_dir.with_file_name("shares.json"),
        "share/".into(),
        false,
    )?);
    // Bound before the session store opens: the session cookie is named after
    // this server's port. Nothing is accepted until `serve` below.
    let listener = if let Some(port) = config.port {
        tokio::net::TcpListener::bind((config.bind, port)).await?
    } else {
        let mut found = None;
        for port in 8001..8101 {
            match tokio::net::TcpListener::bind((config.bind, port)).await {
                Ok(l) => {
                    found = Some(l);
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {}
                Err(e) => return Err(e.into()),
            }
        }
        found.ok_or_else(|| {
            anyhow::anyhow!("no free stable-app port from 8001 through 8100; use --port")
        })?
    };
    let address = listener.local_addr()?;
    let app = Arc::new(App {
        core: core.clone(),
        updates: updates.clone(),
        auth: Auth::persistent_with_token_path(
            token.clone(),
            config.public_origin.clone(),
            config.session_path()?,
            token_path.clone(),
            address.port(),
        )?
        .trust_proxies(config.trusted_proxies.clone()),
    });
    let push_owners = app
        .auth
        .notification_owners()
        .map_err(|_| anyhow::anyhow!("Access storage unavailable"))?;
    notifications.retain_owners(&push_owners).await?;
    tokio::spawn(notifications.observe(core.notification_events.subscribe()));
    updates.run_ready();
    let host = if config.bind.is_unspecified() {
        lan::address()
    } else {
        config.bind
    };
    let origin = config
        .public_origin
        .clone()
        .unwrap_or_else(|| format!("http://{}", std::net::SocketAddr::new(host, address.port())));
    let mut access_changes = app.auth.subscribe();
    let initial_access = app
        .auth
        .current_token_snapshot()
        .map_err(|_| anyhow::anyhow!("Access storage unavailable"))?;
    let dashboard = Arc::new(dashboard::Dashboard::start(
        &format!("{origin}/#token={}", initial_access.token),
        &socket.display().to_string(),
        config.no_dashboard,
        dashboard::Mode::Local,
    )?);
    let access_auth = app.clone();
    let access_display = dashboard.handle();
    let access_log = dashboard.clone();
    let access_logger = tokio::spawn(async move {
        let mut last_token = initial_access.token;
        let mut revision = initial_access.revision;
        let mut authenticated = initial_access.authenticated;
        if authenticated {
            access_display.first_authenticated_client();
        }
        while access_changes.changed().await.is_ok() {
            let Ok(snapshot) = access_auth.auth.current_token_snapshot() else {
                access_display.hide_private_link();
                access_log.log("Access storage unavailable; private link hidden");
                continue;
            };
            if snapshot.revision == revision {
                continue;
            }
            revision = snapshot.revision;
            if snapshot.token != last_token {
                // Hide before installing new credentials, even after an explicit reveal.
                access_display.hide_private_link();
                if access_display
                    .replace_url(format!("{origin}/#token={}", snapshot.token))
                    .is_err()
                {
                    access_log.log("Private link display could not be updated");
                }
                last_token = snapshot.token;
            }
            if snapshot.authenticated && !authenticated {
                access_display.first_authenticated_client();
                authenticated = true;
            }
        }
    });
    let mut status = core.state.subscribe();
    let logger = dashboard.clone();
    let status_logger = tokio::spawn(async move {
        let mut previous = String::new();
        while status.changed().await.is_ok() {
            let state = status.borrow_and_update();
            let message = if state["connected"] == true {
                "Core connected; topology and terminal status are live".to_owned()
            } else {
                format!(
                    "Core disconnected: {}",
                    state["error"].as_str().unwrap_or("unknown error")
                )
            };
            if previous != message {
                logger.log(&message);
                previous = message;
            }
        }
    });
    let mut restart_args = vec![
        "--bind".into(),
        config.bind.to_string(),
        "--port".into(),
        address.port().to_string(),
        "--core-socket".into(),
        socket.to_string_lossy().into_owned(),
        "--token-file".into(),
        token_path.to_string_lossy().into_owned(),
    ];
    if let Some(origin) = config.public_origin {
        restart_args.extend(["--public-origin".into(), origin]);
    }
    for proxy in &config.trusted_proxies {
        restart_args.extend(["--trusted-proxy".into(), proxy.to_string()]);
    }
    if config.no_dashboard {
        restart_args.push("--no-dashboard".into());
    }
    updates.configure(restart_args);
    updates.clone().automatic();
    tokio::spawn(core.monitor());
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let mut serve = Box::pin(serve(
        listener,
        router(app),
        Limits::local(),
        config.trusted_proxies.clone(),
        async {
            let _ = stopped.await;
        },
    ));
    tokio::select! {
        _ = &mut serve => {},
        _ = tokio::signal::ctrl_c() => { let _ = stop.send(()); let _ = tokio::time::timeout(Duration::from_secs(2), &mut serve).await; },
        _ = updates.shutdown.notified() => {
            // Long-lived SSE/WS clients must not hold the web process open indefinitely.
            let _ = stop.send(());
            let _ = tokio::time::timeout(Duration::from_secs(2), &mut serve).await;
        },
    }
    // Stop the only dashboard-owning task and restore its screen before exec.
    access_logger.abort();
    let _ = access_logger.await;
    status_logger.abort();
    let _ = status_logger.await;
    drop(dashboard);
    // In-place exec retains the foreground shell job and original service/TTY
    // stdio. CLOEXEC closes auth locks and sockets even if Arc tasks still exist.
    updates.exec_pending()?;
    Ok(())
}

/// What a peer may hold open before it has authenticated. `axum::serve` has
/// neither bound: any host that can reach the port could park idle or
/// half-sent connections until this process runs out of file descriptors.
#[derive(Clone, Copy)]
struct Limits {
    /// For a complete request head, on a new connection and again between
    /// keep-alive requests. Bodies, responses, event streams and upgraded
    /// (WebSocket) connections are not timed: uploads and terminals stay open.
    header_read: Duration,
    /// Open sockets, including event streams and WebSockets.
    connections: usize,
    /// One address (an IPv6 /64) cannot take every slot. A trusted proxy
    /// carries everyone's connections and is only bound by the total.
    per_address: usize,
}
impl Limits {
    fn local() -> Self {
        // Every terminal stream also holds a Core socket, and stores, updates
        // and attachments need files: leave half the descriptors for those.
        let mut files = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        let available = if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut files) } == 0 {
            usize::try_from(files.rlim_cur).unwrap_or(usize::MAX)
        } else {
            256
        };
        let connections = (available / 2).clamp(32, 512);
        Self {
            header_read: Duration::from_secs(15),
            connections,
            per_address: connections / 2,
        }
    }
}

/// The accepted socket owns its place under both caps for as long as it is
/// open. A WebSocket outlives hyper's connection future (the upgrade hands the
/// socket to the handler), so counting tasks instead would miss those.
struct Counted {
    stream: tokio::net::TcpStream,
    _slot: tokio::sync::OwnedSemaphorePermit,
    _address: Option<AddressSlot>,
}
struct AddressSlot {
    open: Arc<std::sync::Mutex<std::collections::HashMap<std::net::IpAddr, usize>>>,
    address: std::net::IpAddr,
}
impl Drop for AddressSlot {
    fn drop(&mut self) {
        let mut open = self.open.lock().unwrap();
        if let Some(count) = open.get_mut(&self.address) {
            *count -= 1;
            if *count == 0 {
                open.remove(&self.address);
            }
        }
    }
}
impl tokio::io::AsyncRead for Counted {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}
impl tokio::io::AsyncWrite for Counted {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.stream).poll_write(cx, buf)
    }
    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.stream).poll_flush(cx)
    }
    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.stream).poll_shutdown(cx)
    }
    fn poll_write_vectored(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }
    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }
}

/// `axum::serve` with a header-read timeout and connection caps: HTTP/1.1 with
/// upgrades, the peer address as `ConnectInfo`, and the same graceful stop.
/// Returns once `stop` resolves and in-flight requests have finished; the
/// caller bounds that wait, because event streams never finish on their own.
async fn serve(
    listener: tokio::net::TcpListener,
    app: Router,
    limits: Limits,
    trusted_proxies: Vec<std::net::IpAddr>,
    stop: impl Future<Output = ()>,
) {
    use tower::ServiceExt;
    let slots = Arc::new(tokio::sync::Semaphore::new(limits.connections));
    let open = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    let (closing, _) = tokio::sync::watch::channel(false);
    let (alive, mut finished) = tokio::sync::mpsc::channel::<()>(1);
    let mut stop = std::pin::pin!(stop);
    loop {
        // Take the slot before accepting: at the cap, new clients wait in the
        // kernel's backlog instead of costing a descriptor each.
        let slot = tokio::select! {
            _ = &mut stop => break,
            slot = slots.clone().acquire_owned() => slot.expect("never closed"),
        };
        let (stream, peer) = tokio::select! {
            _ = &mut stop => break,
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(e) => {
                    // The peer gave up, or descriptors ran out elsewhere in this
                    // process: wait for some to close rather than spin.
                    if !matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionRefused
                            | std::io::ErrorKind::ConnectionAborted
                            | std::io::ErrorKind::ConnectionReset
                    ) {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                    continue;
                }
            },
        };
        let canonical = peer.ip().to_canonical();
        let address = if trusted_proxies
            .iter()
            .any(|p| p.to_canonical() == canonical)
        {
            None
        } else {
            let address = auth::address_bucket(canonical);
            let mut counts = open.lock().unwrap();
            let count = counts.entry(address).or_insert(0usize);
            if *count >= limits.per_address {
                // Closed unanswered; this address's other connections still work.
                continue;
            }
            *count += 1;
            Some(AddressSlot {
                open: open.clone(),
                address,
            })
        };
        let io = hyper_util::rt::TokioIo::new(Counted {
            stream,
            _slot: slot,
            _address: address,
        });
        let app = app.clone();
        let mut closing = closing.subscribe();
        let alive = alive.clone();
        tokio::spawn(async move {
            let _alive = alive;
            let service = hyper::service::service_fn(
                move |mut request: axum::http::Request<hyper::body::Incoming>| {
                    // The socket peer; `Auth::client_addr` decides whether a
                    // forwarding header may speak for it.
                    request
                        .extensions_mut()
                        .insert(axum::extract::ConnectInfo(peer));
                    app.clone().oneshot(request)
                },
            );
            let mut connection = std::pin::pin!(
                hyper::server::conn::http1::Builder::new()
                    .timer(hyper_util::rt::TokioTimer::new())
                    .header_read_timeout(limits.header_read)
                    .serve_connection(io, service)
                    .with_upgrades()
            );
            let stopping = async move {
                let _ = closing.wait_for(|closing| *closing).await;
            };
            tokio::select! {
                _ = connection.as_mut() => {}
                _ = stopping => {
                    connection.as_mut().graceful_shutdown();
                    let _ = connection.await;
                }
            }
        });
    }
    drop(listener);
    closing.send_replace(true);
    drop(alive);
    // `None` once every connection task has dropped its sender.
    finished.recv().await;
}

fn local_mode() -> Value {
    json!({"mode":"local","version":relay_crypto::VERSION,"protocolVersion":relay_crypto::PROTOCOL_VERSION,"build":build_info::BuildInfo::current()})
}

pub fn router(app: Shared) -> Router {
    Router::new()
        .route("/api/mode", get(|| async { Json(local_mode()) }))
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/api/session", get(session))
        .route("/api/state", get(state))
        .route("/api/commands", get(commands::handle))
        .route("/api/events", get(events))
        .route("/api/rpc", post(rpc))
        .route("/api/topology", post(topology::handle))
        .route("/api/terminal", get(terminal::upgrade))
        .merge(notifications::routes())
        .merge(attachments::routes())
        .merge(shares::routes())
        .merge(update::routes())
        .merge(component_updates::routes())
        .merge(access::router(app.core.notifications.get().cloned()))
        .fallback(get(asset))
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .layer(axum::middleware::from_fn(auth::security_headers))
        .with_state(app)
}
#[derive(Deserialize)]
struct Login {
    token: String,
}
async fn login(
    State(app): State<Shared>,
    headers: HeaderMap,
    client: Option<axum::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    Json(body): Json<Login>,
) -> Result<Response, ApiError> {
    app.auth.same_origin(&headers, false)?;
    // Behind the documented HTTPS proxy every socket peer is the proxy; only an
    // operator-named proxy may say who the client was.
    let from = client.map(|c| app.auth.client_addr(c.0.0.ip(), &headers));
    match app.auth.login_from(from, &headers, &body.token) {
        Ok(cookie) => Ok((
            [(header::SET_COOKIE, cookie)],
            Json(json!({"authenticated":true})),
        )
            .into_response()),
        Err(e) => {
            tokio::time::sleep(Duration::from_millis(300)).await;
            Err(e)
        }
    }
}
async fn logout(State(app): State<Shared>, headers: HeaderMap) -> Result<Response, ApiError> {
    app.auth.require(&headers)?;
    app.auth.same_origin(&headers, false)?;
    Ok((
        [(header::SET_COOKIE, app.auth.logout(&headers)?)],
        Json(json!({"authenticated":false})),
    )
        .into_response())
}
async fn session(State(app): State<Shared>, headers: HeaderMap) -> Result<Response, ApiError> {
    app.auth.require(&headers)?;
    let mut response = Json(json!({"authenticated":true})).into_response();
    if let Some(cookie) = app.auth.renew_cookie(&headers) {
        response.headers_mut().insert(
            header::SET_COOKIE,
            cookie.parse().expect("generated cookie"),
        );
    }
    Ok(response)
}
async fn state(State(app): State<Shared>, headers: HeaderMap) -> Result<Json<Value>, ApiError> {
    app.auth.require(&headers)?;
    Ok(Json(app.core.state.borrow().clone()))
}
async fn events(
    State(app): State<Shared>,
    headers: HeaderMap,
) -> Result<Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>>, ApiError> {
    let mut access = app.auth.subscribe();
    app.auth.require(&headers)?;
    let mut state = app.core.state.subscribe();
    Ok(Sse::new(async_stream::stream! {
        loop {
            if !app.auth.authorized(&headers){break;}
            let data=state.borrow_and_update().to_string();
            yield Ok(Event::default().event("state").data(data));
            tokio::select! {
                result=state.changed()=>if result.is_err(){break;},
                result=access.changed()=>if result.is_err(){break;},
                _=tokio::time::sleep(Duration::from_secs(15))=>{},
            }
        }
    })
    .keep_alive(KeepAlive::default()))
}
#[derive(Deserialize)]
struct Rpc {
    method: String,
    #[serde(default = "empty_object")]
    params: Value,
}
fn empty_object() -> Value {
    json!({})
}
async fn rpc(
    State(app): State<Shared>,
    headers: HeaderMap,
    Json(body): Json<Rpc>,
) -> Result<Json<Value>, ApiError> {
    app.auth.require(&headers)?;
    app.auth.same_origin(&headers, false)?;
    // This is API surface control, not a shell sandbox. Authenticated users are fully trusted.
    let allowed = [
        "terminal.get",
        "terminal.run",
        "terminal.send",
        "terminal.keys",
        "terminal.interrupt",
        "terminal.list",
        "terminal.label",
        "doc.get",
        "machine.list",
    ];
    if !allowed.contains(&body.method.as_str()) {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "Method is not exposed by this initial web client",
        ));
    }
    let result = app.core.call(&body.method, body.params).await;
    Ok(Json(match result {
        Ok(v) => json!({"result":v}),
        Err(e) => json!({"error":{"message":e.to_string()}}),
    }))
}
async fn asset(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    if path.starts_with("api/") {
        return StatusCode::NOT_FOUND.into_response();
    }
    // Local installations resume the normal cookie-authenticated UI. Other
    // unknown paths remain 404; remembered computer routes belong to the relay.
    let path = if path.is_empty() || path == "launch" {
        "index.html"
    } else {
        path
    };
    if let Some(file) = Assets::get(path) {
        let mut response = (
            [(
                header::CONTENT_TYPE,
                mime_guess::from_path(path)
                    .first_or_octet_stream()
                    .to_string(),
            )],
            file.data,
        )
            .into_response();
        // Vite content-hashed files never change under the same name. Everything
        // else, including index.html and the service worker, stays no-store.
        if path.starts_with("assets/") && path.rsplit('/').next().is_some_and(|n| n.contains('-')) {
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                axum::http::HeaderValue::from_static("public, max-age=31536000, immutable"),
            );
        }
        response
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_mode_adds_build_without_changing_legacy_fields() {
        let mode = local_mode();
        assert_eq!(mode["mode"], "local");
        assert_eq!(mode["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(mode["build"]["version"], build_info::VERSION);
        assert_eq!(mode["protocolVersion"], relay_crypto::PROTOCOL_VERSION);
        assert_eq!(
            mode["build"],
            serde_json::to_value(build_info::BuildInfo::current()).unwrap()
        );
    }

    use axum::{body::Body, http::Request};
    use tower::ServiceExt;
    fn app() -> Shared {
        Arc::new(App {
            updates: update::Updater::development(),
            core: Core::new("/nonexistent".into()),
            auth: Auth::new("a".repeat(64), None),
        })
    }
    #[tokio::test]
    async fn protected_api_and_assets() {
        let a = router(app());
        let response = a
            .clone()
            .oneshot(Request::get("/api/state").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), 401);
        let response = a
            .clone()
            .oneshot(Request::get("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert!(response.headers().contains_key("content-security-policy"));
        assert_eq!(response.headers()["cache-control"], "no-store");
        for path in Assets::iter() {
            let response = a
                .clone()
                .oneshot(
                    Request::get(format!("/{path}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let hashed = path.starts_with("assets/") && path.contains('-');
            assert_eq!(
                response.headers()["cache-control"],
                if hashed {
                    "public, max-age=31536000, immutable"
                } else {
                    "no-store"
                },
                "{path}"
            );
        }
        let response = a
            .clone()
            .oneshot(Request::get("/api/nope").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), 404);
        let response = a
            .oneshot(
                Request::get("/api/state")
                    .header("authorization", format!("Bearer {}", "a".repeat(64)))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
    }
    #[tokio::test]
    async fn foreign_origin_login_denied() {
        let response = router(app())
            .oneshot(
                Request::post("/api/login")
                    .header("content-type", "application/json")
                    .header("host", "localhost:8001")
                    .header("origin", "http://evil.example")
                    .body(Body::from(json!({"token":"a".repeat(64)}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 403);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
        use http_body_util::BodyExt;
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            body["error"]["message"],
            "Origin does not match this server"
        );
    }
    #[tokio::test]
    async fn lan_browser_login_and_invalid_token_diagnostics() {
        let server = router(app());
        let request = |token: &str| {
            Request::post("/api/login")
                .header("content-type", "application/json")
                .header("host", "192.168.1.234:8001")
                .header("origin", "http://192.168.1.234:8001")
                .body(Body::from(json!({"token":token}).to_string()))
                .unwrap()
        };
        let ok = server
            .clone()
            .oneshot(request(&"a".repeat(64)))
            .await
            .unwrap();
        assert_eq!(ok.status(), 200);
        assert!(
            ok.headers()[header::SET_COOKIE]
                .to_str()
                .unwrap()
                .contains("HttpOnly")
        );
        // Opening the private link again in a signed-in browser keeps its session.
        let cookie = ok.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned();
        let mut again = request(&"a".repeat(64));
        again
            .headers_mut()
            .insert("cookie", cookie.split(';').next().unwrap().parse().unwrap());
        let again = server.clone().oneshot(again).await.unwrap();
        assert_eq!(again.status(), 200);
        assert_eq!(
            again.headers()[header::SET_COOKIE].to_str().unwrap(),
            cookie
        );
        let bad = server.oneshot(request("incorrect")).await.unwrap();
        assert_eq!(bad.status(), 401);
        use http_body_util::BodyExt;
        let body = bad.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["message"], "Invalid access token");
    }
    #[tokio::test]
    async fn login_throttle_follows_the_client_only_behind_a_trusted_proxy() {
        let proxy: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        let guesser: std::net::IpAddr = "203.0.113.7".parse().unwrap();
        let request = |forwarded: &str| {
            Request::post("/api/login")
                .header("content-type", "application/json")
                .header("host", "localhost:8001")
                .header("origin", "http://localhost:8001")
                .header("x-forwarded-for", forwarded)
                .extension(axum::extract::ConnectInfo(std::net::SocketAddr::new(
                    proxy, 40000,
                )))
                .body(Body::from(json!({"token":"a".repeat(64)}).to_string()))
                .unwrap()
        };
        let proxied = Arc::new(App {
            updates: update::Updater::development(),
            core: Core::new("/nonexistent".into()),
            auth: Auth::new("a".repeat(64), None).trust_proxies(vec![proxy]),
        });
        // Thirty wrong tokens from one client behind the proxy.
        for _ in 0..30 {
            let _ = proxied
                .auth
                .login_from(Some(guesser), &HeaderMap::new(), "wrong");
        }
        let server = router(proxied);
        let limited = server
            .clone()
            .oneshot(request("203.0.113.7"))
            .await
            .unwrap();
        assert_eq!(limited.status(), 429);
        // The left entry is the client's own claim; the proxy appended the right one.
        let limited = server
            .clone()
            .oneshot(request("198.51.100.1, 203.0.113.7"))
            .await
            .unwrap();
        assert_eq!(limited.status(), 429);
        let other = server.oneshot(request("203.0.113.8")).await.unwrap();
        assert_eq!(other.status(), 200);

        // Not configured: the header is the sender's claim and changes nothing.
        let direct = app();
        for _ in 0..30 {
            let _ = direct
                .auth
                .login_from(Some(proxy), &HeaderMap::new(), "wrong");
        }
        let spoofed = router(direct)
            .oneshot(request("203.0.113.8"))
            .await
            .unwrap();
        assert_eq!(spoofed.status(), 429);
    }

    mod serving {
        use super::*;
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpStream,
        };
        const WAIT: Duration = Duration::from_secs(10);

        fn test_router() -> Router {
            Router::new()
                .route("/", get(|| async { "ok" }))
                .route(
                    "/who",
                    get(
                        |client: axum::Extension<
                            axum::extract::ConnectInfo<std::net::SocketAddr>,
                        >| async move { client.0.0.ip().to_string() },
                    ),
                )
                .route(
                    "/size",
                    post(|body: axum::body::Bytes| async move { body.len().to_string() }),
                )
                .route(
                    "/stream",
                    get(|| async {
                        Sse::new(async_stream::stream! {
                            for n in 0..8 {
                                tokio::time::sleep(Duration::from_millis(150)).await;
                                yield Ok::<_, Infallible>(Event::default().data(n.to_string()));
                            }
                        })
                    }),
                )
                .route(
                    "/ws",
                    get(|upgrade: axum::extract::ws::WebSocketUpgrade| async {
                        upgrade.on_upgrade(|mut socket| async move {
                            while let Some(Ok(message)) = socket.recv().await {
                                if socket.send(message).await.is_err() {
                                    break;
                                }
                            }
                        })
                    }),
                )
        }
        struct Server {
            address: std::net::SocketAddr,
            stop: tokio::sync::oneshot::Sender<()>,
            done: tokio::task::JoinHandle<()>,
        }
        async fn start(limits: Limits, trusted: Vec<std::net::IpAddr>) -> Server {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
            let done = tokio::spawn(serve(listener, test_router(), limits, trusted, async {
                let _ = stopped.await;
            }));
            Server {
                address,
                stop,
                done,
            }
        }
        fn limits(header_read: Duration, connections: usize, per_address: usize) -> Limits {
            Limits {
                header_read,
                connections,
                per_address,
            }
        }
        /// Everything the server sends until it closes the connection.
        async fn until_closed(stream: &mut TcpStream) -> String {
            let mut reply = Vec::new();
            tokio::time::timeout(WAIT, stream.read_to_end(&mut reply))
                .await
                .expect("server did not close the connection")
                .ok();
            String::from_utf8_lossy(&reply).into_owned()
        }
        async fn fetch(address: std::net::SocketAddr, path: &str) -> String {
            let mut stream = TcpStream::connect(address).await.unwrap();
            stream
                .write_all(
                    format!("GET {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n")
                        .as_bytes(),
                )
                .await
                .unwrap();
            until_closed(&mut stream).await
        }

        #[tokio::test]
        async fn idle_and_half_sent_requests_are_closed_but_streams_and_uploads_are_not() {
            let server = start(limits(Duration::from_millis(300), 16, 16), vec![]).await;
            let started = std::time::Instant::now();
            // Says nothing at all.
            let mut silent = TcpStream::connect(server.address).await.unwrap();
            // Starts a request head and never finishes it.
            let mut partial = TcpStream::connect(server.address).await.unwrap();
            partial
                .write_all(b"GET / HTTP/1.1\r\nHost: test\r\nX-Slow: ")
                .await
                .unwrap();
            // Finishes one request, then idles on the kept-alive connection.
            let mut kept = TcpStream::connect(server.address).await.unwrap();
            kept.write_all(b"GET / HTTP/1.1\r\nHost: test\r\n\r\n")
                .await
                .unwrap();
            assert!(!until_closed(&mut silent).await.contains("200 OK"));
            assert!(!until_closed(&mut partial).await.contains("200 OK"));
            let reply = until_closed(&mut kept).await;
            assert!(reply.starts_with("HTTP/1.1 200 OK") && reply.ends_with("ok"));
            assert!(started.elapsed() >= Duration::from_millis(300));

            // An event stream runs for four times the limit, uninterrupted.
            let stream = fetch(server.address, "/stream").await;
            assert!(
                stream.contains("data: 0") && stream.contains("data: 7"),
                "{stream}"
            );
            // So does an upload whose body trickles in after a prompt head.
            let mut upload = TcpStream::connect(server.address).await.unwrap();
            upload
                .write_all(
                    b"POST /size HTTP/1.1\r\nHost: test\r\nContent-Length: 8\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            for _ in 0..8 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                upload.write_all(b"x").await.unwrap();
            }
            let reply = until_closed(&mut upload).await;
            assert!(
                reply.starts_with("HTTP/1.1 200 OK") && reply.ends_with('8'),
                "{reply}"
            );
            // And a WebSocket that stays quiet for longer than the limit.
            use futures_util::{SinkExt, StreamExt};
            use tokio_tungstenite::tungstenite::Message;
            let (mut socket, _) =
                tokio_tungstenite::connect_async(format!("ws://{}/ws", server.address))
                    .await
                    .unwrap();
            tokio::time::sleep(Duration::from_millis(900)).await;
            socket.send(Message::text("still here")).await.unwrap();
            let echoed = tokio::time::timeout(WAIT, socket.next()).await.unwrap();
            assert_eq!(echoed.unwrap().unwrap(), Message::text("still here"));
            // The handler sees the socket peer.
            assert!(fetch(server.address, "/who").await.ends_with("127.0.0.1"));
            drop(socket);
            server.stop.send(()).unwrap();
            tokio::time::timeout(WAIT, server.done)
                .await
                .unwrap()
                .unwrap();
        }

        #[tokio::test]
        async fn one_address_cannot_take_every_connection_and_sockets_count_until_closed() {
            // A long header limit: connections below are refused by the cap alone.
            let server = start(limits(Duration::from_secs(60), 8, 2), vec![]).await;
            let (socket, _) =
                tokio_tungstenite::connect_async(format!("ws://{}/ws", server.address))
                    .await
                    .unwrap();
            let idle = TcpStream::connect(server.address).await.unwrap();
            // Wait until both are counted: accepting is asynchronous.
            let mut refused = String::from("200 OK");
            for _ in 0..100 {
                refused = fetch(server.address, "/").await;
                if !refused.contains("200 OK") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(refused, "", "a third connection must be closed unanswered");
            // The upgraded WebSocket still holds its place; closing it frees one.
            drop(socket);
            let mut served = String::new();
            for _ in 0..100 {
                served = fetch(server.address, "/").await;
                if served.contains("200 OK") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(served.contains("200 OK"), "{served}");
            drop(idle);

            // A trusted proxy carries every client and is bound by the total only.
            let proxied = start(
                limits(Duration::from_secs(60), 8, 1),
                vec!["127.0.0.1".parse().unwrap()],
            )
            .await;
            let _held = [
                TcpStream::connect(proxied.address).await.unwrap(),
                TcpStream::connect(proxied.address).await.unwrap(),
            ];
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(fetch(proxied.address, "/").await.contains("200 OK"));
        }

        #[tokio::test]
        async fn at_the_total_cap_new_clients_wait_instead_of_costing_descriptors() {
            let server = start(limits(Duration::from_secs(60), 2, 8), vec![]).await;
            let first = TcpStream::connect(server.address).await.unwrap();
            let _second = TcpStream::connect(server.address).await.unwrap();
            let waiting = tokio::spawn(fetch(server.address, "/"));
            tokio::time::sleep(Duration::from_millis(400)).await;
            assert!(!waiting.is_finished());
            drop(first);
            let reply = tokio::time::timeout(WAIT, waiting).await.unwrap().unwrap();
            assert!(reply.contains("200 OK"), "{reply}");
            let local = Limits::local();
            assert!((32..=512).contains(&local.connections));
            assert!(local.per_address < local.connections && local.per_address >= 16);
            assert!(local.header_read >= Duration::from_secs(5));
        }
    }
}
