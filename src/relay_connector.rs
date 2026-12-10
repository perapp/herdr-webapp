//! Outbound-only authenticated relay endpoint. Signaling never carries Core operations.
use crate::{
    core::{Core, Plain},
    enterprise_connector::{Enrollment, GrantClock, Proof},
    enterprise_grant::fingerprint,
    peer_service::{PeerMessage, PeerService},
    relay_crypto::{self, Identity},
    relay_pairings::Pairings,
    relay_wire::{self, FrameDecoder},
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::IsTerminal,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Mutex, Semaphore, mpsc},
    task::JoinSet,
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};
use url::Url;
use webrtc::{
    api::APIBuilder,
    data_channel::{RTCDataChannel, data_channel_message::DataChannelMessage},
    ice_transport::ice_server::RTCIceServer,
    peer_connection::{
        configuration::RTCConfiguration, peer_connection_state::RTCPeerConnectionState,
        policy::ice_transport_policy::RTCIceTransportPolicy,
        sdp::session_description::RTCSessionDescription,
    },
};

// Browser budget: 32 terminals, two uploads and control, with some headroom.
const MAX_CONCURRENT_CHANNELS: usize = 40;
const MESSAGE_SEND_TIMEOUT: Duration = Duration::from_secs(2);
const RELAY_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const RELAY_PING_INTERVAL: Duration = Duration::from_secs(15);
const RELAY_IDLE_TIMEOUT: Duration = Duration::from_secs(45);
/// Largest relay message this connector reads. Nothing the relay sends comes
/// close, and a forwarded signal must fit with room to spare.
const MAX_RELAY_MESSAGE: usize = 700 * 1024;
const _: () = assert!(crate::relay_server::MAX_SIGNAL_MESSAGE + 64 * 1024 <= MAX_RELAY_MESSAGE);
/// Browsers served at once, counting those still authenticating.
const MAX_SESSIONS: usize = 4;
/// A registration that served this long was a working connection.
const RELAY_STABLE: Duration = Duration::from_secs(10);

/// Reconnect delay: 1 s doubling to 30 s while connecting or registering keeps
/// failing, and from 1 s again after a connection that worked. The loss of an
/// established connection is an error like any other, so without the reset a
/// long-running connector ends up waiting 30 s after every network change.
/// A registration that is lost within seconds still backs off: a relay that
/// keeps dropping it, or a second connector started with a copy of this
/// identity (each registration replaces the other), must not spin.
#[derive(Default)]
struct Backoff(u32);
impl Backoff {
    /// `served`: how long the previous attempt stayed registered, if it did.
    fn next(&mut self, served: Option<Duration>) -> Duration {
        if served.is_some_and(|served| served >= RELAY_STABLE) {
            self.0 = 0;
        }
        let delay = (1u64 << self.0.min(5)).min(30);
        self.0 = self.0.saturating_add(1);
        Duration::from_secs(delay)
    }
}
/// The session of a relay message too large to read in full, when that is
/// certain: only a forwarded `signal` carries data a browser chose, and only
/// its own session should pay for it. The payload is skipped, never stored.
/// Anything else that large is the relay breaking the protocol.
fn oversized_signal_session(text: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Head {
        r#type: String,
        #[serde(rename = "sessionId")]
        session_id: String,
    }
    let head: Head = serde_json::from_str(text).ok()?;
    (head.r#type == "signal" && valid_session_id(&head.session_id)).then_some(head.session_id)
}
fn valid_session_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && !id.contains('\n')
}
/// Asks the relay to end a session this connector will not serve, so its
/// browser fails at once instead of waiting out the join deadline. `busy` adds
/// the one reason a browser can explain. An older relay closes the connection
/// on an unknown message, so only one that announced `registered.end` is told;
/// otherwise the session is dropped here and times out there, as before.
fn end_session(relay_ends: bool, outgoing: &mpsc::Sender<Value>, id: &str, busy: bool) {
    if relay_ends {
        // A full queue only delays the browser until the relay's own deadline.
        let _ = outgoing.try_send(end_message(id, busy));
    }
}
fn end_message(id: &str, busy: bool) -> Value {
    let mut end = json!({"type":"end","sessionId":id});
    if busy {
        end["reason"] = json!("busy");
    }
    end
}

/// Detects a relay socket that died silently, as after switching networks or
/// waking from sleep: the old TCP connection is never reset, so a read alone
/// would wait forever while the relay has long since dropped this computer.
struct RelayLiveness {
    seen: tokio::time::Instant,
    pinged: tokio::time::Instant,
}
impl RelayLiveness {
    fn new(now: tokio::time::Instant) -> Self {
        Self {
            seen: now,
            pinged: now,
        }
    }
    /// Any frame from the relay, including the pong to our own ping.
    fn received(&mut self, now: tokio::time::Instant) {
        self.seen = now;
    }
    fn lost(&self, now: tokio::time::Instant) -> bool {
        now.duration_since(self.seen) > RELAY_IDLE_TIMEOUT
    }
    /// True at most once per interval; the caller then sends one ping.
    fn ping_due(&mut self, now: tokio::time::Instant) -> bool {
        let due = now.duration_since(self.pinged) >= RELAY_PING_INTERVAL;
        if due {
            self.pinged = now;
        }
        due
    }
}

pub struct ConnectorConfig {
    pub relay_url: String,
    pub core_socket: PathBuf,
    pub state_dir: PathBuf,
    pub ready_file: Option<PathBuf>,
    pub allow_http_loopback: bool,
    pub force_turn: bool,
    pub reset_pairings: bool,
    pub no_dashboard: bool,
    /// Enabled enterprise mode: the Okta-enrolled owner of this computer.
    pub enterprise: Option<Arc<Enrollment>>,
}
const SHARES_NEED_RELAY: &str =
    "This relay does not serve shared pane links yet. Update the relay and try again.";
const SHARES_ENTERPRISE: &str =
    "Shared pane links are public, so they are not available with enterprise sign-in.";
/// Answer one public shared-pane request. The token is a credential: no logging.
async fn answer_share(core: Arc<Core>, request: Value, outgoing: mpsc::Sender<Value>) {
    let id = request["requestId"].clone();
    let (status, body) = match (core.shares.get(), request["token"].as_str()) {
        (Some(shares), Some(token)) => {
            match shares.public(&core, token, request["since"].as_str()).await {
                crate::shares::Public::Missing => (404, Value::Null),
                crate::shares::Public::Unchanged => (304, Value::Null),
                crate::shares::Public::Page(page) => (200, page.to_json()),
            }
        }
        _ => (404, Value::Null),
    };
    let mut reply = json!({"type":"shared","requestId":id,"status":status,"body":body});
    // Heavily escaped text must not exceed the relay's message bound.
    if reply.to_string().len() > 1_900_000 {
        reply = json!({"type":"shared","requestId":id,"status":503});
    }
    let _ = outgoing.send(reply).await;
}
fn accepted_payload(computer_name: Option<&str>) -> Value {
    let mut payload = json!({"kind":"accepted","version":crate::build_info::VERSION,"protocolVersion":1,"build":crate::build_info::BuildInfo::current()});
    if let Some(name) = computer_name {
        // Metadata comes from the local native Core, never from relay messages.
        let name: String = name.chars().filter(|c| !c.is_control()).take(128).collect();
        if !name.trim().is_empty() {
            payload["computerName"] = json!(name.trim());
        }
    }
    payload
}

fn origin_url(input: &str, allow_loopback: bool) -> Result<crate::relay_channel::RelayEndpoint> {
    crate::relay_channel::RelayEndpoint::parse(input, allow_loopback)
}
fn transcript(origin: &str, machine: &str, session: &str, seq: u64, body: &str) -> String {
    format!("herdr-signal-v1\n{origin}\n{machine}\n{session}\n{seq}\n{body}")
}
fn verify_envelope(
    value: &Value,
    key: &str,
    origin: &str,
    machine: &str,
    session: &str,
    previous: &mut u64,
) -> Result<Value> {
    ensure!(value["kind"] == "signed", "expected signed signaling");
    let seq = value["seq"]
        .as_u64()
        .context("missing signaling sequence")?;
    ensure!(
        seq > *previous && seq <= 9_007_199_254_740_991,
        "signaling replay or invalid sequence"
    );
    let body = value["body"].as_str().context("missing signed body")?;
    ensure!(body.len() <= 512 * 1024, "signaling body too large");
    relay_crypto::verify(
        key,
        transcript(origin, machine, session, seq, body).as_bytes(),
        value["signature"].as_str().context("missing signature")?,
    )?;
    let body = serde_json::from_str(body)?;
    *previous = seq;
    Ok(body)
}
struct Endpoint {
    identity: Arc<Identity>,
    origin: String,
    machine: String,
    pairings: Arc<Mutex<Pairings>>,
    core: Arc<Core>,
    force_turn: bool,
    outgoing: mpsc::Sender<Value>,
    dashboard: Option<crate::dashboard::DashboardHandle>,
    /// Enrollment plus the grant key this relay registration presented.
    enterprise: Option<(Arc<Enrollment>, String)>,
}
impl Endpoint {
    async fn signed(&self, session: &str, seq: u64, body: Value) -> Result<()> {
        let body = serde_json::to_string(&body)?;
        let signature = self
            .identity
            .sign(transcript(&self.origin, &self.machine, session, seq, &body).as_bytes());
        self.send(json!({"type":"signal","sessionId":session,"payload":json!({"kind":"signed","seq":seq,"body":body,"signature":signature}).to_string()})).await
    }
    async fn send(&self, value: Value) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(2), self.outgoing.send(value)).await??;
        Ok(())
    }
}
async fn receive(rx: &mut mpsc::Receiver<Value>) -> Result<Value> {
    tokio::time::timeout(Duration::from_secs(30), rx.recv())
        .await?
        .context("session ended")
}
fn payload(value: &Value) -> Result<Value> {
    ensure!(value["type"] == "signal", "unexpected session message");
    let text = value["payload"]
        .as_str()
        .context("missing signal payload")?;
    ensure!(text.len() <= 600 * 1024, "signal too large");
    Ok(serde_json::from_str(text)?)
}
struct ReservationGuard {
    pairings: Arc<Mutex<Pairings>>,
    session: String,
}
impl Drop for ReservationGuard {
    fn drop(&mut self) {
        let pairings = self.pairings.clone();
        let session = self.session.clone();
        tokio::spawn(async move {
            pairings.lock().await.release(&session);
        });
    }
}
struct ConnectionGuard(Arc<webrtc::peer_connection::RTCPeerConnection>);
impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        let pc = self.0.clone();
        tokio::spawn(async move {
            let _ = pc.close().await;
        });
    }
}
async fn session(
    endpoint: Arc<Endpoint>,
    id: String,
    mut incoming: mpsc::Receiver<Value>,
    clock: Option<Arc<GrantClock>>,
) {
    // RAII also releases reservations if bounded supervisor shutdown aborts a worker.
    let _reservation = ReservationGuard {
        pairings: endpoint.pairings.clone(),
        session: id.clone(),
    };
    let result = session_inner(endpoint.clone(), &id, &mut incoming, clock.clone()).await;
    endpoint.pairings.lock().await.release(&id);
    if let (Some((enrollment, _)), Some(clock)) = (&endpoint.enterprise, clock) {
        enrollment.audit.log(
            "session-end",
            json!({"sub":clock.sub,"machineId":endpoint.machine,"session":fingerprint(&id),
                "browser":fingerprint(&clock.browser_key),
                "reason":result.err().map(|e| e.to_string()).unwrap_or_else(|| "closed".into())}),
        );
    }
}
async fn session_inner(
    e: Arc<Endpoint>,
    id: &str,
    incoming: &mut mpsc::Receiver<Value>,
    clock: Option<Arc<GrantClock>>,
) -> Result<()> {
    // Fail closed if an enterprise endpoint ever reaches here without a grant.
    ensure!(
        e.enterprise.is_none() || clock.is_some(),
        "enterprise authorization missing"
    );
    let auth = payload(&receive(incoming).await?)?;
    ensure!(auth["kind"] == "auth", "expected authentication");
    let key = auth["publicKey"]
        .as_str()
        .context("missing browser key")?
        .to_owned();
    relay_crypto::machine_id(&key)?;
    // The Okta grant names one browser key. Neither the pairing secret nor a
    // previously trusted key is accepted from any other browser, or without it.
    if let Some(clock) = &clock {
        ensure!(
            clock.browser_key == key,
            "enterprise authorization names a different browser"
        );
    }
    let nonce = auth["nonce"].as_str().context("missing nonce")?;
    ensure!(
        (16..=256).contains(&nonce.len()) && !nonce.contains('\n'),
        "invalid nonce"
    );
    let proof = auth["proof"].as_str().context("missing proof")?;
    let pairing = match auth["mode"].as_str() {
        Some("pair") => true,
        Some("resume") => false,
        _ => bail!("invalid auth mode"),
    };
    let message = format!(
        "herdr-auth-v1\n{}\n{}\n{id}\n{key}\n{nonce}",
        e.origin, e.machine
    );
    let (generation, mut changes) = {
        let mut pairings = e.pairings.lock().await;
        if pairing {
            pairings.reserve(id, message.as_bytes(), proof)?;
        } else {
            ensure!(pairings.known(&key), "unknown browser key");
            relay_crypto::verify(&key, message.as_bytes(), proof)?;
        }
        (pairings.generation(), pairings.subscribe())
    };
    let ready = Arc::new(AtomicBool::new(false));
    let work = session_authenticated(
        e.clone(),
        id,
        incoming,
        key.clone(),
        pairing,
        generation,
        ready.clone(),
    );
    tokio::pin!(work);
    let authorization = async {
        match &clock {
            Some(clock) => clock.expired().await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(authorization);
    loop {
        tokio::select! {
            biased;
            // Also ends an established direct WebRTC connection: dropping `work`
            // closes the peer connection and every Core channel.
            _ = &mut authorization => bail!("enterprise authorization expired without renewal"),
            changed = changes.changed() => {
                changed?;
                let pairings = e.pairings.lock().await;
                ensure!(ready.load(Ordering::SeqCst) && pairings.authorized_at(&key, generation), "browser authorization revoked during handshake/session");
            },
            result = &mut work => return result,
        }
    }
}
#[allow(clippy::too_many_arguments)]
async fn session_authenticated(
    e: Arc<Endpoint>,
    id: &str,
    incoming: &mut mpsc::Receiver<Value>,
    key: String,
    pairing: bool,
    generation: u64,
    ready: Arc<AtomicBool>,
) -> Result<()> {
    // Read a fresh native hello on each authenticated connection, including renames.
    let hello = e
        .core
        .call("hello", json!({"generation":1,"framed":false}))
        .await?;
    e.signed(id, 1, accepted_payload(hello["core"]["name"].as_str()))
        .await?;
    e.send(json!({"type":"authorize","sessionId":id})).await?;
    let mut ice = None;
    let mut offer = None;
    let mut seq = 0;
    while ice.is_none() || offer.is_none() {
        let value = receive(incoming).await?;
        if value["type"] == "ice" {
            ensure!(ice.is_none(), "duplicate ICE authorization");
            let entries = value["iceServers"]
                .as_array()
                .context("missing ICE servers")?;
            ensure!(entries.len() <= 8, "too many ICE servers");
            let mut servers = Vec::new();
            for entry in entries {
                let urls: Vec<String> = serde_json::from_value(entry["urls"].clone())?;
                ensure!(
                    urls.len() <= 8 && urls.iter().all(|u| u.len() <= 2048),
                    "invalid ICE URLs"
                );
                servers.push(RTCIceServer {
                    urls,
                    username: entry["username"].as_str().unwrap_or("").into(),
                    credential: entry["credential"].as_str().unwrap_or("").into(),
                });
            }
            ice = Some(servers);
        } else {
            ensure!(offer.is_none(), "duplicate offer");
            let body =
                verify_envelope(&payload(&value)?, &key, &e.origin, &e.machine, id, &mut seq)?;
            ensure!(body["kind"] == "offer", "expected offer");
            offer = Some(RTCSessionDescription::offer(
                body["sdp"]
                    .as_str()
                    .context("missing offer SDP")?
                    .to_owned(),
            )?);
        }
    }
    let api = APIBuilder::new().build();
    let pc = Arc::new(
        api.new_peer_connection(RTCConfiguration {
            ice_servers: ice.unwrap(),
            ice_transport_policy: if e.force_turn {
                RTCIceTransportPolicy::Relay
            } else {
                RTCIceTransportPolicy::All
            },
            ..Default::default()
        })
        .await?,
    );
    let _connection = ConnectionGuard(pc.clone());
    let (channels_tx, mut channels_rx) = mpsc::channel(MAX_CONCURRENT_CHANNELS);
    pc.on_data_channel(Box::new(move |channel| {
        let tx = channels_tx.clone();
        Box::pin(async move {
            if let Err(error) = tx.try_send(channel) {
                let _ = error.into_inner().close().await;
            }
        })
    }));
    let (failed_tx, mut failed_rx) = mpsc::channel(1);
    pc.on_peer_connection_state_change(Box::new(move |state| {
        let tx = failed_tx.clone();
        Box::pin(async move {
            if matches!(
                state,
                RTCPeerConnectionState::Failed
                    | RTCPeerConnectionState::Closed
                    | RTCPeerConnectionState::Disconnected
            ) {
                let _ = tx.try_send(());
            }
        })
    }));
    let mut handlers = JoinSet::new();
    let result: Result<()> = async {
        pc.set_remote_description(offer.unwrap()).await?;
        let answer = pc.create_answer(None).await?;
        let mut gathered = pc.gathering_complete_promise().await;
        pc.set_local_description(answer).await?;
        tokio::select! {
            gathered = tokio::time::timeout(Duration::from_secs(30), gathered.recv()) => { gathered?; },
            _ = incoming.recv() => bail!("session ended during ICE gathering"),
            _ = failed_rx.recv() => bail!("peer connection failed during ICE gathering"),
        }
        let local = pc.local_description().await.context("missing local SDP")?;
        e.signed(id, 2, json!({"kind":"answer","sdp":local.sdp})).await?;
        let control = Arc::new(AtomicBool::new(false));
        let service = PeerService::for_peer(e.core.clone(), key.clone()).with_access(e.pairings.clone()).with_generation(generation).with_dashboard(e.dashboard.clone());
        let channel_budget = Arc::new(Semaphore::new(MAX_CONCURRENT_CHANNELS));
        let hello_deadline = tokio::time::sleep(Duration::from_secs(30));
        tokio::pin!(hello_deadline);
        loop { tokio::select! {
            _ = &mut hello_deadline, if !ready.load(Ordering::SeqCst) => bail!("control hello timed out"),
            _ = failed_rx.recv() => break,
            value = incoming.recv() => { if value.is_none() { break; } bail!("unexpected post-answer signaling"); },
            Some(channel) = channels_rx.recv() => {
                let Ok(permit) = channel_budget.clone().try_acquire_owned() else {
                    let _ = channel.close().await;
                    continue;
                };
                let label = channel.label();
                let is_control = label == "herdr-control-v1";
                if is_control {
                    if control.swap(true, Ordering::SeqCst) { let _ = channel.close().await; bail!("duplicate control channel"); }
                } else if !ready.load(Ordering::SeqCst) { let _ = channel.close().await; continue; }
                let e = e.clone(); let id = id.to_owned(); let key = key.clone(); let ready = ready.clone(); let service = service.clone();
                handlers.spawn(async move {
                    // Release admission on every exit, including abort and panic.
                    let _permit = permit;
                    let outcome = serve_data_channel(channel.clone(), service, e, id, key, pairing, generation, ready).await;
                    let _ = channel.close().await;
                    (is_control, outcome.is_ok())
                });
            },
            Some(done) = handlers.join_next(), if !handlers.is_empty() => {
                if channel_completion_ends_session(done) { break; }
            },
        } }
        Ok(())
    }.await;
    handlers.abort_all();
    while handlers.join_next().await.is_some() {}
    let _ = pc.close().await;
    result
}
// Terminal/upload failures belong to their channel, not the authenticated peer.
// Control termination and task failures still tear down every channel fail-closed.
fn channel_completion_ends_session(
    done: std::result::Result<(bool, bool), tokio::task::JoinError>,
) -> bool {
    !matches!(done, Ok((false, _)))
}

#[allow(clippy::too_many_arguments)]
async fn serve_data_channel(
    dc: Arc<RTCDataChannel>,
    service: PeerService,
    e: Arc<Endpoint>,
    session: String,
    key: String,
    pairing: bool,
    generation: u64,
    ready: Arc<AtomicBool>,
) -> Result<()> {
    let label = dc.label().to_owned();
    let limit = if label == "herdr-control-v1" {
        2 * 1024 * 1024
    } else {
        64 * 1024
    };
    ensure!(
        label == "herdr-control-v1"
            || label.starts_with("herdr-terminal-v1:")
            || label.starts_with("herdr-upload-v1:"),
        "unknown channel"
    );
    ensure!(
        dc.ordered() && dc.max_retransmits().is_none() && dc.max_packet_lifetime().is_none(),
        "channel must be reliable and ordered"
    );
    let (packets, mut packet_rx) = mpsc::channel::<Vec<u8>>(64);
    let closed = Arc::new(AtomicBool::new(false));
    let bad = closed.clone();
    let close_dc = Arc::downgrade(&dc);
    dc.on_message(Box::new(move |message: DataChannelMessage| {
        let tx = packets.clone();
        let bad = bad.clone();
        let close_dc = close_dc.clone();
        Box::pin(async move {
            if message.is_string
                || message.data.len() > 16384
                || tx.try_send(message.data.to_vec()).is_err()
            {
                bad.store(true, Ordering::SeqCst);
                if let Some(dc) = close_dc.upgrade() {
                    let _ = dc.close().await;
                }
            }
        })
    }));
    let closed_flag = closed.clone();
    dc.on_close(Box::new(move || {
        let flag = closed_flag.clone();
        Box::pin(async move {
            flag.store(true, Ordering::SeqCst);
        })
    }));
    let (application_tx, application_rx) = mpsc::channel(32);
    let (out_tx, mut out_rx) = mpsc::channel(32);
    let mut decoder = FrameDecoder::new(limit);
    let mut next = 1u32;
    if label == "herdr-control-v1" {
        let hello = tokio::time::timeout(Duration::from_secs(15), async {
            let mut alive = tokio::time::interval(Duration::from_millis(100));
            loop {
                let packet = tokio::select! {
                    _ = alive.tick() => {
                        ensure!(!closed.load(Ordering::SeqCst), "channel closed before hello");
                        decoder.check_expired()?;
                        continue;
                    },
                    packet = packet_rx.recv() => packet.context("channel closed before hello")?,
                };
                if let Some((kind, bytes)) = decoder.push(&packet)? {
                    ensure!(kind == 0, "hello must be text");
                    let hello: Value = serde_json::from_slice(&bytes)?;
                    ensure!(
                        hello["type"] == "hello"
                            && hello["protocolVersion"] == 1
                            && hello["sessionId"] == session,
                        "invalid control hello"
                    );
                    return Ok::<(), anyhow::Error>(());
                }
            }
        })
        .await?;
        hello?;
        {
            let mut pairings = e.pairings.lock().await;
            ensure!(
                pairings.generation() == generation,
                "authentication generation revoked"
            );
            pairings.complete(&session, &key, pairing)?;
            if let Some(notifications) = e.core.notifications.get() {
                notifications.authorize_owner(&key).await;
            }
        }
        if let Some(dashboard) = &e.dashboard {
            dashboard.first_authenticated_client();
        }
        if let Some((enrollment, _)) = &e.enterprise {
            enrollment.audit.log(
                "session-start",
                json!({"sub":enrollment.owner.sub,"machineId":e.machine,"session":fingerprint(&session),
                    "browser":fingerprint(&key),"paired":pairing}),
            );
        }
        // Persistence/authentication precede anything the browser can observe.
        // A failed ready send exits this control handler and tears down the session.
        ready.store(true, Ordering::SeqCst);
        send_message(
            &dc,
            &mut next,
            PeerMessage::Text(
                json!({"type":"ready","protocolVersion":1,"version":crate::build_info::VERSION})
                    .to_string(),
            ),
        )
        .await?;
    }
    ensure!(ready.load(Ordering::SeqCst), "control not ready");
    let service_future = service.serve_channel(&label, application_rx, out_tx);
    tokio::pin!(service_future);
    let mut alive = tokio::time::interval(Duration::from_millis(100));
    let mut output_open = true;
    loop {
        tokio::select! {
            result = &mut service_future => {
                // One-shot services enqueue their final result before returning.
                // Completion must not race that queued response or a clean sender EOF.
                while let Ok(message) = out_rx.try_recv() {
                    send_message(&dc, &mut next, message).await?;
                }
                return result;
            },
            _ = alive.tick() => {
                ensure!(!closed.load(Ordering::SeqCst), "channel closed");
                decoder.check_expired()?;
            },
            packet = packet_rx.recv() => {
                let packet = packet.context("channel closed")?;
                if let Some((kind, bytes)) = decoder.push(&packet)? {
                    let message = if kind == 0 { PeerMessage::Text(String::from_utf8(bytes)?) } else { PeerMessage::Binary(bytes) };
                    tokio::time::timeout(Duration::from_secs(2), application_tx.send(message)).await??;
                }
            },
            message = out_rx.recv(), if output_open => {
                if let Some(message) = message { send_message(&dc, &mut next, message).await?; }
                else { output_open = false; }
            },
        }
    }
}
async fn send_message(dc: &RTCDataChannel, next: &mut u32, message: PeerMessage) -> Result<()> {
    let (kind, bytes) = match message {
        PeerMessage::Text(text) => (0, text.into_bytes()),
        PeerMessage::Binary(bytes) => (1, bytes),
    };
    let id = *next;
    *next = next
        .checked_add(1)
        .context("channel message IDs exhausted")?;
    send_packets(relay_wire::encode(kind, id, &bytes)?, |packet| async move {
        while dc.buffered_amount().await + packet.len() > 512 * 1024 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        dc.send(&packet.into()).await?;
        Ok(())
    })
    .await
}

async fn send_packets<F, Fut>(packets: Vec<Vec<u8>>, mut send: F) -> Result<()>
where
    F: FnMut(Vec<u8>) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    // One deadline covers the entire logical message, including buffer pressure.
    // Receive/liveness processing can therefore be delayed by at most two seconds,
    // not two seconds per fragment of a potentially very large message.
    tokio::time::timeout(MESSAGE_SEND_TIMEOUT, async {
        for packet in packets {
            send(packet).await?;
        }
        Ok::<(), anyhow::Error>(())
    })
    .await?
}

fn pairing_login(pairings: &Pairings, root_url: &str) -> Result<String> {
    let fragment = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&pairings.capability)?);
    Ok(format!("{root_url}#pair={fragment}"))
}

const PAIRING_CAPACITY_STATUS: &str = "Browser pairing limit reached (64). Trusted browsers and active terminals remain connected. Rotate private access in Settings to trust new browsers.";
const PAIRING_PENDING_STATUS: &str =
    "Private access is temporarily unavailable; retry after the current enrollment completes.";
const PAIRING_WRITE_STATUS: &str = "Pairing code unavailable: private state could not be updated. Check state directory ownership, permissions and free space; retrying automatically. Trusted browsers are unaffected.";

/// No transport dependency: retry publishing the stable capability even during
/// healthy connections, registration, and reconnect backoff. Never auto-rotate.
async fn pairing_lifecycle(
    pairings: Arc<Mutex<Pairings>>,
    root_url: String,
    dashboard: Option<Arc<crate::dashboard::Dashboard>>,
) {
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Never Debug/log this value: an available display contains the private URL.
    let mut displayed: Option<Result<String, &'static str>> = None;
    loop {
        interval.tick().await;
        let display = {
            let mut pairings = pairings.lock().await;
            pairing_display(&mut pairings, &root_url)
        };
        if displayed.as_ref() == Some(&display) {
            continue;
        }
        if let Some(card) = &dashboard {
            match &display {
                Ok(login) => {
                    if card.update_link(login).is_err() {
                        card.unavailable("Pairing display could not be updated; retrying automatically. Trusted browsers are unaffected.");
                        continue;
                    }
                }
                Err(status) => card.unavailable(status),
            }
        } else if let Err(status) = &display {
            // Captured/headless output gets recovery instructions, never credentials.
            eprintln!("{status}");
        }
        displayed = Some(display);
    }
}

fn pairing_display(pairings: &mut Pairings, root_url: &str) -> Result<String, &'static str> {
    pairings.refresh().map_err(|_| PAIRING_WRITE_STATUS)?;
    if pairings.at_capacity() {
        return Err(PAIRING_CAPACITY_STATUS);
    }
    if !pairings.available() {
        return Err(PAIRING_PENDING_STATUS);
    }
    pairing_login(pairings, root_url).map_err(|_| PAIRING_WRITE_STATUS)
}

pub async fn run(config: ConnectorConfig) -> Result<()> {
    let endpoint = origin_url(&config.relay_url, config.allow_http_loopback)?;
    let origin = endpoint.url();
    let url = Url::parse(&endpoint.root_url())?;
    relay_crypto::ensure_private_dir(&config.state_dir)?;
    let _state_lock = relay_crypto::lock_private(&config.state_dir.join("connector.lock"))?;
    endpoint.bind_state(&config.state_dir)?;
    ensure!(
        config.enterprise.is_none() || endpoint.base_path == "/",
        "enterprise mode does not support the main channel"
    );
    let identity = Arc::new(Identity::load_or_create(
        &config.state_dir.join("identity.json"),
    )?);
    let machine = identity.machine_id();
    let pairings = Arc::new(Mutex::new(Pairings::load(
        &config.state_dir,
        machine.clone(),
        identity.public_key(),
        config.reset_pairings,
    )?));
    pairings
        .lock()
        .await
        .set_channel(endpoint.base_path == "/main/")?;
    // A real native handshake must precede registration/readiness; never spawn Core.
    Plain::connect(&config.core_socket, false)
        .await
        .map_err(|_| anyhow::anyhow!("local Core handshake failed"))?;
    let core = Core::new(config.core_socket.clone());
    let notifications =
        crate::notifications::Notifications::open(&config.state_dir.join("web-push"))?;
    // Pairings is the authoritative durable allowlist, not notifications.json:
    // a previous rotation may have committed before push cleanup failed.
    let authorized_owners = pairings.lock().await.authorized_owners();
    notifications.retain_owners(&authorized_owners).await?;
    let _ = core.notifications.set(notifications.clone());
    // Public pane links name this computer, so its relay can find who answers.
    let shares = crate::shares::Shares::open(
        config.state_dir.join("shares.json"),
        format!("share/{machine}/"),
        config.reset_pairings,
    )?;
    shares.set_unsupported(Some(SHARES_NEED_RELAY));
    let _ = core.shares.set(shares);
    // Dropping the set aborts both process-lifetime workers on every exit path.
    let mut background = JoinSet::new();
    background.spawn(notifications.observe(core.notification_events.subscribe()));
    background.spawn(core.clone().monitor());
    if let Some(enrollment) = &config.enterprise {
        background.spawn(enrollment.clone().maintain());
    }
    let mut socket_url = url.clone();
    socket_url
        .set_scheme(if url.scheme() == "https" { "wss" } else { "ws" })
        .map_err(|_| anyhow::anyhow!("invalid relay scheme"))?;
    socket_url.set_path(&endpoint.path("/relay/socket"));
    // Do not expose pairing credentials to captured/non-interactive logs. Tests can
    // read owner-only pairing.json; interactive sessions get the pinned native QR.
    let dashboard = if std::io::stdout().is_terminal() {
        let pairing = pairings.lock().await;
        let login = if pairing.at_capacity() {
            String::new()
        } else {
            pairing_login(&pairing, &endpoint.root_url())?
        };
        Some(Arc::new(crate::dashboard::Dashboard::start(
            &login,
            &config.core_socket.to_string_lossy(),
            config.no_dashboard,
            crate::dashboard::Mode::Relay,
        )?))
    } else {
        None
    };
    // The launcher restarted us for an update: say so where the user is looking.
    if let (Some(card), Ok(note)) = (&dashboard, std::env::var("HERDR_CONNECTOR_UPDATE_NOTE")) {
        let note: String = note.chars().take(200).collect();
        if !note.trim().is_empty() {
            card.log(&note);
        }
    }
    background.spawn(pairing_lifecycle(
        pairings.clone(),
        endpoint.root_url(),
        dashboard.clone(),
    ));
    let mut backoff = Backoff::default();
    let mut stop = Box::pin(shutdown_signal());
    loop {
        let mut request = socket_url.as_str().into_client_request()?;
        // HTTP Origin remains authority-only; signed transcripts use endpoint.url().
        request
            .headers_mut()
            .insert("Origin", endpoint.origin.parse()?);
        let connected = tokio::select! { _ = &mut stop => break, result = tokio::time::timeout(RELAY_CONNECT_TIMEOUT, connect_async(request)) => result };
        let mut served = None;
        if let Ok(Ok((socket, _))) = connected {
            if let Some(card) = &dashboard {
                card.log("Relay connected; authenticating registration.");
            }
            let mut registered = None;
            let outcome = relay_connection(
                socket,
                identity.clone(),
                origin.clone(),
                machine.clone(),
                pairings.clone(),
                core.clone(),
                &config,
                dashboard.as_deref(),
                &mut stop,
                &mut registered,
            )
            .await;
            served = registered.map(|at: std::time::Instant| at.elapsed());
            clear_ready(&config.ready_file);
            if let Some(enrollment) = &config.enterprise
                && matches!(*enrollment.proofs().borrow(), Proof::Revoked)
            {
                background.abort_all();
                drop(dashboard);
                bail!(
                    "Okta no longer authorizes this computer's owner. All access has ended; \
                     start the connector again to sign in."
                );
            }
            if matches!(outcome, Ok(true)) {
                break;
            }
        }
        if let Some(card) = &dashboard {
            card.log("Relay connection lost. Reconnecting without replaying application input.");
        }
        tokio::select! { _ = &mut stop => break, _ = tokio::time::sleep(backoff.next(served)) => {} }
    }
    clear_ready(&config.ready_file);
    background.abort_all();
    while background.join_next().await.is_some() {}
    Ok(())
}
#[allow(clippy::too_many_arguments)] // One connection borrows the process identity, state and shutdown future.
async fn relay_connection<S>(
    mut socket: tokio_tungstenite::WebSocketStream<S>,
    identity: Arc<Identity>,
    origin: String,
    machine: String,
    pairings: Arc<Mutex<Pairings>>,
    core: Arc<Core>,
    config: &ConnectorConfig,
    dashboard: Option<&crate::dashboard::Dashboard>,
    stop: &mut std::pin::Pin<Box<impl std::future::Future<Output = ()>>>,
    // Set once this connection is registered and ready, whatever ends it later.
    registered_at: &mut Option<std::time::Instant>,
) -> Result<bool>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let challenge = tokio::select! {
        _ = &mut *stop => return Ok(true),
        value = tokio::time::timeout(Duration::from_secs(10), socket.next()) => value?.context("relay closed")??,
    };
    let challenge: Value = serde_json::from_str(challenge.to_text()?)?;
    ensure!(challenge["type"] == "challenge", "missing relay challenge");
    let nonce = challenge["nonce"]
        .as_str()
        .context("missing challenge nonce")?;
    ensure!(
        (16..=256).contains(&nonce.len()) && !nonce.contains('\n'),
        "invalid relay challenge"
    );
    let version = crate::build_info::VERSION;
    let signature = identity
        .sign(format!("herdr-register-v1\n{origin}\n{machine}\n{nonce}\n{version}").as_bytes());
    let mut register = json!({"type":"register","machineId":machine,"publicKey":identity.public_key(),"version":version,"nonce":nonce,"signature":signature});
    let mut proofs = config.enterprise.as_ref().map(|e| e.proofs());
    if let (Some(enrollment), Some(proofs)) = (&config.enterprise, &mut proofs) {
        proofs.mark_unchanged();
        register["idToken"] = json!(enrollment.current_token()?);
    }
    let mut proved = register["idToken"].as_str().unwrap_or("").to_owned();
    socket
        .send(Message::Text(register.to_string().into()))
        .await?;
    let registered = tokio::select! {
        _ = &mut *stop => return Ok(true),
        value = tokio::time::timeout(Duration::from_secs(10), socket.next()) => value?.context("relay closed")??,
    };
    let registered: Value = serde_json::from_str(registered.to_text()?)?;
    ensure!(
        registered["type"] == "registered" && registered["machineId"] == machine,
        "registration rejected"
    );
    // The relay must enforce the same owner, and hand over its grant key. A relay
    // that does not is not the enterprise deployment this connector requires.
    let enterprise = match &config.enterprise {
        Some(enrollment) => {
            let key = registered["enterprise"]["grantKey"]
                .as_str()
                .context("relay does not enforce enterprise authorization")?;
            relay_crypto::machine_id(key)?;
            ensure!(
                registered["enterprise"]["owner"]["iss"] == enrollment.owner.iss.as_str()
                    && registered["enterprise"]["owner"]["sub"] == enrollment.owner.sub.as_str(),
                "relay registered a different owner"
            );
            Some((enrollment.clone(), key.to_owned()))
        }
        None => {
            ensure!(
                registered["enterprise"].is_null(),
                "relay requires enterprise authorization; restart the connector"
            );
            None
        }
    };
    // Registration may follow a long reconnect backoff: do not reuse a stale
    // startup handshake as evidence that Core is still available for readiness.
    tokio::select! {
        _ = &mut *stop => return Ok(true),
        result = Plain::connect(&config.core_socket, false) => {
            result.map_err(|_| anyhow::anyhow!("local Core readiness handshake failed"))?;
        }
    }
    if let Some(path) = &config.ready_file {
        let mut ready = json!({"schemaVersion":1,"pid":std::process::id(),"version":version,"packageVersion":env!("CARGO_PKG_VERSION"),"protocolVersion":1,"ready":true});
        if crate::relay_channel::RelayEndpoint::parse(
            &config.relay_url,
            config.allow_http_loopback,
        )?
        .base_path
            == "/main/"
        {
            ready["channel"] = json!("main");
            ready["revision"] = json!(crate::build_revision().unwrap_or(""));
        }
        relay_crypto::write_private(path, &serde_json::to_vec(&ready)?)?;
    }
    *registered_at = Some(std::time::Instant::now());
    let relay_ends = registered["end"] == true;
    if let Some(card) = dashboard {
        card.log(
            "Relay registration authenticated; Core ready. Scan the pairing QR in your browser.",
        );
    }
    let (outgoing, mut output) = mpsc::channel(64);
    // Only a relay that says so understands the announcement and sends requests.
    if let Some(shares) = core.shares.get() {
        if config.enterprise.is_some() {
            shares.set_unsupported(Some(SHARES_ENTERPRISE));
        } else if registered["shares"] == true {
            socket
                .send(Message::Text(json!({"type":"shares"}).to_string().into()))
                .await?;
            shares.set_unsupported(None);
        } else {
            shares.set_unsupported(Some(SHARES_NEED_RELAY));
        }
    }
    let share_output = outgoing.clone();
    let mut share_requests = JoinSet::new();
    let endpoint = Arc::new(Endpoint {
        identity,
        origin,
        machine,
        pairings,
        core,
        force_turn: config.force_turn,
        outgoing,
        dashboard: dashboard.map(crate::dashboard::Dashboard::handle),
        enterprise,
    });
    let mut sessions = HashMap::<String, (mpsc::Sender<Value>, Option<Arc<GrantClock>>)>::new();
    let mut workers = JoinSet::new();
    let mut shutdown = false;
    let mut liveness = RelayLiveness::new(tokio::time::Instant::now());
    let mut watchdog = tokio::time::interval(Duration::from_secs(5));
    let result: Result<()> = async {
        loop { tokio::select! {
            _ = &mut *stop => { shutdown = true; break; },
            _ = watchdog.tick() => {
                let now = tokio::time::Instant::now();
                ensure!(!liveness.lost(now), "relay connection went silent");
                if liveness.ping_due(now) {
                    tokio::time::timeout(Duration::from_secs(5), socket.send(Message::Ping(Vec::new().into()))).await??;
                }
            },
            // Owner re-verification: forward each fresh proof, and stop serving
            // as soon as the last one is revoked or older than the recheck bound.
            changed = async { match &mut proofs { Some(p) => p.changed().await, None => std::future::pending().await } } => {
                changed?;
                let enrollment = config.enterprise.as_ref().context("enterprise state missing")?;
                let token = enrollment.current_token()?;
                if token == proved { continue; }
                proved.clone_from(&token);
                tokio::time::timeout(Duration::from_secs(5), socket.send(Message::Text(json!({"type":"renew","idToken":token}).to_string().into()))).await??;
            },
            Some(value) = output.recv() => { tokio::time::timeout(Duration::from_secs(5), socket.send(Message::Text(value.to_string().into()))).await??; },
            Some(done) = workers.join_next(), if !workers.is_empty() => { if let Ok(id) = done { sessions.remove(&id); } },
            Some(_) = share_requests.join_next(), if !share_requests.is_empty() => {},
            message = socket.next() => {
                let Some(message) = message else { break; };
                let message = message?;
                liveness.received(tokio::time::Instant::now());
                if let Message::Ping(bytes) = message { tokio::time::timeout(Duration::from_secs(5), socket.send(Message::Pong(bytes))).await??; continue; }
                if matches!(message, Message::Pong(_)) { continue; }
                if matches!(message, Message::Close(_)) { break; }
                if message.len() > MAX_RELAY_MESSAGE {
                    // A browser that has only joined can have this forwarded by a relay
                    // with a looser bound. It ends that browser's session; every other
                    // session on this connection is somebody else's and stays up.
                    let id = message.to_text().ok().and_then(oversized_signal_session).context("relay message too large")?;
                    sessions.remove(&id);
                    end_session(relay_ends, &share_output, &id, false);
                    continue;
                }
                let value: Value = serde_json::from_str(message.to_text()?)?;
                let id = value["sessionId"].as_str().unwrap_or("").to_owned();
                match value["type"].as_str() {
                    Some("session") => {
                        ensure!(valid_session_id(&id) && value["machineId"] == endpoint.machine && !sessions.contains_key(&id), "invalid relay session");
                        // Refuse out loud: silently ignoring it left that browser waiting
                        // for its whole join deadline with nothing to show.
                        if sessions.len() >= MAX_SESSIONS { end_session(relay_ends, &share_output, &id, true); continue; }
                        // Enterprise: verify the relay's grant before the session exists at all.
                        let clock = match &endpoint.enterprise {
                            None => None,
                            Some((enrollment, key)) => match enrollment.verify_grant(key, &value["grant"], &endpoint.machine, &endpoint.origin, &id, None) {
                                Ok((grant, lifetime)) => {
                                    enrollment.audit.log("access-granted", json!({"sub":grant.sub,"machineId":endpoint.machine,"session":fingerprint(&id),"browser":fingerprint(&grant.browser_key)}));
                                    Some(Arc::new(GrantClock::new(&grant, lifetime)))
                                }
                                Err(error) => {
                                    enrollment.audit.log("access-denied", json!({"machineId":endpoint.machine,"session":fingerprint(&id),"reason":error.to_string()}));
                                    end_session(relay_ends, &share_output, &id, false);
                                    continue;
                                }
                            },
                        };
                        let (tx, rx) = mpsc::channel(32); sessions.insert(id.clone(), (tx, clock.clone()));
                        let endpoint = endpoint.clone(); workers.spawn(async move { session(endpoint, id.clone(), rx, clock).await; id });
                    },
                    Some("signal" | "ice") => {
                        // A flooded or finished worker ends that session only.
                        if let Some((tx, _)) = sessions.get(&id) && tx.try_send(value).is_err() { sessions.remove(&id); end_session(relay_ends, &share_output, &id, false); }
                    },
                    // A renewal extends only the session, user and browser it was issued for.
                    Some("grant") => {
                        let renewed = match (&endpoint.enterprise, sessions.get(&id)) {
                            (Some((enrollment, key)), Some((_, Some(clock)))) => match enrollment.verify_grant(key, &value["grant"], &endpoint.machine, &endpoint.origin, &id, Some(&clock.browser_key)) {
                                Ok((_, lifetime)) => { clock.renew(lifetime); enrollment.audit.log("grant-renewed", json!({"sub":clock.sub,"machineId":endpoint.machine,"session":fingerprint(&id)})); true }
                                Err(error) => { enrollment.audit.log("access-denied", json!({"machineId":endpoint.machine,"session":fingerprint(&id),"reason":error.to_string()})); false }
                            },
                            // Unknown session: it already ended here.
                            (Some(_), None) => true,
                            _ => false,
                        };
                        if !renewed { sessions.remove(&id); end_session(relay_ends, &share_output, &id, false); }
                    },
                    Some("ended") => { sessions.remove(&id); },
                    // A public reader of a shared pane link. Bounded here as well as by the relay.
                    Some("share") => {
                        ensure!(value["requestId"].as_str().is_some_and(|id| !id.is_empty() && id.len() <= 128), "invalid share request");
                        if share_requests.len() >= 16 {
                            let _ = share_output.try_send(json!({"type":"shared","requestId":value["requestId"],"status":503}));
                        } else {
                            share_requests.spawn(answer_share(endpoint.core.clone(), value, share_output.clone()));
                        }
                    },
                    _ => bail!("unexpected relay message"),
                }
            },
        } }
        Ok(())
    }.await;
    sessions.clear();
    // Dropping each route lets every worker close its PC and abort Core handlers.
    let drained = tokio::time::timeout(Duration::from_secs(3), async {
        while workers.join_next().await.is_some() {}
    })
    .await;
    if drained.is_err() {
        workers.abort_all();
    }
    // A dead network must not hold up the reconnect.
    let _ = tokio::time::timeout(Duration::from_secs(2), socket.close(None)).await;
    result?;
    Ok(shutdown)
}
fn clear_ready(path: &Option<PathBuf>) {
    if let Some(path) = path
        && let Ok(bytes) = relay_crypto::read_private(path, 4096)
        && let Ok(value) = serde_json::from_slice::<Value>(&bytes)
        && value["pid"] == std::process::id()
    {
        let _ = std::fs::remove_file(path);
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        if let Ok(mut term) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = term.recv() => {} }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
#[cfg(test)]
mod tests {
    #[test]
    fn silent_relay_is_pinged_then_declared_lost_and_any_frame_revives_it() {
        use super::{RELAY_IDLE_TIMEOUT, RELAY_PING_INTERVAL, RelayLiveness};
        use std::time::Duration;
        let start = tokio::time::Instant::now();
        let mut liveness = RelayLiveness::new(start);
        assert!(!liveness.ping_due(start + RELAY_PING_INTERVAL - Duration::from_secs(1)));
        assert!(liveness.ping_due(start + RELAY_PING_INTERVAL));
        assert!(!liveness.ping_due(start + RELAY_PING_INTERVAL + Duration::from_secs(5)));
        assert!(!liveness.lost(start + RELAY_IDLE_TIMEOUT));
        assert!(liveness.lost(start + RELAY_IDLE_TIMEOUT + Duration::from_secs(1)));
        liveness.received(start + RELAY_IDLE_TIMEOUT);
        assert!(!liveness.lost(start + RELAY_IDLE_TIMEOUT + Duration::from_secs(1)));
        // Three missed ping intervals fit inside the idle bound.
        assert!(RELAY_PING_INTERVAL * 3 <= RELAY_IDLE_TIMEOUT);
    }
    #[test]
    fn backoff_restarts_after_a_working_connection_and_grows_while_failing() {
        use super::{Backoff, RELAY_STABLE};
        use std::time::Duration;
        let mut backoff = Backoff::default();
        let secs = |backoff: &mut Backoff, served| backoff.next(served).as_secs();
        // The relay cannot be reached, or refuses the registration.
        let failing: Vec<u64> = (0..8).map(|_| secs(&mut backoff, None)).collect();
        assert_eq!(failing, [1, 2, 4, 8, 16, 30, 30, 30]);
        // A connection that registered and served, then broke with an error
        // (the usual loss): reconnect promptly, not after the old maximum.
        assert_eq!(secs(&mut backoff, Some(Duration::from_secs(3600))), 1);
        assert_eq!(secs(&mut backoff, None), 2);
        assert_eq!(secs(&mut backoff, Some(RELAY_STABLE)), 1);
        // Registered but dropped within seconds, again and again: keep backing off.
        let flapping: Vec<u64> = (0..6)
            .map(|_| secs(&mut backoff, Some(Duration::from_secs(1))))
            .collect();
        assert_eq!(flapping, [2, 4, 8, 16, 30, 30]);
        assert_eq!(secs(&mut backoff, Some(RELAY_STABLE * 2)), 1);
    }
    #[test]
    fn oversized_signal_ends_its_session_and_other_oversized_messages_stay_fatal() {
        use super::{MAX_RELAY_MESSAGE, end_message, oversized_signal_session};
        use serde_json::json;
        let big = "x\"".repeat(MAX_RELAY_MESSAGE);
        let sid = "s".repeat(43);
        // Wherever the fields are, and without keeping the payload.
        for message in [
            json!({"type":"signal","sessionId":sid,"payload":big}).to_string(),
            format!(
                r#"{{"payload":{},"sessionId":"{sid}","type":"signal"}}"#,
                json!(big)
            ),
        ] {
            assert!(message.len() > MAX_RELAY_MESSAGE);
            assert_eq!(oversized_signal_session(&message), Some(sid.clone()));
        }
        // Not a signal, no usable session, ambiguous or not JSON: the relay
        // itself is misbehaving, which remains a connection-level failure.
        for message in [
            json!({"type":"session","sessionId":sid,"machineId":big}).to_string(),
            json!({"type":"share","requestId":big}).to_string(),
            json!({"type":"signal","payload":big}).to_string(),
            json!({"type":"signal","sessionId":"","payload":big}).to_string(),
            json!({"type":"signal","sessionId":"a\nb","payload":big}).to_string(),
            json!({"type":"signal","sessionId":"s".repeat(129),"payload":big}).to_string(),
            json!({"type":"signal","sessionId":7,"payload":big}).to_string(),
            format!(
                r#"{{"type":"signal","sessionId":"{sid}","sessionId":"other","payload":"{big}"#
            ),
            format!(r#"{{"type":"signal","sessionId":"{sid}","sessionId":"other"}}"#),
            format!(
                r#"{{"type":"signal","sessionId":"{sid}","payload":"{}"#,
                "x".repeat(64)
            ),
            big.clone(),
        ] {
            assert_eq!(oversized_signal_session(&message), None);
        }
        // What the relay is asked: the wire form it parses (see its tests).
        assert_eq!(
            end_message(&sid, true),
            json!({"type":"end","sessionId":sid,"reason":"busy"})
        );
        assert_eq!(
            end_message(&sid, false),
            json!({"type":"end","sessionId":sid})
        );
    }
    #[tokio::test]
    async fn refusals_reach_only_a_relay_that_understands_them() {
        use super::end_session;
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        // An older relay would close the whole connection on an unknown message.
        end_session(false, &tx, "s", true);
        assert!(rx.try_recv().is_err());
        end_session(true, &tx, "s", true);
        // Never blocks the connection loop on its own queue.
        end_session(true, &tx, "t", false);
        assert_eq!(rx.try_recv().unwrap()["reason"], "busy");
        assert!(rx.try_recv().is_err());
    }
    #[test]
    fn channel_completion_scopes_errors_to_non_control_channels() {
        for succeeded in [false, true] {
            assert!(!super::channel_completion_ends_session(Ok((
                false, succeeded
            ))));
            assert!(super::channel_completion_ends_session(Ok((
                true, succeeded
            ))));
        }
    }

    #[tokio::test]
    async fn non_control_completion_releases_admission_for_pane_switches() {
        let budget = Arc::new(Semaphore::new(1));
        let mut handlers = JoinSet::new();
        // Exercise both orderly completion and the error returned on terminal close.
        for succeeded in [false, true, false] {
            let permit = budget.clone().try_acquire_owned().unwrap();
            assert!(budget.clone().try_acquire_owned().is_err());
            handlers.spawn(async move {
                let _permit = permit;
                (false, succeeded)
            });
            assert!(!super::channel_completion_ends_session(
                handlers.join_next().await.unwrap()
            ));
            assert_eq!(budget.available_permits(), 1);
        }
    }

    #[tokio::test]
    async fn channel_handler_panic_and_cancellation_end_session() {
        let budget = Arc::new(Semaphore::new(1));
        let mut handlers = JoinSet::new();
        let permit = budget.clone().try_acquire_owned().unwrap();
        handlers.spawn(async move {
            let _permit = permit;
            panic!("channel handler panicked");
            #[allow(unreachable_code)]
            (false, false)
        });
        let done = handlers.join_next().await.unwrap();
        assert!(done.as_ref().unwrap_err().is_panic());
        assert!(super::channel_completion_ends_session(done));
        assert_eq!(budget.available_permits(), 1);

        let permit = budget.clone().try_acquire_owned().unwrap();
        handlers.spawn(async move {
            let _permit = permit;
            std::future::pending::<(bool, bool)>().await
        });
        handlers.abort_all();
        let done = handlers.join_next().await.unwrap();
        assert!(done.as_ref().unwrap_err().is_cancelled());
        assert!(super::channel_completion_ends_session(done));
        assert_eq!(budget.available_permits(), 1);
    }

    #[tokio::test]
    async fn pairing_lifecycle_keeps_permanent_capability_without_relay_connection() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(
            dir.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        let mut p = Pairings::load(dir.path(), "machine".into(), "public".into(), false).unwrap();
        p.set_channel(true).unwrap();
        let original = p.capability.secret.clone();
        let shared = Arc::new(Mutex::new(p));
        let mut tasks = JoinSet::new();
        tasks.spawn(pairing_lifecycle(
            shared.clone(),
            "https://example.test".into(),
            None,
        ));
        // First tick is immediate; publication does not consume or rotate access.
        tokio::task::yield_now().await;
        // A valid permanent capability is not refreshed by elapsed wall time.
        shared.lock().await.refresh().unwrap();
        assert_eq!(shared.lock().await.capability.secret, original);
        let mut p = shared.lock().await;
        let login = pairing_display(&mut p, "https://example.test").unwrap();
        let fragment = login.strip_prefix("https://example.test#pair=").unwrap();
        let value: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(fragment).unwrap()).unwrap();
        assert_eq!(value["machineId"], "machine");
        assert_eq!(value["publicKey"], "public");
        assert_eq!(value["channel"], "main");
        assert_eq!(value["basePath"], "/main/");
        assert_eq!(value["secret"], p.capability.secret);
        drop(p);
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
    }

    #[test]
    fn pairing_display_hides_failed_private_state_update_until_retry_succeeds() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut p = Pairings::load(dir.path(), "machine".into(), "public".into(), false).unwrap();
        let path = dir.path().join("pairing.json");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            pairing_display(&mut p, "https://example.test"),
            Err(PAIRING_WRITE_STATUS)
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(pairing_display(&mut p, "https://example.test").is_ok());
    }

    #[test]
    fn accepted_keeps_legacy_contract_and_embeds_build_in_signed_body() {
        let payload = super::accepted_payload(Some("native-laptop"));
        assert_eq!(payload["computerName"], "native-laptop");
        assert!(super::accepted_payload(None).get("computerName").is_none());
        assert_eq!(payload["kind"], "accepted");
        assert_eq!(payload["version"], crate::build_info::VERSION);
        assert_eq!(payload["protocolVersion"], 1);
        assert_eq!(
            payload["build"],
            serde_json::to_value(crate::build_info::BuildInfo::current()).unwrap()
        );
    }
    use super::*;
    #[tokio::test]
    async fn channel_budget_is_concurrent_and_released_on_handler_abort() {
        let budget = Arc::new(Semaphore::new(MAX_CONCURRENT_CHANNELS));
        // Sequential channels never exhaust a session, even beyond the old cap.
        for _ in 0..100 {
            let permit = budget.clone().try_acquire_owned().unwrap();
            drop(permit);
        }
        let mut permits = Vec::new();
        for _ in 0..MAX_CONCURRENT_CHANNELS {
            permits.push(budget.clone().try_acquire_owned().unwrap());
        }
        assert!(budget.clone().try_acquire_owned().is_err());
        let permit = permits.pop().unwrap();
        let handler = tokio::spawn(async move {
            let _permit = permit;
            std::future::pending::<()>().await;
        });
        handler.abort();
        assert!(handler.await.unwrap_err().is_cancelled());
        let replacement = budget.clone().try_acquire_owned().unwrap();
        assert!(budget.clone().try_acquire_owned().is_err());
        drop(replacement);
        drop(permits);
        assert_eq!(budget.available_permits(), MAX_CONCURRENT_CHANNELS);
    }
    #[tokio::test]
    async fn logical_send_deadline_is_not_reset_between_fragments() {
        use std::sync::atomic::AtomicUsize;
        let completed = AtomicUsize::new(0);
        let result = send_packets(vec![vec![], vec![], vec![]], |_| async {
            tokio::time::sleep(Duration::from_millis(1100)).await;
            completed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .await;
        assert!(result.is_err());
        assert_eq!(completed.load(Ordering::SeqCst), 1);
    }
    #[test]
    fn relay_origin_policy() {
        assert!(origin_url("https://example.com", false).is_ok());
        let main = origin_url("https://example.com/main/", false).unwrap();
        assert_eq!(main.origin, "https://example.com");
        assert_eq!(main.url(), "https://example.com/main");
        assert_eq!(main.path("/relay/socket"), "/main/relay/socket");
        assert!(origin_url("http://example.com", true).is_err());
        assert!(origin_url("http://127.0.0.1:7777", true).is_ok());
        assert!(origin_url("https://user@example.com", false).is_err());
        assert!(origin_url("https://example.com/path", false).is_err());
    }
    #[test]
    fn accepted_build_is_authenticated_and_legacy_body_still_verifies() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(
            dir.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        let identity = Identity::load_or_create(&dir.path().join("identity.json")).unwrap();
        for payload in [
            accepted_payload(Some("native-laptop")),
            json!({"kind":"accepted","version":"legacy","protocolVersion":1}),
        ] {
            let body = payload.to_string();
            let signature = identity.sign(transcript("https://r", "m", "s", 1, &body).as_bytes());
            let mut envelope = json!({"kind":"signed","seq":1,"body":body,"signature":signature});
            assert_eq!(
                verify_envelope(
                    &envelope,
                    &identity.public_key(),
                    "https://r",
                    "m",
                    "s",
                    &mut 0
                )
                .unwrap(),
                payload
            );
            let mut forged = payload;
            forged["build"] = json!({"version":"forged"});
            envelope["body"] = json!(forged.to_string());
            assert!(
                verify_envelope(
                    &envelope,
                    &identity.public_key(),
                    "https://r",
                    "m",
                    "s",
                    &mut 0
                )
                .is_err()
            );
        }
    }
    #[test]
    fn signed_envelopes_reject_replay_and_mutation() {
        let dir = tempfile::Builder::new()
            .tempdir_in(std::fs::canonicalize(std::env::temp_dir()).unwrap())
            .unwrap();
        std::fs::set_permissions(
            dir.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        let identity = Identity::load_or_create(&dir.path().join("identity.json")).unwrap();
        let body = "{ \"kind\": \"offer\", \"sdp\": \"opaque\" }";
        let signature = identity.sign(transcript("https://r", "m", "s", 1, body).as_bytes());
        let value = json!({"kind":"signed","seq":1,"body":body,"signature":signature});
        let mut last = 0;
        assert_eq!(
            verify_envelope(
                &value,
                &identity.public_key(),
                "https://r",
                "m",
                "s",
                &mut last
            )
            .unwrap()["kind"],
            "offer"
        );
        assert!(
            verify_envelope(
                &value,
                &identity.public_key(),
                "https://r",
                "m",
                "s",
                &mut last
            )
            .is_err()
        );
        assert!(
            verify_envelope(
                &value,
                &identity.public_key(),
                "https://r/main",
                "m",
                "s",
                &mut 0
            )
            .is_err()
        );
        let mut altered = value.clone();
        altered["body"] = json!("{\"kind\":\"offer\",\"sdp\":\"opaque\"}");
        assert!(
            verify_envelope(
                &altered,
                &identity.public_key(),
                "https://r",
                "m",
                "s",
                &mut 0
            )
            .is_err()
        );
        assert!(
            verify_envelope(
                &value,
                &identity.public_key(),
                "https://r",
                "m",
                "other",
                &mut 0
            )
            .is_err()
        );
    }
    #[test]
    fn transcript_uses_exact_bytes() {
        assert_eq!(
            transcript("https://r", "m", "s", 2, "{ \"kind\": 1 }"),
            "herdr-signal-v1\nhttps://r\nm\ns\n2\n{ \"kind\": 1 }"
        );
    }
}
