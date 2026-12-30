//! DeskHub Self-Hosted Relay & P2P Signaling Server (`deskhub-relay`).
//!
//! Zero external database, zero official cloud dependencies, 100% blind E2EE WebSocket frame pipe.
//! Speaks the exact self-hosted KRP relay & signaling wire contract (`kuku-proto`):
//! - `GET  /healthz`                     — node version, `mode: "self_hosted"`, Ed25519 `server_pubkey_hex`
//! - `GET  /v1/rendezvous/whoami`        — observed client IP + Ed25519 `server_pubkey_hex`
//! - `GET  /v1/self-hosted/peers`        — Access Key verification + `observed_ip` (directory listing disabled)
//! - `POST /v1/self-hosted/announce`     — HTTP fallback peer presence registration
//! - `GET  /v1/self-hosted/signal` (WS)  — real-time P2P hole-punch signaling (`RegisterHost`/`Heartbeat`/`PunchHoleOffer`/`PunchHoleReady`)
//! - `POST /v1/self-hosted/punch`        — 1-RTT peer lookup & live NAT hole-punch coordination
//! - `GET  /v1/relay/{room}`       (WS)  — blind E2EE WebSocket frame bridge (`role=host|controller`, warm standby & multi-lane substreams)
//! - Optional UDP RFC 5389 STUN Binding Responder on the same port for zero-dependency NAT discovery.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Path as AxumPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use ed25519_dalek::SigningKey;
use futures_util::{SinkExt, StreamExt};
use kuku_proto::{
    KrpExtBag, RelayTransportCapabilities, SelfHostedPeerAnnounce, SelfHostedPeerSummary,
    SelfHostedPeersResponse, SelfHostedPunchRequest, SelfHostedPunchResponse,
    SelfHostedSignalEnvelope, hex_decode_vec, hex_encode, normalize_peer_code,
    validate_self_hosted_access_key,
};
use parking_lot::Mutex;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::{mpsc, oneshot, watch};
use uuid::Uuid;

pub const RELAY_VERSION: &str = env!("CARGO_PKG_VERSION");
const PEER_TTL: Duration = Duration::from_secs(60);
const CONTROLLER_PAIR_TIMEOUT: Duration = Duration::from_secs(12);
const PUNCH_WAIT_TIMEOUT: Duration = Duration::from_millis(480);
const STANDBY_PING_INTERVAL: Duration = Duration::from_secs(25);
const AUTH_WINDOW: Duration = Duration::from_secs(60);
const AUTH_MAX_FAILURES: usize = 12;

#[derive(Debug, Clone)]
pub struct RelayConfig {
    pub bind_addr: SocketAddr,
    pub access_key: String,
    pub data_dir: PathBuf,
    pub enable_stun: bool,
    pub public_ws_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayFileConfig {
    #[serde(default = "default_node_name")]
    pub node_name: String,
    #[serde(default = "default_bind")]
    pub bind: String,
    #[serde(default = "default_relay_port")]
    pub port: u16,
    #[serde(default, alias = "access_key")]
    pub access_key: String,
    #[serde(default)]
    pub public_ws_url: String,
    #[serde(default = "default_true")]
    pub enable_stun: bool,
}

fn default_node_name() -> String {
    "DeskHub 自建中继".to_owned()
}

fn default_bind() -> String {
    "0.0.0.0".to_owned()
}

fn default_relay_port() -> u16 {
    kuku_proto::RELAY_DEFAULT_NODE_PORT
}

fn default_true() -> bool {
    true
}

fn generate_strong_access_key() -> String {
    let mut rnd = [0u8; 18];
    rand::rngs::OsRng.fill_bytes(&mut rnd);
    base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, rnd)
}

/// Loads `deskhub-relay.json` (auto-migrating legacy `relay.json`) or creates a ready-to-use
/// default config file with a cryptographically random Access Key.
pub fn load_or_init_relay_file_config(data_dir: &Path) -> Result<(RelayFileConfig, PathBuf), String> {
    std::fs::create_dir_all(data_dir)
        .map_err(|e| format!("无法创建中继数据目录 {}: {e}", data_dir.display()))?;
    let cfg_path = data_dir.join("deskhub-relay.json");
    let legacy_path = data_dir.join("relay.json");

    if let Ok(raw) = std::fs::read_to_string(&cfg_path)
        && let Ok(mut parsed) = serde_json::from_str::<RelayFileConfig>(&raw)
    {
        let mut dirty = false;
        if parsed.bind.trim().is_empty() {
            parsed.bind = default_bind();
            dirty = true;
        }
        if parsed.port == 0 {
            parsed.port = default_relay_port();
            dirty = true;
        }
        if parsed.node_name.trim().is_empty() {
            parsed.node_name = default_node_name();
            dirty = true;
        }
        if validate_self_hosted_access_key(Some(&parsed.access_key)).is_err() {
            parsed.access_key = generate_strong_access_key();
            dirty = true;
        }
        if dirty && let Ok(json) = serde_json::to_string_pretty(&parsed) {
            let _ = std::fs::write(&cfg_path, json);
        }
        return Ok((parsed, cfg_path));
    }

    // Migrate legacy `relay.json` key if present so existing deployments keep the same Access Key.
    let migrated_key = std::fs::read_to_string(&legacy_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<RelayFileConfig>(&raw).ok())
        .and_then(|p| validate_self_hosted_access_key(Some(&p.access_key)).ok());

    let cfg = RelayFileConfig {
        node_name: default_node_name(),
        bind: default_bind(),
        port: default_relay_port(),
        access_key: migrated_key.unwrap_or_else(generate_strong_access_key),
        public_ws_url: String::new(),
        enable_stun: true,
    };
    let json = serde_json::to_string_pretty(&cfg)
        .map_err(|e| format!("序列化 deskhub-relay.json 失败: {e}"))?;
    std::fs::write(&cfg_path, json)
        .map_err(|e| format!("写入 {} 失败: {e}", cfg_path.display()))?;
    Ok((cfg, cfg_path))
}

pub fn load_or_create_access_key(data_dir: &Path, explicit_key: Option<&str>) -> Result<String, String> {
    if let Some(raw) = explicit_key.map(str::trim).filter(|s| !s.is_empty()) {
        return validate_self_hosted_access_key(Some(raw));
    }
    let (cfg, _) = load_or_init_relay_file_config(data_dir)?;
    validate_self_hosted_access_key(Some(&cfg.access_key))
}

pub fn load_or_create_node_identity(data_dir: &Path) -> Result<(SigningKey, String), String> {
    std::fs::create_dir_all(data_dir)
        .map_err(|e| format!("无法创建中继数据目录 {}: {e}", data_dir.display()))?;
    let key_path = data_dir.join("relay_identity.key");
    if let Ok(raw) = std::fs::read_to_string(&key_path)
        && let Ok(bytes) = hex_decode_vec(raw.trim())
        && bytes.len() == 32
    {
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&bytes);
        let sk = SigningKey::from_bytes(&seed);
        let pk_hex = hex_encode(&sk.verifying_key().to_bytes());
        return Ok((sk, pk_hex));
    }
    let mut seed = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut seed);
    let sk = SigningKey::from_bytes(&seed);
    let pk_hex = hex_encode(&sk.verifying_key().to_bytes());
    let _ = std::fs::write(&key_path, hex_encode(&seed));
    Ok((sk, pk_hex))
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn extract_client_ip(headers: &HeaderMap, peer: SocketAddr) -> String {
    if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok())
        && let Some(first) = xff.split(',').next().map(str::trim)
        && first.parse::<IpAddr>().is_ok()
    {
        return first.to_owned();
    }
    if let Some(xri) = headers.get("x-real-ip").and_then(|v| v.to_str().ok()) {
        let trimmed = xri.trim();
        if trimmed.parse::<IpAddr>().is_ok() {
            return trimmed.to_owned();
        }
    }
    peer.ip().to_canonical().to_string()
}

fn is_valid_room_name(room: &str) -> bool {
    let len = room.len();
    (1..=128).contains(&len)
        && room
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

struct PeerRecord {
    summary: SelfHostedPeerSummary,
    updated_at: Instant,
    signal_conn_id: u64,
    signal_tx: Option<mpsc::UnboundedSender<String>>,
}

struct PendingPunch {
    reply_tx: oneshot::Sender<(Vec<String>, KrpExtBag)>,
    created_at: Instant,
}

struct WaitingSocket {
    id: u64,
    peer_tx: oneshot::Sender<WebSocket>,
}

#[derive(Default)]
struct RoomQueue {
    hosts: VecDeque<WaitingSocket>,
    controllers: VecDeque<WaitingSocket>,
}

struct AuthFailureBucket {
    failures: VecDeque<Instant>,
}

pub struct RelayState {
    pub access_key: String,
    pub server_pubkey_hex: String,
    peers: Mutex<HashMap<String, PeerRecord>>,
    pending_punches: Mutex<HashMap<String, PendingPunch>>,
    rooms: Mutex<HashMap<String, RoomQueue>>,
    auth_failures: Mutex<HashMap<IpAddr, AuthFailureBucket>>,
    next_id: AtomicU64,
    active_bridges: AtomicU64,
}

impl RelayState {
    pub fn new(access_key: String, server_pubkey_hex: String) -> Arc<Self> {
        Arc::new(Self {
            access_key,
            server_pubkey_hex,
            peers: Mutex::new(HashMap::new()),
            pending_punches: Mutex::new(HashMap::new()),
            rooms: Mutex::new(HashMap::new()),
            auth_failures: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            active_bridges: AtomicU64::new(0),
        })
    }

    fn alloc_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    fn verify_access_key(
        &self,
        peer_ip: IpAddr,
        headers: &HeaderMap,
        query_token: Option<&str>,
    ) -> Result<(), StatusCode> {
        let now = Instant::now();
        {
            let mut map = self.auth_failures.lock();
            if let Some(bucket) = map.get_mut(&peer_ip) {
                while bucket
                    .failures
                    .front()
                    .is_some_and(|t| now.duration_since(*t) > AUTH_WINDOW)
                {
                    bucket.failures.pop_front();
                }
                if bucket.failures.len() >= AUTH_MAX_FAILURES {
                    return Err(StatusCode::TOO_MANY_REQUESTS);
                }
            }
        }

        let supplied = headers
            .get("x-kuku-relay-key")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| query_token.map(str::trim).filter(|s| !s.is_empty()))
            .unwrap_or("");

        let ok = supplied.len() == self.access_key.len()
            && bool::from(supplied.as_bytes().ct_eq(self.access_key.as_bytes()));
        if ok {
            return Ok(());
        }

        let mut map = self.auth_failures.lock();
        if map.len() > 4096 {
            map.retain(|_, b| {
                b.failures
                    .back()
                    .is_some_and(|t| now.duration_since(*t) <= AUTH_WINDOW)
            });
        }
        let bucket = map.entry(peer_ip).or_insert_with(|| AuthFailureBucket {
            failures: VecDeque::with_capacity(AUTH_MAX_FAILURES),
        });
        bucket.failures.push_back(now);
        Err(StatusCode::UNAUTHORIZED)
    }

    fn upsert_peer(
        &self,
        ann: SelfHostedPeerAnnounce,
        observed_ip: &str,
        signal_conn_id: u64,
        signal_tx: Option<mpsc::UnboundedSender<String>>,
    ) -> String {
        let peer_code = normalize_peer_code(&ann.peer_code);
        let room_id = if ann.room_id.trim().is_empty() {
            peer_code.clone()
        } else {
            normalize_peer_code(&ann.room_id)
        };
        let mut wan_addrs = ann.wan_addrs;
        if ann.krp_port > 0
            && let Ok(ip) = observed_ip.parse::<IpAddr>()
            && !ip.is_loopback()
            && !ip.is_unspecified()
        {
            let obs_sa = SocketAddr::new(ip, ann.krp_port).to_string();
            if !wan_addrs.contains(&obs_sa) {
                wan_addrs.push(obs_sa);
            }
        }
        let summary = SelfHostedPeerSummary {
            device_id: ann.device_id.clone(),
            peer_code: peer_code.clone(),
            room_id,
            public_key_hex: ann.public_key_hex,
            display_name: ann.display_name,
            os_platform: ann.os_platform,
            node_kind: ann.node_kind,
            apk_flavor: ann.apk_flavor,
            online: true,
            krp_port: ann.krp_port,
            lan_addrs: ann.lan_addrs,
            wan_addrs,
            requires_pin: ann.requires_pin,
            targets: ann.targets,
            last_seen_ms: now_epoch_ms(),
            ext: ann.ext,
        };
        let mut peers = self.peers.lock();
        let now = Instant::now();
        peers.retain(|_, rec| now.duration_since(rec.updated_at) <= PEER_TTL * 2);
        let entry = peers.entry(ann.device_id).or_insert_with(|| PeerRecord {
            summary: summary.clone(),
            updated_at: now,
            signal_conn_id: 0,
            signal_tx: None,
        });
        entry.summary = summary;
        entry.updated_at = now;
        if signal_tx.is_some() {
            entry.signal_conn_id = signal_conn_id;
            entry.signal_tx = signal_tx;
        }
        peer_code
    }

    fn update_heartbeat(
        &self,
        device_id: &str,
        lan_addrs: Vec<String>,
        wan_addrs: Vec<String>,
        targets: Option<Vec<kuku_proto::RemoteTargetSummary>>,
        observed_ip: &str,
    ) -> bool {
        let mut peers = self.peers.lock();
        let Some(rec) = peers.get_mut(device_id) else {
            return false;
        };
        rec.updated_at = Instant::now();
        rec.summary.online = true;
        rec.summary.last_seen_ms = now_epoch_ms();
        rec.summary.lan_addrs = lan_addrs;
        let mut merged_wan = wan_addrs;
        if rec.summary.krp_port > 0
            && let Ok(ip) = observed_ip.parse::<IpAddr>()
            && !ip.is_loopback()
            && !ip.is_unspecified()
        {
            let obs_sa = SocketAddr::new(ip, rec.summary.krp_port).to_string();
            if !merged_wan.contains(&obs_sa) {
                merged_wan.push(obs_sa);
            }
        }
        rec.summary.wan_addrs = merged_wan;
        if let Some(t) = targets {
            rec.summary.targets = t;
        }
        true
    }

    fn clear_signal_conn(&self, device_id: &str, conn_id: u64) {
        let mut peers = self.peers.lock();
        if let Some(rec) = peers.get_mut(device_id)
            && rec.signal_conn_id == conn_id
        {
            rec.signal_tx = None;
            rec.signal_conn_id = 0;
        }
    }

    fn find_peer(
        &self,
        raw_target: &str,
    ) -> Option<(SelfHostedPeerSummary, Option<mpsc::UnboundedSender<String>>)> {
        let norm = normalize_peer_code(raw_target);
        let raw_trim = raw_target.trim();
        let now = Instant::now();
        let mut peers = self.peers.lock();
        peers.retain(|_, rec| now.duration_since(rec.updated_at) <= PEER_TTL * 2);
        for rec in peers.values() {
            let is_fresh = now.duration_since(rec.updated_at) <= PEER_TTL;
            let matches = (!norm.is_empty()
                && (rec.summary.peer_code == norm || rec.summary.room_id == norm))
                || (!raw_trim.is_empty() && rec.summary.device_id == raw_trim);
            if matches {
                let mut summary = rec.summary.clone();
                summary.online = is_fresh;
                let tx = if is_fresh { rec.signal_tx.clone() } else { None };
                return Some((summary, tx));
            }
        }
        None
    }

    fn has_standby_host_in_room(&self, room: &str) -> bool {
        let norm = normalize_peer_code(room);
        let rooms = self.rooms.lock();
        rooms
            .get(room)
            .or_else(|| rooms.get(&norm))
            .is_some_and(|q| !q.hosts.is_empty())
    }

    fn active_peer_count(&self) -> usize {
        let now = Instant::now();
        self.peers
            .lock()
            .values()
            .filter(|rec| now.duration_since(rec.updated_at) <= PEER_TTL)
            .count()
    }

    fn waiting_room_count(&self) -> usize {
        self.rooms
            .lock()
            .values()
            .filter(|q| !q.hosts.is_empty() || !q.controllers.is_empty())
            .count()
    }

    fn remove_waiter(&self, room: &str, is_host: bool, id: u64) {
        let mut rooms = self.rooms.lock();
        if let Some(q) = rooms.get_mut(room) {
            if is_host {
                q.hosts.retain(|w| w.id != id);
            } else {
                q.controllers.retain(|w| w.id != id);
            }
            if q.hosts.is_empty() && q.controllers.is_empty() {
                rooms.remove(room);
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct AuthQuery {
    token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RelayWsQuery {
    role: Option<String>,
    token: Option<String>,
}

async fn handle_healthz(State(state): State<Arc<RelayState>>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "ok": true,
        "version": RELAY_VERSION,
        "protocol_version": 2,
        "mode": "self_hosted",
        "server_pubkey_hex": state.server_pubkey_hex,
        "node_pubkey_hex": state.server_pubkey_hex,
        "active_peers": state.active_peer_count(),
        "waiting_rooms": state.waiting_room_count(),
        "active_bridges": state.active_bridges.load(Ordering::Relaxed),
    }))
}

async fn handle_whoami(
    State(state): State<Arc<RelayState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Json<serde_json::Value> {
    let observed_ip = extract_client_ip(&headers, peer);
    Json(serde_json::json!({
        "ok": true,
        "observed_ip": observed_ip,
        "server_pubkey_hex": state.server_pubkey_hex,
        "node_pubkey_hex": state.server_pubkey_hex,
    }))
}

async fn handle_peers(
    State(state): State<Arc<RelayState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
) -> Result<Json<SelfHostedPeersResponse>, StatusCode> {
    state.verify_access_key(peer.ip(), &headers, q.token.as_deref())?;
    let observed_ip = extract_client_ip(&headers, peer);
    Ok(Json(SelfHostedPeersResponse {
        peers: Vec::new(),
        observed_ip,
    }))
}

async fn handle_announce(
    State(state): State<Arc<RelayState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    Json(ann): Json<SelfHostedPeerAnnounce>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    state.verify_access_key(peer.ip(), &headers, q.token.as_deref())?;
    let observed_ip = extract_client_ip(&headers, peer);
    let peer_code = state.upsert_peer(ann, &observed_ip, 0, None);
    Ok(Json(serde_json::json!({
        "ok": true,
        "peer_code": peer_code,
        "observed_ip": observed_ip,
        "server_time_ms": now_epoch_ms(),
    })))
}

async fn handle_punch(
    State(state): State<Arc<RelayState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    Json(req): Json<SelfHostedPunchRequest>,
) -> Result<Json<SelfHostedPunchResponse>, StatusCode> {
    state.verify_access_key(peer.ip(), &headers, q.token.as_deref())?;
    let observed_ip = extract_client_ip(&headers, peer);
    let norm_target = normalize_peer_code(&req.target);

    let found = state.find_peer(&req.target);
    let standby_waiting = state.has_standby_host_in_room(&norm_target)
        || found
            .as_ref()
            .is_some_and(|(s, _)| state.has_standby_host_in_room(&s.room_id));

    let mut resp_ext = KrpExtBag::new();
    if standby_waiting {
        let _ = resp_ext.insert_checked("standby_room_waiting", serde_json::Value::Bool(true));
    }

    let Some((peer_summary, signal_tx_opt)) = found else {
        return Ok(Json(SelfHostedPunchResponse {
            ok: true,
            punched: false,
            observed_ip,
            peer: None,
            host_addrs: Vec::new(),
            ext: resp_ext,
        }));
    };

    let mut merged_host_addrs: Vec<String> = Vec::new();
    for a in peer_summary
        .lan_addrs
        .iter()
        .chain(peer_summary.wan_addrs.iter())
    {
        if !merged_host_addrs.contains(a) {
            merged_host_addrs.push(a.clone());
        }
    }

    if req.controller_addrs.is_empty() || !peer_summary.online {
        return Ok(Json(SelfHostedPunchResponse {
            ok: true,
            punched: false,
            observed_ip,
            peer: Some(peer_summary),
            host_addrs: merged_host_addrs,
            ext: resp_ext,
        }));
    }

    let Some(signal_tx) = signal_tx_opt else {
        return Ok(Json(SelfHostedPunchResponse {
            ok: true,
            punched: false,
            observed_ip,
            peer: Some(peer_summary),
            host_addrs: merged_host_addrs,
            ext: resp_ext,
        }));
    };

    let punch_sid = format!("p-{}", Uuid::new_v4().simple());
    let (reply_tx, reply_rx) = oneshot::channel::<(Vec<String>, KrpExtBag)>();
    {
        let mut pending = state.pending_punches.lock();
        let now = Instant::now();
        pending.retain(|_, p| now.duration_since(p.created_at) < Duration::from_secs(5));
        pending.insert(
            punch_sid.clone(),
            PendingPunch {
                reply_tx,
                created_at: now,
            },
        );
    }

    let offer = SelfHostedSignalEnvelope::PunchHoleOffer {
        session_id: punch_sid.clone(),
        controller_device_id: req.controller_device_id,
        peer_addrs: req.controller_addrs,
        ext: req.ext,
    };
    let mut punched = false;
    if let Ok(json) = serde_json::to_string(&offer)
        && signal_tx.send(json).is_ok()
        && let Ok(Ok((fresh_addrs, ready_ext))) =
            tokio::time::timeout(PUNCH_WAIT_TIMEOUT, reply_rx).await
    {
        punched = true;
        for a in fresh_addrs {
            if !merged_host_addrs.contains(&a) {
                merged_host_addrs.push(a);
            }
        }
        for (k, v) in ready_ext.as_map() {
            let _ = resp_ext.insert_checked(k, v.clone());
        }
    }
    state.pending_punches.lock().remove(&punch_sid);

    Ok(Json(SelfHostedPunchResponse {
        ok: true,
        punched,
        observed_ip,
        peer: Some(peer_summary),
        host_addrs: merged_host_addrs,
        ext: resp_ext,
    }))
}

async fn handle_signal_ws(
    State(state): State<Arc<RelayState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    if let Err(code) = state.verify_access_key(peer.ip(), &headers, q.token.as_deref()) {
        return code.into_response();
    }
    let observed_ip = extract_client_ip(&headers, peer);
    ws.on_upgrade(move |socket| run_signal_ws(state, socket, observed_ip))
}

async fn run_signal_ws(state: Arc<RelayState>, socket: WebSocket, observed_ip: String) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let conn_id = state.alloc_id();

    let writer = tokio::spawn(async move {
        while let Some(txt) = out_rx.recv().await {
            if ws_tx.send(Message::Text(txt.into())).await.is_err() {
                break;
            }
        }
    });

    let mut registered_device_id: Option<String> = None;
    while let Some(Ok(msg)) = ws_rx.next().await {
        match msg {
            Message::Text(txt) => {
                let Ok(env) = serde_json::from_str::<SelfHostedSignalEnvelope>(&txt) else {
                    continue;
                };
                match env {
                    SelfHostedSignalEnvelope::RegisterHost { registration } => {
                        let dev_id = registration.device_id.clone();
                        let peer_code = state.upsert_peer(
                            registration,
                            &observed_ip,
                            conn_id,
                            Some(out_tx.clone()),
                        );
                        registered_device_id = Some(dev_id);
                        let ack = SelfHostedSignalEnvelope::Registered {
                            peer_code,
                            observed_ip: observed_ip.clone(),
                            server_time_ms: now_epoch_ms(),
                        };
                        if let Ok(j) = serde_json::to_string(&ack) {
                            let _ = out_tx.send(j);
                        }
                    }
                    SelfHostedSignalEnvelope::Heartbeat {
                        device_id,
                        lan_addrs,
                        wan_addrs,
                        targets,
                    } => {
                        if state.update_heartbeat(
                            &device_id,
                            lan_addrs,
                            wan_addrs,
                            targets,
                            &observed_ip,
                        ) {
                            let ack = SelfHostedSignalEnvelope::HeartbeatAck {
                                server_time_ms: now_epoch_ms(),
                                observed_ip: observed_ip.clone(),
                            };
                            if let Ok(j) = serde_json::to_string(&ack) {
                                let _ = out_tx.send(j);
                            }
                        } else {
                            let err = SelfHostedSignalEnvelope::Error {
                                code: "peer_not_registered".into(),
                                message: "device must register before heartbeat".into(),
                            };
                            if let Ok(j) = serde_json::to_string(&err) {
                                let _ = out_tx.send(j);
                            }
                        }
                    }
                    SelfHostedSignalEnvelope::PunchHoleReady {
                        session_id,
                        host_addrs,
                        ext,
                    } => {
                        if let Some(pending) = state.pending_punches.lock().remove(&session_id) {
                            let _ = pending.reply_tx.send((host_addrs, ext));
                        }
                    }
                    _ => {}
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    if let Some(dev_id) = registered_device_id {
        state.clear_signal_conn(&dev_id, conn_id);
    }
    drop(out_tx);
    writer.abort();
}

async fn handle_relay_ws(
    State(state): State<Arc<RelayState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    AxumPath(room_raw): AxumPath<String>,
    headers: HeaderMap,
    Query(q): Query<RelayWsQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    if let Err(code) = state.verify_access_key(peer.ip(), &headers, q.token.as_deref()) {
        return code.into_response();
    }
    let room = room_raw.trim().to_owned();
    if !is_valid_room_name(&room) {
        return (StatusCode::BAD_REQUEST, "invalid room id").into_response();
    }
    let role = q.role.as_deref().unwrap_or("").trim().to_ascii_lowercase();
    let is_host = match role.as_str() {
        "host" => true,
        "controller" => false,
        _ => return (StatusCode::BAD_REQUEST, "role must be host or controller").into_response(),
    };

    let caps = RelayTransportCapabilities {
        protocol_version: 2,
        max_parallel_lanes: 8,
        supports_raw_stream: false,
        supports_udp_fast: false,
        supports_diag_speedtest: false,
        socket_buf_mb: 4,
        supports_http_tunnel: false,
        tls_enabled: false,
        effective_session_kbps: None,
        udp_port: None,
        ext: KrpExtBag::new(),
    };
    let caps_json = serde_json::to_string(&caps).unwrap_or_default();

    let mut resp = ws
        .max_message_size(16 * 1024 * 1024)
        .max_frame_size(16 * 1024 * 1024)
        .on_upgrade(move |socket| run_relay_room_member(state, room, is_host, socket));
    if let Ok(val) = HeaderValue::from_str(&caps_json) {
        resp.headers_mut().insert("x-kuku-relay-caps", val);
    }
    resp
}

async fn run_relay_room_member(
    state: Arc<RelayState>,
    room: String,
    is_host: bool,
    mut socket: WebSocket,
) {
    // 1. Try instant FIFO match against an opposite-role waiter already parked in this room.
    let mut matched_peer: Option<oneshot::Sender<WebSocket>> = None;
    let mut my_wait_rx: Option<(u64, oneshot::Receiver<WebSocket>)> = None;
    {
        let mut rooms = state.rooms.lock();
        let queue = rooms.entry(room.clone()).or_default();
        let opposite = if is_host {
            &mut queue.controllers
        } else {
            &mut queue.hosts
        };
        while let Some(waiter) = opposite.pop_front() {
            if !waiter.peer_tx.is_closed() {
                matched_peer = Some(waiter.peer_tx);
                break;
            }
        }
        if matched_peer.is_none() {
            let id = state.alloc_id();
            let (tx, rx) = oneshot::channel();
            let own_q = if is_host {
                &mut queue.hosts
            } else {
                &mut queue.controllers
            };
            own_q.push_back(WaitingSocket { id, peer_tx: tx });
            my_wait_rx = Some((id, rx));
        } else if queue.hosts.is_empty() && queue.controllers.is_empty() {
            rooms.remove(&room);
        }
    }

    if let Some(peer_tx) = matched_peer {
        // Hand our WebSocket over to the waiting peer's task, which owns the bidirectional bridge.
        let _ = peer_tx.send(socket);
        return;
    }

    let Some((wait_id, mut wait_rx)) = my_wait_rx else {
        return;
    };

    // 2. Park until paired, keeping warm host standby sockets alive via WS Ping/Pong.
    let mut ping_iv = tokio::time::interval(STANDBY_PING_INTERVAL);
    ping_iv.tick().await;
    let deadline = if is_host {
        None
    } else {
        Some(tokio::time::Instant::now() + CONTROLLER_PAIR_TIMEOUT)
    };

    let peer_socket: WebSocket = loop {
        tokio::select! {
            paired = &mut wait_rx => {
                match paired {
                    Ok(ws) => break ws,
                    Err(_) => {
                        state.remove_waiter(&room, is_host, wait_id);
                        return;
                    }
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Ping(p))) => {
                        if socket.send(Message::Pong(p)).await.is_err() {
                            state.remove_waiter(&room, is_host, wait_id);
                            return;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                        state.remove_waiter(&room, is_host, wait_id);
                        return;
                    }
                    Some(Ok(_)) => {
                        // Ignore unexpected early payloads before pairing completes.
                    }
                }
            }
            _ = ping_iv.tick() => {
                if socket.send(Message::Ping(Vec::new().into())).await.is_err() {
                    state.remove_waiter(&room, is_host, wait_id);
                    return;
                }
            }
            _ = async {
                if let Some(dl) = deadline {
                    tokio::time::sleep_until(dl).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                state.remove_waiter(&room, is_host, wait_id);
                let _ = socket
                    .send(Message::Close(Some(CloseFrame {
                        code: 4408,
                        reason: "relay_host_join_timeout".into(),
                    })))
                    .await;
                return;
            }
        }
    };

    // 3. Paired! Run full-duplex zero-inspection blind E2EE WebSocket bridge.
    state.active_bridges.fetch_add(1, Ordering::Relaxed);
    bridge_two_websockets(socket, peer_socket).await;
    state.active_bridges.fetch_sub(1, Ordering::Relaxed);
}

async fn bridge_two_websockets(a: WebSocket, b: WebSocket) {
    let (mut a_tx, mut a_rx) = a.split();
    let (mut b_tx, mut b_rx) = b.split();

    let a_to_b = async {
        while let Some(Ok(msg)) = a_rx.next().await {
            let is_close = matches!(msg, Message::Close(_));
            if b_tx.send(msg).await.is_err() || is_close {
                break;
            }
        }
        let _ = b_tx.close().await;
    };

    let b_to_a = async {
        while let Some(Ok(msg)) = b_rx.next().await {
            let is_close = matches!(msg, Message::Close(_));
            if a_tx.send(msg).await.is_err() || is_close {
                break;
            }
        }
        let _ = a_tx.close().await;
    };

    tokio::select! {
        _ = a_to_b => {}
        _ = b_to_a => {}
    }
}

/// Minimal RFC 5389 UDP STUN Binding Responder so DeskHub & DeskHub Agent can discover their
/// NAT-mapped external addresses without any third-party public STUN servers.
fn build_stun_binding_response(req: &[u8], peer: SocketAddr) -> Option<Vec<u8>> {
    const STUN_BINDING_REQUEST: u16 = 0x0001;
    const STUN_BINDING_SUCCESS: u16 = 0x0101;
    const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
    const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
    const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

    if req.len() < 20 {
        return None;
    }
    let msg_type = u16::from_be_bytes([req[0], req[1]]);
    let cookie = u32::from_be_bytes([req[4], req[5], req[6], req[7]]);
    if msg_type != STUN_BINDING_REQUEST || cookie != STUN_MAGIC_COOKIE {
        return None;
    }
    let tx_id = &req[8..20];
    let mut attrs = Vec::with_capacity(32);
    match peer.ip() {
        IpAddr::V4(v4) => {
            let xport = peer.port() ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
            let xip = u32::from_be_bytes(v4.octets()) ^ STUN_MAGIC_COOKIE;
            // XOR-MAPPED-ADDRESS (12 bytes)
            attrs.extend_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
            attrs.extend_from_slice(&8u16.to_be_bytes());
            attrs.push(0);
            attrs.push(0x01); // IPv4
            attrs.extend_from_slice(&xport.to_be_bytes());
            attrs.extend_from_slice(&xip.to_be_bytes());
            // MAPPED-ADDRESS (12 bytes)
            attrs.extend_from_slice(&ATTR_MAPPED_ADDRESS.to_be_bytes());
            attrs.extend_from_slice(&8u16.to_be_bytes());
            attrs.push(0);
            attrs.push(0x01);
            attrs.extend_from_slice(&peer.port().to_be_bytes());
            attrs.extend_from_slice(&v4.octets());
        }
        IpAddr::V6(v6) => {
            let xport = peer.port() ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
            let mut mask = [0u8; 16];
            mask[0..4].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
            mask[4..16].copy_from_slice(tx_id);
            let mut xip = v6.octets();
            for i in 0..16 {
                xip[i] ^= mask[i];
            }
            attrs.extend_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
            attrs.extend_from_slice(&20u16.to_be_bytes());
            attrs.push(0);
            attrs.push(0x02); // IPv6
            attrs.extend_from_slice(&xport.to_be_bytes());
            attrs.extend_from_slice(&xip);
        }
    }
    let mut out = Vec::with_capacity(20 + attrs.len());
    out.extend_from_slice(&STUN_BINDING_SUCCESS.to_be_bytes());
    out.extend_from_slice(&(attrs.len() as u16).to_be_bytes());
    out.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    out.extend_from_slice(tx_id);
    out.extend_from_slice(&attrs);
    Some(out)
}

pub fn spawn_stun_responder(
    bind_addr: SocketAddr,
    mut shutdown_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let Ok(sock) = UdpSocket::bind(bind_addr).await else {
            tracing::warn!(%bind_addr, "failed to bind UDP STUN responder (TCP relay remains active)");
            return;
        };
        tracing::info!(%bind_addr, "built-in RFC 5389 UDP STUN responder listening");
        let mut buf = [0u8; 1500];
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                res = sock.recv_from(&mut buf) => {
                    match res {
                        Ok((n, src)) => {
                            if let Some(resp) = build_stun_binding_response(&buf[..n], src) {
                                let _ = sock.send_to(&resp, src).await;
                            }
                        }
                        Err(e) if e.raw_os_error() == Some(10054) => continue,
                        Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
                    }
                }
            }
        }
    })
}

pub fn build_router(state: Arc<RelayState>) -> Router {
    Router::new()
        .route("/healthz", get(handle_healthz))
        .route("/v1/rendezvous/whoami", get(handle_whoami))
        .route("/v1/self-hosted/peers", get(handle_peers))
        .route("/v1/self-hosted/announce", post(handle_announce))
        .route("/v1/self-hosted/punch", post(handle_punch))
        .route("/v1/self-hosted/signal", get(handle_signal_ws))
        .route("/v1/relay/{room}", get(handle_relay_ws))
        .with_state(state)
}

pub struct RunningRelay {
    pub local_addr: SocketAddr,
    pub server_pubkey_hex: String,
    pub access_key: String,
    pub shutdown_tx: watch::Sender<bool>,
    pub join_handle: tokio::task::JoinHandle<()>,
}

pub async fn start_relay(cfg: RelayConfig) -> Result<RunningRelay, String> {
    let valid_key = validate_self_hosted_access_key(Some(&cfg.access_key))?;
    let (_sk, pubkey_hex) = load_or_create_node_identity(&cfg.data_dir)?;
    let state = RelayState::new(valid_key.clone(), pubkey_hex.clone());
    let listener = TcpListener::bind(cfg.bind_addr)
        .await
        .map_err(|e| format!("无法监听 {}: {e}", cfg.bind_addr))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| format!("无法读取监听地址: {e}"))?;

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    if cfg.enable_stun {
        let stun_addr = SocketAddr::new(cfg.bind_addr.ip(), local_addr.port());
        drop(spawn_stun_responder(stun_addr, shutdown_rx.clone()));
    }

    let app = build_router(state);
    let join_handle = tokio::spawn(async move {
        let svc = app.into_make_service_with_connect_info::<SocketAddr>();
        let server = axum::serve(listener, svc).with_graceful_shutdown(async move {
            loop {
                if *shutdown_rx.borrow() {
                    break;
                }
                if shutdown_rx.changed().await.is_err() {
                    break;
                }
            }
        });
        if let Err(e) = server.await {
            tracing::error!(error = %e, "deskhub-relay HTTP/WS server exited with error");
        }
    });

    Ok(RunningRelay {
        local_addr,
        server_pubkey_hex: pubkey_hex,
        access_key: valid_key,
        shutdown_tx,
        join_handle,
    })
}

/// Generates a DeskHub / KuKu compatible `kuku-relay://v1/...` importable share code.
pub fn encode_relay_import_code(name: &str, ws_url: &str, access_key: &str, pubkey_hex: &str) -> String {
    let payload = serde_json::json!({
        "v": 1,
        "nodes": [{
            "name": name,
            "ws_url": ws_url,
            "access_token": access_key,
            "server_pubkey_hex": pubkey_hex,
            "connection_mode": "auto"
        }]
    });
    let bytes = serde_json::to_vec(&payload).unwrap_or_default();
    let b64 = base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, bytes);
    format!("kuku-relay://v1/{b64}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;
    use kuku_proto::{KrpInputPacket, RemoteAppEntry, RemoteNodeKind, RemoteTargetSummary, TargetCapabilities, derive_peer_code};
    use kuku_remote::{
        PrivateNodeAnnounceMeta, RemoteHostBackend, StandbySelfHostedConfig,
        probe_self_hosted_node, smart_connect_self_hosted_peer_with_mode,
        spawn_private_node_standby_worker,
    };

    struct DummyHost {
        inputs: StdMutex<Vec<KrpInputPacket>>,
    }
    impl RemoteHostBackend for DummyHost {
        fn host_identity(&self) -> (String, String, String) {
            ("test-relay-win-host-01".into(), "RelayTestWin".into(), "windows".into())
        }
        fn requires_pin(&self) -> bool { true }
        fn verify_pin(&self, pin: Option<&str>) -> bool { pin == Some("889900") }
        fn verify_pin_channel_bound(&self, tid: &[u8; 32], proof: &str) -> Option<bool> {
            Some(kuku_remote::verify_exact_pin_channel_binding(tid, proof, "889900"))
        }
        fn staging_dir(&self) -> PathBuf { std::env::temp_dir() }
        fn list_targets(&self) -> Vec<RemoteTargetSummary> {
            vec![RemoteTargetSummary {
                id: "display-0".into(),
                name: "Display 1".into(),
                status: "online".into(),
                resolution: (1920, 1080),
                refresh_rate: 60,
                android_api: None,
                capabilities: TargetCapabilities::for_desktop_host(RemoteNodeKind::WindowsDesktop, 1, 60),
                battery_percent: None,
            }]
        }
        fn start_target(&self, _: &str) -> Result<(), String> { Ok(()) }
        fn stop_target(&self, _: &str) -> Result<(), String> { Ok(()) }
        fn clone_target(&self, _: &str, _: Option<&str>) -> Result<String, String> { Err("unsupported".into()) }
        fn list_apps(&self, _: &str) -> Result<Vec<RemoteAppEntry>, String> { Ok(vec![]) }
        fn launch_app(&self, _: &str, _: &str, _: bool, _: Option<&str>) -> Result<String, String> { Ok("ok".into()) }
        fn install_staged_package(&self, _: &str, _: &Path, _: bool) -> Result<(Option<String>, String), String> { Ok((None, "ok".into())) }
        fn latest_frame_seq(&self, _: &str) -> Option<u32> { Some(1) }
        fn latest_rgba_frame(&self, _: &str) -> Option<(u32, u32, u32, u16, Arc<Vec<u8>>)> { None }
        fn dispatch_input(&self, _: &str, packet: KrpInputPacket) -> Result<(), String> {
            self.inputs.lock().unwrap().push(packet);
            Ok(())
        }
    }

    #[test]
    fn stun_binding_response_roundtrip() {
        let mut req = [0u8; 20];
        req[0..2].copy_from_slice(&0x0001u16.to_be_bytes());
        req[4..8].copy_from_slice(&0x2112_A442u32.to_be_bytes());
        req[8..20].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        let peer: SocketAddr = "203.0.113.42:51234".parse().unwrap();
        let resp = build_stun_binding_response(&req, peer).expect("valid STUN response");
        assert_eq!(u16::from_be_bytes([resp[0], resp[1]]), 0x0101);
        assert_eq!(&resp[8..20], &req[8..20]);
        // Verify XOR-MAPPED-ADDRESS decodes back to peer
        let xport = u16::from_be_bytes([resp[26], resp[27]]) ^ 0x2112;
        let xip = u32::from_be_bytes([resp[28], resp[29], resp[30], resp[31]]) ^ 0x2112_A442;
        assert_eq!(xport, 51234);
        assert_eq!(std::net::Ipv4Addr::from(xip), std::net::Ipv4Addr::new(203, 0, 113, 42));
    }

    #[tokio::test]
    async fn e2e_self_hosted_relay_probe_standby_and_e2ee_session() {
        let tmp_dir = std::env::temp_dir().join(format!("deskhub-relay-e2e-{}", Uuid::new_v4()));
        let key = "DeskHubTestRelayKey#2026";
        let relay = start_relay(RelayConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            access_key: key.into(),
            data_dir: tmp_dir.clone(),
            enable_stun: true,
            public_ws_url: None,
        })
        .await
        .expect("start deskhub-relay");

        let ws_url = format!("ws://127.0.0.1:{}", relay.local_addr.port());

        // 1. Probe succeeds with correct key + pinned Ed25519 pubkey
        let probe = probe_self_hosted_node(&ws_url, Some(key), Some(&relay.server_pubkey_hex))
            .await
            .expect("probe_self_hosted_node should succeed");
        assert!(probe.reachable);
        assert!(probe.pubkey_verified);
        assert_eq!(probe.relay_mode.as_deref(), Some("self_hosted"));

        // 2. Wrong access key is strictly rejected (401)
        let bad = probe_self_hosted_node(&ws_url, Some("WrongKey9999"), None).await;
        assert!(bad.is_err(), "wrong access key must be rejected");

        // 3. Wrong pubkey pin is strictly rejected before leaking Access Key
        let bad_pk = probe_self_hosted_node(&ws_url, Some(key), Some(&"00".repeat(32))).await;
        assert!(bad_pk.is_err(), "mismatched pubkey pin must be rejected");

        // 4. Register host standby worker + connect controller via relay_only E2EE tunnel
        let host = Arc::new(DummyHost {
            inputs: StdMutex::new(Vec::new()),
        });
        let peer_code = derive_peer_code("test-relay-win-host-01");
        let standby_stop = spawn_private_node_standby_worker(
            StandbySelfHostedConfig {
                ws_url: ws_url.clone(),
                room_id: peer_code.clone(),
                access_token: Some(key.into()),
                relay_node_id: Some("local-test".into()),
                server_pubkey_hex: Some(relay.server_pubkey_hex.clone()),
                connection_mode: Some("relay_only".into()),
            },
            PrivateNodeAnnounceMeta {
                node_kind: RemoteNodeKind::WindowsDesktop,
                apk_flavor: None,
                krp_port: 0,
            },
            host.clone(),
        );

        // Give standby worker a moment to register on /v1/self-hosted/signal & /v1/relay/{room}
        tokio::time::sleep(Duration::from_millis(350)).await;

        let (client, path_kind) = smart_connect_self_hosted_peer_with_mode(
            &ws_url,
            &peer_code,
            Some(key),
            Some(&relay.server_pubkey_hex),
            Some("relay_only"),
            "test-controller-01",
            "DeskHub-Test",
            "windows",
            Some("889900".into()),
        )
        .await
        .expect("controller should connect through deskhub-relay with full E2EE");
        assert_eq!(path_kind, kuku_proto::TransportPathKind::SelfHostedRelay);
        assert!(client.is_e2ee(), "relay tunnel must enforce end-to-end encryption");

        // 5. Verify input packet traverses E2EE relay pipe to host
        client.ensure_input_target_bound(Some("display-0"));
        client.send_text_commit("HelloRelay").expect("send text over relay");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            if host
                .inputs
                .lock()
                .unwrap()
                .iter()
                .any(|p| matches!(p, KrpInputPacket::TextCommit(s) if s == "HelloRelay"))
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for TextCommit over self-hosted relay"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        client.disconnect();
        let _ = standby_stop.send(true);
        let _ = relay.shutdown_tx.send(true);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
