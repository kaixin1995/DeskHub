//! KuKu Remote (KRP) 纯主控薄封装（P4.5，§8 专项设计）。
//! - 铁律 #1：零 `tauri` 依赖，确保阶段二切换 GPUI 时 100% 复用协议/穿透/自建中继/E2EE/剪贴板；
//! - §8.1：强制 `default-features = false`（彻底禁用 `cloud` 与 `piv`），绝不外连官方 KuKu Cloud；
//! - §8.1：零侵入修改 `reference-projects/kuku-remote/crate` 源码；
//! - §8.2：KRP 专属持久化状态隔离在便携目录 `data/kuku/` 下。

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use base64::Engine;
use kuku_proto::{
    DirectCipherMode, InputAckStatus, KrpInputPacket, SelfHostedRelayNode, StreamQualityPreset,
    VideoFrameCodec,
};
use kuku_remote::frame_ws::{
    BoundTargetSlot, ClientsMap, FrameWsTicketStore, spawn_frame_ws_server_on_handle,
};
use kuku_remote::{
    AuthPendingNotice, ClipboardBundle, KrpRemoteClient, cancel_pending_auth,
    decode_relay_bundle_code, ed25519_pubkey_fingerprint, encode_relay_bundle_code,
    init_global_controller_identity, init_global_pinned_hosts, init_network_profile_cache,
    is_cloud_enabled, probe_self_hosted_node, remove_global_pinned_host_key, scan_lan_peers,
    set_auth_pending_notifier, smart_connect_self_hosted_peer_with_mode, submit_pending_auth,
    with_connect_attempt_id,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

/// 上游 KRP 默认直连 TCP/UDP 端口（17582）。
pub const DEFAULT_KRP_PORT: u16 = kuku_proto::DEFAULT_KRP_PORT;
/// 局域网广播发现端口（UDP 17588）。
pub const KUKU_LAN_DISCOVERY_PORT: u16 = kuku_proto::DEFAULT_DISCOVERY_UDP_PORT;
/// 真实 KuKu 桌面被控端主显示器的默认目标 ID。
const DEFAULT_DESKTOP_TARGET_ID: &str = "display-0";

fn default_desktop_codecs() -> Vec<VideoFrameCodec> {
    // Windows WebView2 往往缺少 OEM HEVC 扩展或易触发 D3D11VideoDecoder TDR/软解卡顿，
    // 严格对齐官方 KuKu 策略：Windows 主控端只声明 H.264（含自动附加的 Dual-YUV444）+ Zlib/RGBA 兜底，
    // 彻底避免被控端切入 HEVC 后解码停顿或模糊回退。
    #[cfg(target_os = "windows")]
    {
        vec![
            VideoFrameCodec::H264AnnexB,
            VideoFrameCodec::ZlibRgb565,
            VideoFrameCodec::ZlibRgba,
            VideoFrameCodec::RawRgba,
        ]
    }
    #[cfg(not(target_os = "windows"))]
    {
        vec![
            VideoFrameCodec::HevcAnnexB,
            VideoFrameCodec::H264AnnexB,
            VideoFrameCodec::ZlibRgb565,
            VideoFrameCodec::ZlibRgba,
            VideoFrameCodec::RawRgba,
        ]
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct KrpHostKeyChangedNotice {
    pub host_id: String,
    pub old_fingerprint: String,
    pub new_fingerprint: String,
    pub message: String,
}

#[derive(Debug, Error)]
pub enum KrpError {
    #[error("KRP 连接失败：{0}")]
    ConnectFailed(String),
    #[error("KRP 主机公钥指纹已变更（设备 {host_id}：{old_fingerprint} -> {new_fingerprint}）")]
    HostKeyChanged {
        host_id: String,
        old_fingerprint: String,
        new_fingerprint: String,
        message: String,
    },
    #[error("KRP 会话不存在：{0}")]
    SessionNotFound(Uuid),
    #[error("KRP 操作失败：{0}")]
    OperationFailed(String),
    #[error("剪贴板同步错误：{0}")]
    Clipboard(String),
}

/// 解析上游 `[HOST_KEY_CHANGED host=<id> old=<fp> new=<fp>]` 结构化指纹变更报错。
pub fn parse_host_key_changed_error(raw: &str) -> Option<KrpHostKeyChangedNotice> {
    let tag = "[HOST_KEY_CHANGED ";
    let start = raw.find(tag)? + tag.len();
    let tail = &raw[start..];
    let end = tail.find(']')?;
    let body = &tail[..end];

    let mut host_id = None;
    let mut old_fp = None;
    let mut new_fp = None;
    for part in body.split_whitespace() {
        if let Some(v) = part.strip_prefix("host=") {
            host_id = Some(v.to_string());
        } else if let Some(v) = part.strip_prefix("old=") {
            old_fp = Some(v.to_string());
        } else if let Some(v) = part.strip_prefix("new=") {
            new_fp = Some(v.to_string());
        }
    }
    Some(KrpHostKeyChangedNotice {
        host_id: host_id?,
        old_fingerprint: old_fp?,
        new_fingerprint: new_fp?,
        message: raw.to_string(),
    })
}

fn classify_connect_error(raw: String) -> KrpError {
    if let Some(notice) = parse_host_key_changed_error(&raw) {
        return KrpError::HostKeyChanged {
            host_id: notice.host_id,
            old_fingerprint: notice.old_fingerprint,
            new_fingerprint: notice.new_fingerprint,
            message: notice.message,
        };
    }
    KrpError::ConnectFailed(raw)
}

/// 判断给定地址是否为纯 9 位设备码（避免把仅填写 9 位码的 host 误当成局域网直连地址）。
pub fn extract_pure_nine_digit_peer_code(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let host_part = if let Some((h, p)) = trimmed.rsplit_once(':') {
        if !h.contains(':') && p.chars().all(|c| c.is_ascii_digit()) {
            h
        } else {
            trimmed
        }
    } else {
        trimmed
    };
    let digits: String = host_part.chars().filter(|c| !c.is_whitespace() && *c != '-').collect();
    if digits.len() == 9 && digits.chars().all(|c| c.is_ascii_digit()) {
        Some(digits)
    } else {
        None
    }
}

/// 标准化局域网直连地址：若未指定端口或端口为 `:0`，自动补齐默认 KRP 端口 `17582`。
pub fn normalize_direct_krp_addr(raw: &str, fallback_port: u16) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || extract_pure_nine_digit_peer_code(trimmed).is_some() {
        return None;
    }
    let port = if fallback_port > 0 {
        fallback_port
    } else {
        DEFAULT_KRP_PORT
    };
    if trimmed.starts_with('[') {
        let end = trimmed.find(']')?;
        let host_part = &trimmed[..=end];
        if host_part.len() <= 2 {
            return None;
        }
        let rest = &trimmed[end + 1..];
        if rest.is_empty() {
            return Some(format!("{host_part}:{port}"));
        }
        let p_str = rest.strip_prefix(':')?;
        if p_str.is_empty() {
            return Some(format!("{host_part}:{port}"));
        }
        let parsed = p_str.parse::<u16>().ok()?;
        let eff_port = if parsed > 0 { parsed } else { port };
        return Some(format!("{host_part}:{eff_port}"));
    }
    // 裸 IPv6 地址（含多个冒号）
    if trimmed.matches(':').count() > 1 {
        return Some(format!("[{trimmed}]:{port}"));
    }
    if let Some((host, p_str)) = trimmed.rsplit_once(':') {
        let host = host.trim();
        if host.is_empty() {
            return None;
        }
        if p_str.is_empty() {
            return Some(format!("{host}:{port}"));
        }
        let parsed = p_str.parse::<u16>().ok()?;
        let eff_port = if parsed > 0 { parsed } else { port };
        Some(format!("{host}:{eff_port}"))
    } else {
        Some(format!("{trimmed}:{port}"))
    }
}

/// 解除本地 `data/kuku/pinned_hosts.json` 中指定主机的旧 Ed25519 公钥钉扎（用户确认重新信任后调用）。
pub fn unpin_krp_host_key(host_id: &str) {
    remove_global_pinned_host_key(host_id);
}

/// 验证上游 `cloud` 编译特性已彻底关闭（§8.1 验收标准）。
pub fn is_cloud_disabled() -> bool {
    !is_cloud_enabled()
}

fn default_true() -> bool {
    true
}

fn deserialize_opt_uuid_lenient<'de, D>(deserializer: D) -> Result<Option<Uuid>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    match opt {
        None => Ok(None),
        Some(s) if s.trim().is_empty() => Ok(None),
        Some(s) => Uuid::parse_str(s.trim())
            .map(Some)
            .map_err(serde::de::Error::custom),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KrpConnectionMode {
    #[default]
    Auto,
    LanDirect,
    SelfHostedRelay,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KrpServerOptions {
    #[serde(default)]
    pub connection_mode: KrpConnectionMode,
    #[serde(default)]
    pub peer_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_uuid_lenient")]
    pub relay_id: Option<Uuid>,
    #[serde(default)]
    pub target_fps: Option<u32>,
    #[serde(default = "default_true")]
    pub enable_audio: bool,
    #[serde(default)]
    pub prefer_yuv444: bool,
}

impl Default for KrpServerOptions {
    fn default() -> Self {
        Self {
            connection_mode: KrpConnectionMode::Auto,
            peer_id: None,
            relay_id: None,
            target_fps: Some(60),
            enable_audio: true,
            prefer_yuv444: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KrpDiscoveredPeer {
    pub addr: String,
    pub host_id: String,
    pub host_name: String,
    pub platform: String,
    pub krp_port: u16,
    pub requires_pin: bool,
    pub target_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KrpRelayProbeView {
    pub reachable: bool,
    pub rtt_ms: Option<u32>,
    pub server_version: Option<String>,
    pub relay_mode: Option<String>,
    pub server_pubkey_hex: Option<String>,
    pub pubkey_verified: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KrpRelayShareItem {
    pub name: String,
    pub ws_url: String,
    pub access_token: Option<String>,
    pub server_pubkey_hex: Option<String>,
    pub connection_mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KrpTargetView {
    pub id: String,
    pub name: String,
    pub status: String,
    pub width: u32,
    pub height: u32,
    pub refresh_rate: u32,
    #[serde(default = "default_true")]
    pub input_supported: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing_permissions_hint: Option<String>,
    #[serde(default)]
    pub is_virtual: bool,
    #[serde(default)]
    pub supports_virtual_display: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtual_display_ready: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KrpDisplayModeOptionView {
    pub width: u32,
    pub height: u32,
    pub is_native: bool,
    pub has_hi_dpi: bool,
    pub has_lo_dpi: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KrpDisplayModesView {
    pub target_id: String,
    pub current_width: u32,
    pub current_height: u32,
    pub original_width: u32,
    pub original_height: u32,
    pub modes: Vec<KrpDisplayModeOptionView>,
    pub current_hi_dpi: bool,
    pub supports_hi_dpi: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_scale_percent: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended_scale_percent: Option<u32>,
    #[serde(default)]
    pub scale_options: Vec<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KrpFrameWsEndpoint {
    pub ws_url: String,
    pub ticket: String,
    /// `frame_ws` 客户端索引键（与 `session_id` 一致）。
    pub host_id: String,
    /// 被控端真实 `host_id`（用于指纹钉扎与展示）。
    pub remote_host_id: String,
    pub host_name: String,
    pub host_platform: String,
    pub host_pubkey_hex: Option<String>,
    pub host_fingerprint: Option<String>,
    pub target_id: String,
    pub targets: Vec<KrpTargetView>,
    pub transport_label: String,
    pub encryption_label: String,
    pub is_e2ee: bool,
    pub enable_audio: bool,
    pub prefer_yuv444: bool,
    pub target_fps: u32,
    #[serde(default)]
    pub initial_quality: String,
    #[serde(default)]
    pub cursor_capture: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing_permissions_hint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KrpInputDiagnosticsView {
    pub connected: bool,
    pub udp_active: bool,
    pub target_id: String,
    pub cursor_capture: bool,
    pub cursor_shape: u8,
    pub cursor_visible: bool,
    pub last_input_ack_gen: u64,
    pub last_input_ack_seq: u32,
    /// `"none" | "acked" | "rejected_permission" | "rejected_paused" | "unsupported"`
    pub last_input_ack_status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KrpAuthPendingEvent {
    #[serde(default)]
    pub session_id: Option<Uuid>,
    pub attempt_id: String,
    pub host_id: String,
    pub host_name: String,
    pub request_id: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KrpConnectParams {
    pub session_id: Uuid,
    #[serde(default)]
    pub mode: KrpConnectionMode,
    /// 局域网直连时为 `host:port`（如 `192.168.1.50:17582`）。
    #[serde(default)]
    pub direct_addr: Option<String>,
    /// 自建中继模式下的 9 位设备码或房间号。
    #[serde(default)]
    pub peer_code: Option<String>,
    #[serde(default)]
    pub relay_ws_url: Option<String>,
    #[serde(default)]
    pub relay_access_key: Option<String>,
    #[serde(default)]
    pub relay_pubkey_hex: Option<String>,
    #[serde(default)]
    pub relay_connection_mode: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub target_fps: Option<u32>,
    #[serde(default = "default_true")]
    pub enable_audio: bool,
    #[serde(default)]
    pub prefer_yuv444: bool,
}

/// 防剪贴板回环刷写追踪器（SHA-256 规范化内容哈希，单一最近同步态防止 A->B->A 误拦截与 RPC 失败提前提交）。
#[derive(Debug, Default)]
pub struct ClipboardLoopGuard {
    last_synced_hash: Option<[u8; 32]>,
}

impl ClipboardLoopGuard {
    pub fn hash_text(text: &str) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(b"text:");
        h.update(text.as_bytes());
        h.finalize().into()
    }

    pub fn hash_rgba(width: u32, height: u32, rgba: &[u8]) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(b"rgba:");
        h.update(width.to_le_bytes());
        h.update(height.to_le_bytes());
        h.update(rgba);
        h.finalize().into()
    }

    fn hash_raw(data: &[u8]) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(data);
        h.finalize().into()
    }

    pub fn is_new_digest(&self, digest: [u8; 32]) -> bool {
        self.last_synced_hash != Some(digest)
    }

    pub fn commit_digest(&mut self, digest: [u8; 32]) {
        self.last_synced_hash = Some(digest);
    }

    pub fn should_apply_remote(&mut self, payload: &[u8]) -> bool {
        let digest = Self::hash_raw(payload);
        if !self.is_new_digest(digest) {
            return false;
        }
        self.commit_digest(digest);
        true
    }

    pub fn should_push_local(&mut self, payload: &[u8]) -> bool {
        let digest = Self::hash_raw(payload);
        if !self.is_new_digest(digest) {
            return false;
        }
        self.commit_digest(digest);
        true
    }
}

fn os_clipboard_lock() -> &'static StdMutex<()> {
    static LOCK: OnceLock<StdMutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| StdMutex::new(()))
}

fn client_platform() -> &'static str {
    std::env::consts::OS
}

fn is_non_fallback_direct_error(err: &KrpError) -> bool {
    if matches!(err, KrpError::HostKeyChanged { .. }) {
        return true;
    }
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("invalid_pin_or_token")
        || msg.contains("rate_limited")
        || msg.contains("connection_cancelled")
        || msg.contains("host_identity_mismatch")
        || msg.contains("manual approval rejected")
        || msg.contains("auth cancelled")
}

/// 初始化隔离在便携目录 `data/kuku/` 下的 KRP 主控身份、钉扎指纹与网络画像缓存（§8.2）。
pub fn init_krp_data_dir(data_dir: &Path) -> Result<String, KrpError> {
    let kuku_dir = data_dir.join("kuku");
    std::fs::create_dir_all(&kuku_dir)
        .map_err(|e| KrpError::OperationFailed(format!("创建 data/kuku 目录失败：{e}")))?;
    let kp = init_global_controller_identity(&kuku_dir);
    init_global_pinned_hosts(&kuku_dir);
    let _ = init_network_profile_cache(&kuku_dir);
    let pk = kp.pubkey_hex();
    Ok(format!("deskhub-{}", &pk[..16.min(pk.len())]))
}

/// 局域网 UDP 17588 扫描发现 KuKu 被控端。
pub async fn discover_lan_peers(timeout_ms: u64) -> Vec<KrpDiscoveredPeer> {
    let peers = scan_lan_peers(KUKU_LAN_DISCOVERY_PORT, timeout_ms.clamp(300, 5000)).await;
    peers
        .into_iter()
        .map(|p| {
            let krp_port = if p.beacon.krp_port > 0 {
                p.beacon.krp_port
            } else {
                DEFAULT_KRP_PORT
            };
            let normalized_addr = if let Ok(sa) = p.addr.parse::<std::net::SocketAddr>() {
                let port = if sa.port() > 0 { sa.port() } else { krp_port };
                std::net::SocketAddr::new(sa.ip(), port).to_string()
            } else {
                normalize_direct_krp_addr(&p.addr, krp_port).unwrap_or(p.addr)
            };
            KrpDiscoveredPeer {
                addr: normalized_addr,
                host_id: p.beacon.host_id,
                host_name: p.beacon.host_name,
                platform: p.beacon.platform,
                krp_port,
                requires_pin: p.beacon.requires_pin,
                target_count: p.beacon.target_count,
            }
        })
        .collect()
}

/// 探测自建 `kuku-relay` 节点连通性与延迟。
pub async fn probe_self_hosted_relay(
    ws_url: &str,
    access_key: Option<&str>,
    expected_pubkey_hex: Option<&str>,
) -> Result<KrpRelayProbeView, KrpError> {
    let res = probe_self_hosted_node(ws_url, access_key, expected_pubkey_hex)
        .await
        .map_err(KrpError::OperationFailed)?;
    Ok(KrpRelayProbeView {
        reachable: res.reachable,
        rtt_ms: res.rtt_ms,
        server_version: res.server_version,
        relay_mode: res.relay_mode,
        server_pubkey_hex: res.server_pubkey_hex,
        pubkey_verified: res.pubkey_verified,
    })
}

/// 解码 `kuku-relay://v1/...` 或 PBKDF2+AES-GCM 加密的 `kuku-relay://enc1/...` 分享码。
pub fn decode_relay_share_code(
    code: &str,
    passphrase: Option<&str>,
) -> Result<Vec<KrpRelayShareItem>, KrpError> {
    let nodes = decode_relay_bundle_code(code, passphrase).map_err(KrpError::OperationFailed)?;
    Ok(nodes
        .into_iter()
        .map(|n| KrpRelayShareItem {
            name: n.name,
            ws_url: n.ws_url,
            access_token: n.access_token,
            server_pubkey_hex: n.server_pubkey_hex,
            connection_mode: n.connection_mode.unwrap_or_else(|| "auto".into()),
        })
        .collect())
}

/// 导出自建节点为 `kuku-relay://v1/...` 或加密分享码。
pub fn encode_relay_share_code(
    items: &[KrpRelayShareItem],
    passphrase: Option<&str>,
) -> Result<String, KrpError> {
    let nodes: Vec<SelfHostedRelayNode> = items
        .iter()
        .map(|it| SelfHostedRelayNode {
            id: Uuid::new_v4().to_string(),
            name: it.name.clone(),
            ws_url: it.ws_url.clone(),
            access_token: it.access_token.clone(),
            server_pubkey_hex: it.server_pubkey_hex.clone(),
            connection_mode: Some(it.connection_mode.clone()),
            link_mode: None,
            updated_at_ms: 0,
        })
        .collect();
    encode_relay_bundle_code(&nodes, passphrase).map_err(KrpError::OperationFailed)
}

#[derive(Debug, Clone)]
struct ActiveSessionMeta {
    target_id: String,
    transport_label: String,
    enable_audio: bool,
    prefer_yuv444: bool,
    target_fps: u32,
    quality_preset: StreamQualityPreset,
    max_height_px: Option<u32>,
    rgba_fallback: bool,
    cursor_capture: bool,
}

type DisconnectCallback = Arc<dyn Fn(Uuid, String) + Send + Sync>;

struct AttemptCleanupGuard {
    pending_set: Arc<Mutex<HashSet<String>>>,
    attempt_sessions: Arc<Mutex<HashMap<String, Uuid>>>,
    attempt_id: String,
}

impl Drop for AttemptCleanupGuard {
    fn drop(&mut self) {
        self.pending_set.lock().remove(&self.attempt_id);
        self.attempt_sessions.lock().remove(&self.attempt_id);
    }
}

pub struct KrpManager {
    device_id: String,
    clients: ClientsMap,
    tickets: FrameWsTicketStore,
    frame_ws_port: Mutex<Option<u16>>,
    active_meta: Arc<Mutex<HashMap<Uuid, ActiveSessionMeta>>>,
    bound_targets: Arc<Mutex<HashMap<Uuid, BoundTargetSlot>>>,
    clip_guards: Arc<Mutex<HashMap<Uuid, ClipboardLoopGuard>>>,
    auth_pending_attempts: Arc<Mutex<HashSet<String>>>,
    attempt_sessions: Arc<Mutex<HashMap<String, Uuid>>>,
    on_disconnected: DisconnectCallback,
}

fn format_encryption_label(client: &KrpRemoteClient) -> String {
    if !client.is_e2ee() {
        return "直连未加密".into();
    }
    match client.effective_encryption_mode {
        DirectCipherMode::Full => "端到端全加密".into(),
        DirectCipherMode::Weak => "端到端轻加密".into(),
        DirectCipherMode::None => "局域网信令加密".into(),
    }
}

fn format_transport_label(path: kuku_proto::TransportPathKind, is_lan: bool) -> String {
    match path {
        kuku_proto::TransportPathKind::DirectP2p => {
            if is_lan {
                "局域网直连".into()
            } else {
                "P2P 直连".into()
            }
        }
        kuku_proto::TransportPathKind::SelfHostedRelay => "自建中继".into(),
        _ => format!("{path:?}"),
    }
}

fn map_target_views(targets_raw: Vec<kuku_proto::RemoteTargetSummary>) -> Vec<KrpTargetView> {
    targets_raw
        .into_iter()
        .map(|t| {
            let missing_hint = t
                .capabilities
                .mcp
                .as_ref()
                .and_then(|m| m.missing_permissions_hint.clone())
                .filter(|s| !s.trim().is_empty());
            let input_supported = t.capabilities.input.hid_keyboard
                || t.capabilities.input.relative_mouse
                || t.capabilities.input.multitouch_slots > 0;
            let desktop = t.capabilities.desktop.as_ref();
            KrpTargetView {
                id: t.id,
                name: t.name,
                status: t.status,
                width: t.resolution.0,
                height: t.resolution.1,
                refresh_rate: t.refresh_rate,
                input_supported,
                missing_permissions_hint: missing_hint,
                is_virtual: desktop.is_some_and(|d| d.is_virtual),
                supports_virtual_display: desktop.is_some_and(|d| d.supports_virtual_display),
                virtual_display_ready: desktop.and_then(|d| d.virtual_display_ready),
            }
        })
        .collect()
}

fn quality_preset_to_ui_id(preset: StreamQualityPreset, max_height_px: Option<u32>) -> String {
    match preset {
        StreamQualityPreset::Original => "original".into(),
        StreamQualityPreset::Ultra => match max_height_px {
            Some(h) if h >= 2000 => "4k".into(),
            _ => "2k".into(),
        },
        StreamQualityPreset::Balanced => "1080p".into(),
        StreamQualityPreset::Smooth | StreamQualityPreset::Low | StreamQualityPreset::UltraLow => {
            "720p".into()
        }
        StreamQualityPreset::Auto => "auto".into(),
    }
}

fn build_endpoint_view(
    port: u16,
    ticket: String,
    host_key: String,
    client: &KrpRemoteClient,
    targets_raw: Vec<kuku_proto::RemoteTargetSummary>,
    meta: &ActiveSessionMeta,
) -> KrpFrameWsEndpoint {
    let host_pubkey_hex = client.host_identity_pubkey_hex.clone();
    let host_fingerprint = host_pubkey_hex
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(ed25519_pubkey_fingerprint);
    let targets = map_target_views(targets_raw);
    let missing_permissions_hint = targets
        .iter()
        .find(|t| t.id == meta.target_id)
        .and_then(|t| t.missing_permissions_hint.clone())
        .or_else(|| targets.iter().find_map(|t| t.missing_permissions_hint.clone()));

    KrpFrameWsEndpoint {
        ws_url: format!("ws://127.0.0.1:{port}/frame-ws"),
        ticket,
        host_id: host_key,
        remote_host_id: client.host_id.clone(),
        host_name: client.host_name.clone(),
        host_platform: client.host_platform.clone(),
        host_pubkey_hex,
        host_fingerprint,
        target_id: meta.target_id.clone(),
        targets,
        transport_label: meta.transport_label.clone(),
        encryption_label: format_encryption_label(client),
        is_e2ee: client.is_e2ee(),
        enable_audio: meta.enable_audio,
        prefer_yuv444: meta.prefer_yuv444,
        target_fps: meta.target_fps,
        initial_quality: quality_preset_to_ui_id(meta.quality_preset, meta.max_height_px),
        cursor_capture: meta.cursor_capture,
        missing_permissions_hint,
    }
}

impl KrpManager {
    pub fn new<F, D>(data_dir: &Path, on_auth_pending: F, on_disconnected: D) -> Result<Self, KrpError>
    where
        F: Fn(KrpAuthPendingEvent) + Send + Sync + 'static,
        D: Fn(Uuid, String) + Send + Sync + 'static,
    {
        let device_id = init_krp_data_dir(data_dir)?;
        if let Ok(rt_handle) = tokio::runtime::Handle::try_current() {
            kuku_remote::register_runtime_handle(rt_handle);
        }
        let auth_pending_attempts = Arc::new(Mutex::new(HashSet::new()));
        let attempt_sessions: Arc<Mutex<HashMap<String, Uuid>>> = Arc::new(Mutex::new(HashMap::new()));
        let attempts_ref = auth_pending_attempts.clone();
        let sessions_ref = attempt_sessions.clone();
        set_auth_pending_notifier(Arc::new(move |notice: AuthPendingNotice| {
            let session_id = if !notice.attempt_id.trim().is_empty() {
                attempts_ref.lock().insert(notice.attempt_id.clone());
                sessions_ref.lock().get(&notice.attempt_id).copied()
            } else {
                None
            };
            on_auth_pending(KrpAuthPendingEvent {
                session_id,
                attempt_id: notice.attempt_id,
                host_id: notice.host_id,
                host_name: notice.host_name,
                request_id: notice.request_id,
            });
        }));

        Ok(Self {
            device_id,
            clients: Arc::new(StdMutex::new(HashMap::new())),
            tickets: FrameWsTicketStore::new(),
            frame_ws_port: Mutex::new(None),
            active_meta: Arc::new(Mutex::new(HashMap::new())),
            bound_targets: Arc::new(Mutex::new(HashMap::new())),
            clip_guards: Arc::new(Mutex::new(HashMap::new())),
            auth_pending_attempts,
            attempt_sessions,
            on_disconnected: Arc::new(on_disconnected),
        })
    }

    fn upsert_bound_target_slot(&self, session_id: Uuid, target_id: &str) -> BoundTargetSlot {
        let mut map = self.bound_targets.lock();
        let slot = map
            .entry(session_id)
            .or_insert_with(|| Arc::new(StdMutex::new(None)))
            .clone();
        if let Ok(mut g) = slot.lock() {
            *g = Some(target_id.to_owned());
        }
        slot
    }

    fn ensure_frame_ws_port(&self) -> Result<u16, KrpError> {
        let mut guard = self.frame_ws_port.lock();
        if let Some(p) = *guard {
            return Ok(p);
        }
        let handle = tokio::runtime::Handle::try_current()
            .map_err(|_| KrpError::OperationFailed("缺少 Tokio 异步运行时".into()))?;
        let port = spawn_frame_ws_server_on_handle(&handle, self.clients.clone(), self.tickets.clone());
        if port == 0 {
            return Err(KrpError::OperationFailed("无法启动本地 frame_ws 媒体转发服务".into()));
        }
        *guard = Some(port);
        Ok(port)
    }

    /// 返回当前进程本地 `frame_ws` 回环端口（供 `deskhub-web` 同源反代，严禁信任客户端传入端口）。
    pub fn frame_ws_port(&self) -> Option<u16> {
        *self.frame_ws_port.lock()
    }

    /// 将指定 UTF-8 文本直接推送到远端 KRP 剪贴板（供浏览器 Web 模式推送浏览器剪贴板文本，带防回环去重）。
    pub async fn push_clipboard_text(
        &self,
        session_id: Uuid,
        text: &str,
    ) -> Result<bool, KrpError> {
        if text.is_empty() {
            return Ok(false);
        }
        let client = self.get_client(session_id)?;
        let target_id = self.active_target_id(session_id);
        let digest = ClipboardLoopGuard::hash_text(text);
        let is_new = self
            .clip_guards
            .lock()
            .entry(session_id)
            .or_default()
            .is_new_digest(digest);
        if !is_new {
            return Ok(false);
        }
        client
            .set_clipboard(&target_id, text)
            .await
            .map_err(KrpError::OperationFailed)?;
        self.clip_guards
            .lock()
            .entry(session_id)
            .or_default()
            .commit_digest(digest);
        Ok(true)
    }

    /// 连接 KRP 远端主机：
    /// - `LanDirect`：仅局域网 IP:Port 直连；
    /// - `SelfHostedRelay`：经自建 `kuku-relay` 9 位设备码穿透/中继；
    /// - `Auto`：若同时填写了局域网地址与自建中继，则先短超时尝试直连，失败自动无缝回落自建中继。
    pub async fn connect(&self, params: KrpConnectParams) -> Result<KrpFrameWsEndpoint, KrpError> {
        // 清理可能误塞进 direct_addr 的纯 9 位设备码
        let inferred_peer = params
            .direct_addr
            .as_deref()
            .and_then(extract_pure_nine_digit_peer_code);
        let peer_code = params
            .peer_code
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or(inferred_peer);
        let direct_addr = params
            .direct_addr
            .as_deref()
            .and_then(|raw| normalize_direct_krp_addr(raw, DEFAULT_KRP_PORT));
        let relay_ws_url = params
            .relay_ws_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let attempt_id = Uuid::new_v4().to_string();
        self.attempt_sessions
            .lock()
            .insert(attempt_id.clone(), params.session_id);
        let _attempt_guard = AttemptCleanupGuard {
            pending_set: self.auth_pending_attempts.clone(),
            attempt_sessions: self.attempt_sessions.clone(),
            attempt_id: attempt_id.clone(),
        };
        let platform = client_platform();

        let (client, transport_label) = match params.mode {
            KrpConnectionMode::SelfHostedRelay => {
                let ws_url = relay_ws_url
                    .as_deref()
                    .ok_or_else(|| KrpError::ConnectFailed("请先绑定自建 kuku-relay 中继节点。".into()))?;
                let code = peer_code
                    .as_deref()
                    .ok_or_else(|| KrpError::ConnectFailed("请输入远端 9 位设备码。".into()))?;
                let (c, path_kind) = with_connect_attempt_id(
                    attempt_id.clone(),
                    smart_connect_self_hosted_peer_with_mode(
                        ws_url,
                        code,
                        params.relay_access_key.as_deref(),
                        params.relay_pubkey_hex.as_deref(),
                        params.relay_connection_mode.as_deref(),
                        &self.device_id,
                        "DeskHub",
                        platform,
                        params.password.clone(),
                    ),
                )
                .await
                .map_err(classify_connect_error)?;
                let label = format_transport_label(path_kind, c.is_local_lan_session());
                (c, label)
            }
            KrpConnectionMode::LanDirect => {
                let addr = direct_addr
                    .as_deref()
                    .ok_or_else(|| KrpError::ConnectFailed("局域网直连模式下请填写有效的 IP:端口（默认 17582）。".into()))?;
                let c = with_connect_attempt_id(
                    attempt_id.clone(),
                    KrpRemoteClient::connect(
                        addr,
                        "DeskHub",
                        platform,
                        params.password.clone(),
                        None,
                    ),
                )
                .await
                .map_err(classify_connect_error)?;
                (c, "局域网直连".to_string())
            }
            KrpConnectionMode::Auto => {
                let has_relay = relay_ws_url.is_some() && peer_code.is_some();
                if let Some(addr) = direct_addr.as_deref() {
                    let mut direct_fut = Box::pin(with_connect_attempt_id(
                        attempt_id.clone(),
                        KrpRemoteClient::connect(
                            addr,
                            "DeskHub",
                            platform,
                            params.password.clone(),
                            None,
                        ),
                    ));
                    let direct_res = if has_relay {
                        let sleep = tokio::time::sleep(Duration::from_millis(4500));
                        tokio::pin!(sleep);
                        tokio::select! {
                            res = &mut direct_fut => res,
                            _ = &mut sleep => {
                                // 若局域网直连已进入 5 分钟动态安全码 / 被控端人工放行阶段，严禁超时打断
                                if self.auth_pending_attempts.lock().contains(&attempt_id) {
                                    direct_fut.await
                                } else {
                                    Err("局域网直连超时，正在回落自建中继".to_string())
                                }
                            }
                        }
                    } else {
                        direct_fut.await
                    };
                    match direct_res {
                        Ok(c) => (c, "局域网直连".to_string()),
                        Err(direct_err) => {
                            let classified = classify_connect_error(direct_err);
                            // 公钥指纹冲突、凭据错误、限流、手动取消等致命结果严禁回落中继
                            if is_non_fallback_direct_error(&classified) {
                                return Err(classified);
                            }
                            let (Some(ws_url), Some(code)) = (relay_ws_url.as_deref(), peer_code.as_deref()) else {
                                return Err(classified);
                            };
                            tracing::info!(
                                addr = %addr,
                                peer_code = %code,
                                "KRP Auto direct connect failed, falling back to self-hosted relay"
                            );
                            let (c, path_kind) = with_connect_attempt_id(
                                attempt_id.clone(),
                                smart_connect_self_hosted_peer_with_mode(
                                    ws_url,
                                    code,
                                    params.relay_access_key.as_deref(),
                                    params.relay_pubkey_hex.as_deref(),
                                    params.relay_connection_mode.as_deref(),
                                    &self.device_id,
                                    "DeskHub",
                                    platform,
                                    params.password.clone(),
                                ),
                            )
                            .await
                            .map_err(classify_connect_error)?;
                            let label = format_transport_label(path_kind, c.is_local_lan_session());
                            (c, label)
                        }
                    }
                } else if let (Some(ws_url), Some(code)) = (relay_ws_url.as_deref(), peer_code.as_deref()) {
                    let (c, path_kind) = with_connect_attempt_id(
                        attempt_id.clone(),
                        smart_connect_self_hosted_peer_with_mode(
                            ws_url,
                            code,
                            params.relay_access_key.as_deref(),
                            params.relay_pubkey_hex.as_deref(),
                            params.relay_connection_mode.as_deref(),
                            &self.device_id,
                            "DeskHub",
                            platform,
                            params.password.clone(),
                        ),
                    )
                    .await
                    .map_err(classify_connect_error)?;
                    let label = format_transport_label(path_kind, c.is_local_lan_session());
                    (c, label)
                } else {
                    return Err(KrpError::ConnectFailed(
                        "请填写局域网 IP:17582，或同时配置自建中继节点与 9 位设备码。".into(),
                    ));
                }
            }
        };

        // 启用 Rust 侧 arboard 原生双向剪贴板同步（§8.4：绕开浏览器权限坑并防回环；异步丢进 blocking 池防止卡死读循环）
        let _ = client.set_auto_clipboard(true).await;
        let guards = self.clip_guards.clone();
        let sid = params.session_id;
        let rt_handle = tokio::runtime::Handle::current();
        client.set_clipboard_bundle_callback(Some(Arc::new(move |bundle: ClipboardBundle| {
            let guards_c = guards.clone();
            rt_handle.spawn_blocking(move || {
                apply_remote_clipboard_to_os(sid, &guards_c, &bundle);
            });
        })));

        let targets_raw = match client.refresh_targets().await {
            Ok(t) if !t.is_empty() => t,
            _ => client.cached_targets(),
        };
        let target_id = targets_raw
            .first()
            .map(|t| t.id.clone())
            .unwrap_or_else(|| DEFAULT_DESKTOP_TARGET_ID.to_string());
        let max_fps = params.target_fps.unwrap_or(60).clamp(15, 144);

        // 显式声明桌面编码能力（Windows 锁定 H.264 零延迟链路，避开 WebView2 HEVC 兼容性坑）
        client
            .subscribe_stream_with_codecs(&target_id, max_fps, default_desktop_codecs())
            .await
            .map_err(KrpError::OperationFailed)?;
        // 默认关闭被控端视频合入光标，避免 Windows/VM 旧会话遗留 CAPTURE_CURSOR_IN_VIDEO=true 导致本地隐藏光标且画面无指针
        let _ = client.set_cursor_capture(&target_id, false).await;

        // 局域网直连默认直接启用 Original（50~100 Mbps 高码率 + 固定低 QP 10..22 + 零动态降帧震荡），
        // 彻底消除局域网画面发糊与动态探速卡顿；外网/自建中继保持 Auto 智能自适应。
        let is_lan_link = client.is_local_lan_session() || transport_label == "局域网直连";
        let initial_preset = if is_lan_link {
            StreamQualityPreset::Original
        } else {
            StreamQualityPreset::Auto
        };
        if is_lan_link || params.prefer_yuv444 {
            let _ = client
                .set_stream_quality_full(
                    &target_id,
                    initial_preset,
                    Some(max_fps),
                    None,
                    None,
                    None,
                    Some(params.prefer_yuv444),
                )
                .await;
        }
        client.ensure_input_target_bound(Some(&target_id));

        let port = match self.ensure_frame_ws_port() {
            Ok(p) => p,
            Err(e) => {
                client.disconnect();
                return Err(e);
            }
        };
        let host_key = params.session_id.to_string();
        if let Ok(mut map) = self.clients.lock()
            && let Some(old) = map.insert(host_key.clone(), client.clone())
        {
            old.disconnect();
        }
        let meta = ActiveSessionMeta {
            target_id: target_id.clone(),
            transport_label,
            enable_audio: params.enable_audio,
            prefer_yuv444: params.prefer_yuv444,
            target_fps: max_fps,
            quality_preset: initial_preset,
            max_height_px: None,
            rgba_fallback: false,
            cursor_capture: false,
        };
        self.active_meta.lock().insert(params.session_id, meta.clone());
        let bound_slot = self.upsert_bound_target_slot(params.session_id, &target_id);

        // 响应式监听底层 KRP 意外断线（zero-polling），及时清理并通知前端进入断开/重连态
        let mut disc_rx = client.subscribe_disconnect();
        let clients_ref = self.clients.clone();
        let meta_ref = self.active_meta.clone();
        let bound_ref = self.bound_targets.clone();
        let guards_ref = self.clip_guards.clone();
        let on_disc = self.on_disconnected.clone();
        let client_weak = Arc::downgrade(&client);
        let key_for_watch = host_key.clone();
        tokio::spawn(async move {
            loop {
                if *disc_rx.borrow() {
                    break;
                }
                if disc_rx.changed().await.is_err() {
                    break;
                }
            }
            let mut should_emit = false;
            if let Ok(mut map) = clients_ref.lock()
                && let Some(existing) = map.get(&key_for_watch)
                && client_weak
                    .upgrade()
                    .is_some_and(|c| Arc::ptr_eq(existing, &c))
            {
                map.remove(&key_for_watch);
                should_emit = true;
            }
            if should_emit {
                meta_ref.lock().remove(&sid);
                bound_ref.lock().remove(&sid);
                guards_ref.lock().remove(&sid);
                on_disc(sid, "远端 KRP 连接已断开".into());
            }
        });

        let ticket = self.tickets.issue_for_slot(&host_key, 0, bound_slot);

        Ok(build_endpoint_view(
            port,
            ticket,
            host_key,
            &client,
            targets_raw,
            &meta,
        ))
    }

    /// 签发新的一次性 `frame_ws` 票据，供拖出独立窗口热迁移不断线（§8.4）。
    pub fn issue_frame_ws_ticket(&self, session_id: Uuid) -> Result<KrpFrameWsEndpoint, KrpError> {
        let client = self.get_client(session_id)?;
        let port = self.ensure_frame_ws_port()?;
        let host_key = session_id.to_string();
        let meta = self
            .active_meta
            .lock()
            .get(&session_id)
            .cloned()
            .unwrap_or_else(|| ActiveSessionMeta {
                target_id: DEFAULT_DESKTOP_TARGET_ID.into(),
                transport_label: if client.is_local_lan_session() {
                    "局域网直连".into()
                } else {
                    "自建中继".into()
                },
                enable_audio: true,
                prefer_yuv444: false,
                target_fps: 60,
                quality_preset: StreamQualityPreset::Auto,
                max_height_px: None,
                rgba_fallback: false,
                cursor_capture: false,
            });
        let bound_slot = self.upsert_bound_target_slot(session_id, &meta.target_id);
        let ticket = self.tickets.issue_for_slot(&host_key, 0, bound_slot);
        let targets_raw = client.cached_targets();
        Ok(build_endpoint_view(
            port,
            ticket,
            host_key,
            &client,
            targets_raw,
            &meta,
        ))
    }

    /// 切换多显示器目标（保持当前编解码模式——H.264/HEVC 或已降级的 RGBA——并恢复画质/原彩/光标模式）。
    pub async fn switch_target(&self, session_id: Uuid, target_id: &str, max_fps: u32) -> Result<(), KrpError> {
        let client = self.get_client(session_id)?;
        let fps = max_fps.clamp(15, 144);
        let (use_rgba, cur_cursor_capture) = self
            .active_meta
            .lock()
            .get(&session_id)
            .map(|m| (m.rgba_fallback, m.cursor_capture))
            .unwrap_or((false, false));
        let codecs = if use_rgba {
            Vec::new()
        } else {
            default_desktop_codecs()
        };
        client
            .subscribe_stream_with_codecs(target_id, fps, codecs)
            .await
            .map_err(KrpError::OperationFailed)?;
        let _ = client.set_cursor_capture(target_id, cur_cursor_capture).await;
        let _ = self.upsert_bound_target_slot(session_id, target_id);
        client.ensure_input_target_bound(Some(target_id));
        let reapply = {
            let mut map = self.active_meta.lock();
            if let Some(m) = map.get_mut(&session_id) {
                m.target_id = target_id.to_string();
                m.target_fps = fps;
                Some((m.quality_preset, m.max_height_px, m.prefer_yuv444))
            } else {
                None
            }
        };
        if let Some((preset, max_height_px, prefer_yuv444)) = reapply
            && (preset != StreamQualityPreset::Auto || max_height_px.is_some() || prefer_yuv444)
        {
            let _ = client
                .set_stream_quality_full(
                    target_id,
                    preset,
                    Some(fps),
                    max_height_px,
                    None,
                    None,
                    Some(prefer_yuv444),
                )
                .await;
        }
        Ok(())
    }

    /// 当浏览器 WebCodecs H.264 硬解不可用或连续崩溃时，降级重新订阅未压缩 RGBA 帧流（§8.4 兜底）。
    pub async fn subscribe_rgba_fallback(&self, session_id: Uuid) -> Result<(), KrpError> {
        let client = self.get_client(session_id)?;
        let (target_id, fps) = {
            let mut map = self.active_meta.lock();
            if let Some(m) = map.get_mut(&session_id) {
                m.rgba_fallback = true;
                (m.target_id.clone(), m.target_fps.clamp(15, 60))
            } else {
                (DEFAULT_DESKTOP_TARGET_ID.into(), 30)
            }
        };
        client
            .subscribe_stream_with_codecs(&target_id, fps, Vec::new())
            .await
            .map_err(KrpError::OperationFailed)?;
        let _ = client.request_keyframe();
        Ok(())
    }

    /// 主动向远端请求一个最新 IDR 关键帧（切回隐藏标签或解码器恢复时使用）。
    pub fn request_keyframe(&self, session_id: Uuid) -> Result<(), KrpError> {
        let client = self.get_client(session_id)?;
        client.request_keyframe().map_err(KrpError::OperationFailed)
    }

    /// 切换被控端视频是否合入远端 OS 光标（`false` = 本地跟随零延迟光标；`true` = 远端画面内嵌光标）。
    pub async fn set_cursor_capture(
        &self,
        session_id: Uuid,
        capture_cursor: bool,
    ) -> Result<(), KrpError> {
        let client = self.get_client(session_id)?;
        let target_id = self.active_target_id(session_id);
        client
            .set_cursor_capture(&target_id, capture_cursor)
            .await
            .map_err(KrpError::OperationFailed)?;
        if let Some(m) = self.active_meta.lock().get_mut(&session_id) {
            m.cursor_capture = capture_cursor;
        }
        Ok(())
    }

    /// IPC 兜底：当本地 `frame_ws` 尚未就绪或重连中时，直发绝对/相对鼠标事件到远端被控主机。
    pub fn send_pointer(
        &self,
        session_id: Uuid,
        relative: bool,
        buttons: u8,
        x_or_dx: i32,
        y_or_dy: i32,
    ) -> Result<(), KrpError> {
        let client = self.get_client(session_id)?;
        let target_id = self.active_target_id(session_id);
        client.ensure_input_target_bound(Some(&target_id));
        client
            .send_pointer_mouse(relative, buttons, x_or_dx, y_or_dy)
            .map_err(KrpError::OperationFailed)
    }

    /// IPC 兜底：直发 USB HID 键盘事件（含修饰键掩码与 Caps/Num 锁同步标志）。
    pub fn send_hid_key(
        &self,
        session_id: Uuid,
        usb_hid_usage: u16,
        pressed: bool,
        modifiers: u8,
        lock_flags: u8,
    ) -> Result<(), KrpError> {
        let client = self.get_client(session_id)?;
        let target_id = self.active_target_id(session_id);
        client.ensure_input_target_bound(Some(&target_id));
        client
            .send_hid_key_with_locks(usb_hid_usage, pressed, modifiers, lock_flags)
            .map_err(KrpError::OperationFailed)
    }

    /// IPC 兜底：直发鼠标滚轮事件。
    pub fn send_wheel(
        &self,
        session_id: Uuid,
        line_units: bool,
        dx: f32,
        dy: f32,
    ) -> Result<(), KrpError> {
        let client = self.get_client(session_id)?;
        let target_id = self.active_target_id(session_id);
        client.ensure_input_target_bound(Some(&target_id));
        client
            .send_wheel_scroll(line_units, dx, dy)
            .map_err(KrpError::OperationFailed)
    }

    /// IPC 兜底：直发 Unicode 文本提交（中文/CJK IME 上屏）。
    pub fn send_text_commit(&self, session_id: Uuid, text: &str) -> Result<(), KrpError> {
        let client = self.get_client(session_id)?;
        let target_id = self.active_target_id(session_id);
        client.ensure_input_target_bound(Some(&target_id));
        client
            .send_text_commit(text)
            .map_err(KrpError::OperationFailed)
    }

    /// IPC 兜底：强制释放远端所有卡住的修饰键、按键与鼠标键。
    pub fn release_all_inputs(&self, session_id: Uuid) -> Result<(), KrpError> {
        let client = self.get_client(session_id)?;
        client
            .send_input_now(&KrpInputPacket::ReleaseAll)
            .map_err(KrpError::OperationFailed)
    }

    /// 查询实时输入回执（ACK / 权限拒绝 / 保护暂停）与光标状态，供前端秒级诊断提示。
    pub fn get_input_diagnostics(
        &self,
        session_id: Uuid,
    ) -> Result<KrpInputDiagnosticsView, KrpError> {
        let client = self.get_client(session_id)?;
        let (target_id, cursor_capture) = self
            .active_meta
            .lock()
            .get(&session_id)
            .map(|m| (m.target_id.clone(), m.cursor_capture))
            .unwrap_or_else(|| (DEFAULT_DESKTOP_TARGET_ID.into(), false));
        let cursor = client.latest_cursor_shape();
        let (ack_gen, ack_seq, ack_status) = match client.latest_input_ack() {
            Some((gen_id, pkt)) => {
                let status_str = match pkt.status {
                    InputAckStatus::Acked => "acked",
                    InputAckStatus::RejectedPaused => "rejected_paused",
                    InputAckStatus::RejectedPermission => "rejected_permission",
                    InputAckStatus::Unsupported => "unsupported",
                };
                (gen_id, pkt.action_seq, status_str.to_string())
            }
            None => (0, 0, "none".to_string()),
        };
        Ok(KrpInputDiagnosticsView {
            connected: client.is_connected(),
            udp_active: client.is_udp_active(),
            target_id,
            cursor_capture,
            cursor_shape: cursor.shape as u8,
            cursor_visible: cursor.visible,
            last_input_ack_gen: ack_gen,
            last_input_ack_seq: ack_seq,
            last_input_ack_status: ack_status,
        })
    }

    /// 主动向远端拉取最新显示器/虚拟屏目标列表。
    pub async fn refresh_targets(&self, session_id: Uuid) -> Result<Vec<KrpTargetView>, KrpError> {
        let client = self.get_client(session_id)?;
        let raw = client
            .refresh_targets()
            .await
            .map_err(KrpError::OperationFailed)?;
        Ok(map_target_views(raw))
    }

    /// 查询被控端指定显示器支持的全部 OS 分辨率与系统 DPI 缩放选项。
    pub async fn list_display_modes(
        &self,
        session_id: Uuid,
        target_id: Option<&str>,
    ) -> Result<KrpDisplayModesView, KrpError> {
        let client = self.get_client(session_id)?;
        let tid = target_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| self.active_target_id(session_id));
        let snap = client
            .list_display_modes(&tid)
            .await
            .map_err(KrpError::OperationFailed)?;
        Ok(KrpDisplayModesView {
            target_id: tid,
            current_width: snap.current.0,
            current_height: snap.current.1,
            original_width: snap.original.0,
            original_height: snap.original.1,
            modes: snap
                .modes
                .into_iter()
                .map(|m| KrpDisplayModeOptionView {
                    width: m.width,
                    height: m.height,
                    is_native: m.is_native,
                    has_hi_dpi: m.has_hi_dpi,
                    has_lo_dpi: m.has_lo_dpi,
                })
                .collect(),
            current_hi_dpi: snap.current_hi_dpi,
            supports_hi_dpi: snap.supports_hi_dpi,
            current_scale_percent: snap.current_scale_percent,
            recommended_scale_percent: snap.recommended_scale_percent,
            scale_options: snap.scale_options,
        })
    }

    /// 切换被控端显示器分辨率与系统 DPI 缩放（`width == 0 && height == 0` 还原原始分辨率；
    /// `permanent == false` 时断开连接后被控端自动恢复原分辨率）。
    #[allow(clippy::too_many_arguments)]
    pub async fn set_display_resolution(
        &self,
        session_id: Uuid,
        target_id: Option<&str>,
        width: u32,
        height: u32,
        hi_dpi: Option<bool>,
        permanent: bool,
        scale_percent: Option<u32>,
    ) -> Result<String, KrpError> {
        let client = self.get_client(session_id)?;
        let tid = target_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| self.active_target_id(session_id));
        let detail = client
            .set_display_resolution_with_options(
                &tid,
                width,
                height,
                hi_dpi,
                permanent,
                scale_percent,
            )
            .await
            .map_err(KrpError::OperationFailed)?;
        let _ = client.request_keyframe();
        Ok(detail)
    }

    /// 在被控端动态创建一块虚拟显示器（Windows 自动通过 MttVDD/IDD 驱动热插拔，macOS 原生 CGVirtualDisplay，
    /// Linux X11 通过 xrandr），用于无物理显示器场景彻底消除黑屏/白屏或任意比例自适应。
    #[allow(clippy::too_many_arguments)]
    pub async fn create_virtual_display(
        &self,
        session_id: Uuid,
        width: u32,
        height: u32,
        refresh_rate: u32,
        hi_dpi: bool,
        name: Option<String>,
        scale_percent: Option<u32>,
    ) -> Result<Vec<KrpTargetView>, KrpError> {
        let client = self.get_client(session_id)?;
        let w = width.clamp(800, 7680);
        let h = height.clamp(600, 4320);
        let hz = refresh_rate.clamp(30, 144);
        let raw = client
            .create_virtual_display_with_scale(w, h, hz, hi_dpi, name, scale_percent)
            .await
            .map_err(KrpError::OperationFailed)?;
        Ok(map_target_views(raw))
    }

    /// 移除被控端指定的虚拟显示器；若当前正观看该虚拟屏，自动安全切回剩余首个显示器。
    pub async fn remove_virtual_display(
        &self,
        session_id: Uuid,
        target_id: &str,
    ) -> Result<Vec<KrpTargetView>, KrpError> {
        let client = self.get_client(session_id)?;
        let was_active = self.active_target_id(session_id) == target_id;
        let raw = client
            .remove_virtual_display(target_id)
            .await
            .map_err(KrpError::OperationFailed)?;
        let views = map_target_views(raw);
        if was_active && let Some(first) = views.first() {
            let fps = self
                .active_meta
                .lock()
                .get(&session_id)
                .map(|m| m.target_fps)
                .unwrap_or(60);
            let _ = self.switch_target(session_id, &first.id, fps).await;
        }
        Ok(views)
    }

    fn active_target_id(&self, session_id: Uuid) -> String {
        self.active_meta
            .lock()
            .get(&session_id)
            .map(|m| m.target_id.clone())
            .unwrap_or_else(|| DEFAULT_DESKTOP_TARGET_ID.into())
    }

    /// 动态调整画质预设、帧率与 YUV 4:4:4 原彩模式（不中断会话）。
    pub async fn set_quality(
        &self,
        session_id: Uuid,
        preset: &str,
        max_fps: Option<u32>,
        max_height_px: Option<u32>,
        yuv444: Option<bool>,
    ) -> Result<(), KrpError> {
        let client = self.get_client(session_id)?;
        let target_id = self.active_target_id(session_id);
        let (parsed, inferred_height) = match preset.trim().to_ascii_lowercase().as_str() {
            "original" | "lossless" => (StreamQualityPreset::Original, None),
            "4k" | "2160p" => (StreamQualityPreset::Ultra, Some(2160)),
            "3k" | "1800p" => (StreamQualityPreset::Ultra, Some(1800)),
            "ultra" | "2k" | "1440p" => (StreamQualityPreset::Ultra, Some(1440)),
            "1.5k" | "1260p" => (StreamQualityPreset::Balanced, Some(1260)),
            "balanced" | "1080p" => (StreamQualityPreset::Balanced, Some(1080)),
            "smooth" | "720p" => (StreamQualityPreset::Smooth, Some(720)),
            "low" => (StreamQualityPreset::Low, Some(720)),
            _ => (StreamQualityPreset::Auto, None),
        };
        let clamped_fps = max_fps.map(|f| f.clamp(15, 144));
        let eff_height = max_height_px.or(inferred_height);
        client
            .set_stream_quality_full(&target_id, parsed, clamped_fps, eff_height, None, None, yuv444)
            .await
            .map_err(KrpError::OperationFailed)?;
        if let Some(m) = self.active_meta.lock().get_mut(&session_id) {
            m.quality_preset = parsed;
            m.max_height_px = eff_height;
            if let Some(f) = clamped_fps {
                m.target_fps = f;
            }
            if let Some(y) = yuv444 {
                m.prefer_yuv444 = y;
            }
        }
        Ok(())
    }

    /// 发送远端系统组合键（如 `ctrl_alt_del` / `win_l` / `win_r` / `ctrl_shift_esc`）。
    pub async fn send_key_combo(&self, session_id: Uuid, combo: &str) -> Result<String, KrpError> {
        let client = self.get_client(session_id)?;
        let target_id = self.active_target_id(session_id);
        client
            .send_key_combo(&target_id, combo)
            .await
            .map_err(KrpError::OperationFailed)
    }

    /// 提交 5 分钟动态安全码（不断连提交，§8.4）。
    pub async fn submit_dynamic_auth_code(
        &self,
        attempt_id: Option<&str>,
        host_id: Option<&str>,
        code: &str,
        trust_device: Option<bool>,
    ) -> Result<(), KrpError> {
        submit_pending_auth(attempt_id, host_id, code, trust_device)
            .await
            .map_err(KrpError::OperationFailed)
    }

    pub fn cancel_dynamic_auth_code(&self, attempt_id: Option<&str>, host_id: Option<&str>) -> bool {
        cancel_pending_auth(attempt_id, host_id)
    }

    /// 将本地原生剪贴板（文本或 PNG 图片）推送到远端主机，带规范化哈希防回环与异步阻塞池隔离。
    /// 返回 `Ok(true)` 表示有新内容已实际发送，`Ok(false)` 表示内容未变化被去重跳过。
    pub async fn push_local_clipboard(&self, session_id: Uuid) -> Result<bool, KrpError> {
        let client = self.get_client(session_id)?;
        let target_id = self.active_target_id(session_id);

        enum LocalClipPayload {
            Empty,
            Text { text: String, digest: [u8; 32] },
            Image { png_b64: String, digest: [u8; 32] },
        }

        let payload = tokio::task::spawn_blocking(|| -> Result<LocalClipPayload, KrpError> {
            let _os_guard = os_clipboard_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut cb = arboard::Clipboard::new().map_err(|e| KrpError::Clipboard(e.to_string()))?;
            if let Ok(text) = cb.get_text()
                && !text.is_empty()
            {
                let digest = ClipboardLoopGuard::hash_text(&text);
                return Ok(LocalClipPayload::Text { text, digest });
            }
            if let Ok(img) = cb.get_image()
                && img.width > 0
                && img.height > 0
                && img.width <= MAX_CLIPBOARD_IMG_DIM
                && img.height <= MAX_CLIPBOARD_IMG_DIM
            {
                let expected = img
                    .width
                    .checked_mul(img.height)
                    .and_then(|n| n.checked_mul(4))
                    .unwrap_or(usize::MAX);
                if expected <= MAX_CLIPBOARD_IMG_BYTES && img.bytes.len() == expected {
                    let digest = ClipboardLoopGuard::hash_rgba(
                        img.width as u32,
                        img.height as u32,
                        &img.bytes,
                    );
                    let mut png_buf = Vec::new();
                    let encoded_ok = {
                        let mut enc = png::Encoder::new(
                            &mut png_buf,
                            img.width as u32,
                            img.height as u32,
                        );
                        enc.set_color(png::ColorType::Rgba);
                        enc.set_depth(png::BitDepth::Eight);
                        enc.write_header()
                            .and_then(|mut w| w.write_image_data(&img.bytes))
                            .is_ok()
                    };
                    if encoded_ok && !png_buf.is_empty() {
                        let png_b64 = base64::engine::general_purpose::STANDARD.encode(&png_buf);
                        return Ok(LocalClipPayload::Image { png_b64, digest });
                    }
                }
            }
            Ok(LocalClipPayload::Empty)
        })
        .await
        .map_err(|e| KrpError::Clipboard(e.to_string()))??;

        match payload {
            LocalClipPayload::Empty => Ok(false),
            LocalClipPayload::Text { text, digest } => {
                let is_new = self
                    .clip_guards
                    .lock()
                    .entry(session_id)
                    .or_default()
                    .is_new_digest(digest);
                if !is_new {
                    return Ok(false);
                }
                client
                    .set_clipboard(&target_id, &text)
                    .await
                    .map_err(KrpError::OperationFailed)?;
                self.clip_guards
                    .lock()
                    .entry(session_id)
                    .or_default()
                    .commit_digest(digest);
                Ok(true)
            }
            LocalClipPayload::Image { png_b64, digest } => {
                let is_new = self
                    .clip_guards
                    .lock()
                    .entry(session_id)
                    .or_default()
                    .is_new_digest(digest);
                if !is_new {
                    return Ok(false);
                }
                client
                    .set_clipboard_image(&target_id, &png_b64)
                    .await
                    .map_err(KrpError::OperationFailed)?;
                self.clip_guards
                    .lock()
                    .entry(session_id)
                    .or_default()
                    .commit_digest(digest);
                Ok(true)
            }
        }
    }

    pub fn disconnect(&self, session_id: Uuid) {
        self.active_meta.lock().remove(&session_id);
        self.bound_targets.lock().remove(&session_id);
        self.clip_guards.lock().remove(&session_id);
        let key = session_id.to_string();
        let removed = self.clients.lock().ok().and_then(|mut map| map.remove(&key));
        if let Some(c) = removed {
            c.disconnect();
        }
    }

    pub fn disconnect_all(&self) {
        self.active_meta.lock().clear();
        self.bound_targets.lock().clear();
        self.clip_guards.lock().clear();
        let drained: Vec<_> = self
            .clients
            .lock()
            .ok()
            .map(|mut map| map.drain().map(|(_, c)| c).collect())
            .unwrap_or_default();
        for c in drained {
            c.disconnect();
        }
    }

    fn get_client(&self, session_id: Uuid) -> Result<Arc<KrpRemoteClient>, KrpError> {
        let key = session_id.to_string();
        let guard = self
            .clients
            .lock()
            .map_err(|_| KrpError::OperationFailed("内部锁异常".into()))?;
        guard
            .get(&key)
            .cloned()
            .ok_or(KrpError::SessionNotFound(session_id))
    }
}

const MAX_CLIPBOARD_IMG_DIM: usize = 8192;
const MAX_CLIPBOARD_IMG_BYTES: usize = 64 * 1024 * 1024;

fn decode_png_to_rgba_bounded(png_bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    decoder.set_transformations(
        png::Transformations::STRIP_16
            | png::Transformations::EXPAND
            | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info().ok()?;
    let hdr = reader.info();
    let width = hdr.width as usize;
    let height = hdr.height as usize;
    if width == 0
        || height == 0
        || width > MAX_CLIPBOARD_IMG_DIM
        || height > MAX_CLIPBOARD_IMG_DIM
    {
        return None;
    }
    let expected_rgba = width.checked_mul(height)?.checked_mul(4)?;
    if expected_rgba > MAX_CLIPBOARD_IMG_BYTES {
        return None;
    }
    let out_size = reader.output_buffer_size();
    if out_size == 0 || out_size > MAX_CLIPBOARD_IMG_BYTES {
        return None;
    }
    let mut raw = vec![0u8; out_size];
    let info = reader.next_frame(&mut raw).ok()?;
    raw.truncate(info.buffer_size());
    let pixels = (info.width as usize).checked_mul(info.height as usize)?;
    let rgba = match info.color_type {
        png::ColorType::Rgba => raw,
        png::ColorType::Rgb => {
            if raw.len() != pixels.checked_mul(3)? {
                return None;
            }
            let mut out = Vec::with_capacity(pixels * 4);
            for chunk in raw.as_chunks::<3>().0 {
                out.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            if raw.len() != pixels.checked_mul(2)? {
                return None;
            }
            let mut out = Vec::with_capacity(pixels * 4);
            for chunk in raw.as_chunks::<2>().0 {
                out.extend_from_slice(&[chunk[0], chunk[0], chunk[0], chunk[1]]);
            }
            out
        }
        png::ColorType::Grayscale => {
            if raw.len() != pixels {
                return None;
            }
            let mut out = Vec::with_capacity(pixels * 4);
            for &g in &raw {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        _ => return None,
    };
    if rgba.len() != expected_rgba {
        return None;
    }
    Some((info.width, info.height, rgba))
}

fn apply_remote_clipboard_to_os(
    session_id: Uuid,
    guards: &Arc<Mutex<HashMap<Uuid, ClipboardLoopGuard>>>,
    bundle: &ClipboardBundle,
) {
    if !bundle.text.is_empty() {
        let digest = ClipboardLoopGuard::hash_text(&bundle.text);
        let is_new = guards
            .lock()
            .entry(session_id)
            .or_default()
            .is_new_digest(digest);
        if is_new {
            let _os_guard = os_clipboard_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Ok(mut cb) = arboard::Clipboard::new()
                && cb.set_text(bundle.text.clone()).is_ok()
            {
                guards
                    .lock()
                    .entry(session_id)
                    .or_default()
                    .commit_digest(digest);
            }
        }
        return;
    }

    if let Some(b64) = bundle.image_png_base64.as_deref().filter(|s| !s.is_empty())
        && let Ok(png_bytes) = base64::engine::general_purpose::STANDARD.decode(b64)
        && let Some((width, height, rgba)) = decode_png_to_rgba_bounded(&png_bytes)
    {
        let digest = ClipboardLoopGuard::hash_rgba(width, height, &rgba);
        let is_new = guards
            .lock()
            .entry(session_id)
            .or_default()
            .is_new_digest(digest);
        if is_new {
            let _os_guard = os_clipboard_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Ok(mut cb) = arboard::Clipboard::new()
                && cb
                    .set_image(arboard::ImageData {
                        width: width as usize,
                        height: height as usize,
                        bytes: std::borrow::Cow::Owned(rgba),
                    })
                    .is_ok()
            {
                guards
                    .lock()
                    .entry(session_id)
                    .or_default()
                    .commit_digest(digest);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloud_feature_is_strictly_disabled_and_default_port_is_17582() {
        assert!(is_cloud_disabled(), "cloud feature MUST be disabled in DeskHub");
        assert_eq!(DEFAULT_KRP_PORT, 17582);
        assert_eq!(KUKU_LAN_DISCOVERY_PORT, 17588);

        let items = vec![KrpRelayShareItem {
            name: "家庭自建中继".into(),
            ws_url: "wss://relay.example.local:17582/ws".into(),
            access_token: Some("secret-access-token-123".into()),
            server_pubkey_hex: None,
            connection_mode: "auto".into(),
        }];
        let plain_code = encode_relay_share_code(&items, None).unwrap();
        assert!(plain_code.starts_with("kuku-relay://v1/"));
        let decoded = decode_relay_share_code(&plain_code, None).unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].name, "家庭自建中继");

        let enc_code = encode_relay_share_code(&items, Some("Pass#2026")).unwrap();
        assert!(enc_code.starts_with("kuku-relay://enc1/"));
        let decoded_enc = decode_relay_share_code(&enc_code, Some("Pass#2026")).unwrap();
        assert_eq!(decoded_enc[0].access_token.as_deref(), Some("secret-access-token-123"));
    }

    #[test]
    fn nine_digit_peer_code_and_direct_addr_normalization() {
        assert_eq!(extract_pure_nine_digit_peer_code("123 456 789").as_deref(), Some("123456789"));
        assert_eq!(extract_pure_nine_digit_peer_code("123456789:17582").as_deref(), Some("123456789"));
        assert_eq!(extract_pure_nine_digit_peer_code("192.168.1.50:17582"), None);

        // 纯 9 位码不得被拼成局域网直连地址
        assert_eq!(normalize_direct_krp_addr("123456789", DEFAULT_KRP_PORT), None);
        assert_eq!(normalize_direct_krp_addr("123 456 789", DEFAULT_KRP_PORT), None);
        assert_eq!(
            normalize_direct_krp_addr("192.168.1.50", DEFAULT_KRP_PORT).as_deref(),
            Some("192.168.1.50:17582")
        );
        assert_eq!(
            normalize_direct_krp_addr("192.168.1.50:19000", DEFAULT_KRP_PORT).as_deref(),
            Some("192.168.1.50:19000")
        );
        assert_eq!(
            normalize_direct_krp_addr("fd7a:115c::1", DEFAULT_KRP_PORT).as_deref(),
            Some("[fd7a:115c::1]:17582")
        );
        assert_eq!(
            normalize_direct_krp_addr("192.168.1.50:0", DEFAULT_KRP_PORT).as_deref(),
            Some("192.168.1.50:17582")
        );
        assert_eq!(
            normalize_direct_krp_addr("192.168.1.50:", DEFAULT_KRP_PORT).as_deref(),
            Some("192.168.1.50:17582")
        );
    }

    #[test]
    fn host_key_changed_error_parses_cleanly() {
        let err = "HOST_IDENTITY_MISMATCH: 设备 [win-box] 公钥异常变更 [HOST_KEY_CHANGED host=win-box old=AAAA-BBBB-CCCC new=1111-2222-3333]";
        let parsed = parse_host_key_changed_error(err).expect("should parse HOST_KEY_CHANGED");
        assert_eq!(parsed.host_id, "win-box");
        assert_eq!(parsed.old_fingerprint, "AAAA-BBBB-CCCC");
        assert_eq!(parsed.new_fingerprint, "1111-2222-3333");
    }

    #[test]
    fn clipboard_loop_guard_prevents_echo_and_data_dir_is_isolated() {
        let mut guard = ClipboardLoopGuard::default();
        assert!(guard.should_apply_remote(b"hello world"));
        assert!(!guard.should_push_local(b"hello world"));
        assert!(!guard.should_apply_remote(b"hello world"));
        assert!(guard.should_push_local(b"new local text"));
        // A -> B -> A 再次复制原内容必须允许同步（不可被双哈希误杀）
        assert!(guard.should_push_local(b"hello world"));
        assert!(!guard.should_apply_remote(b"hello world"));

        // 受损或伪造超大 PNG 必须安全拒绝而非 OOM
        assert!(decode_png_to_rgba_bounded(b"not a png").is_none());
        // 构造一个宽 20000 高 20000 的 IHDR PNG 头校验维度上限
        let mut fake_huge = vec![137, 80, 78, 71, 13, 10, 26, 10];
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&20000u32.to_be_bytes());
        ihdr.extend_from_slice(&20000u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        fake_huge.extend_from_slice(&(ihdr.len() as u32).to_be_bytes());
        fake_huge.extend_from_slice(b"IHDR");
        fake_huge.extend_from_slice(&ihdr);
        fake_huge.extend_from_slice(&[0u8; 4]);
        assert!(decode_png_to_rgba_bounded(&fake_huge).is_none());

        let dir = std::env::temp_dir().join(format!("deskhub-krp-dir-{}", Uuid::new_v4()));
        let dev_id = init_krp_data_dir(&dir).unwrap();
        assert!(!dev_id.is_empty());
        assert!(dir.join("kuku").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn krp_input_wire_packets_match_frontend_codec() {
        use kuku_proto::{KrpInputPacket, OP_VIDEO_ACK, VideoFrameAck};

        // 1. OP_INPUT_POINTER_MOUSE (0x06)
        let mut ptr_bytes = vec![0x06, 0, 0x01];
        ptr_bytes.extend_from_slice(&32_768_i32.to_le_bytes());
        ptr_bytes.extend_from_slice(&16_384_i32.to_le_bytes());
        assert_eq!(
            KrpInputPacket::decode(&ptr_bytes).unwrap(),
            KrpInputPacket::PointerMouse {
                relative: false,
                buttons: 0x01,
                x_or_dx: 32_768,
                y_or_dy: 16_384,
            }
        );

        // 2. OP_INPUT_HID_KEY (0x02)
        let mut key_6b = vec![0x02];
        key_6b.extend_from_slice(&0x0004_u16.to_le_bytes());
        key_6b.push(1);
        key_6b.push(0x02);
        key_6b.push(0x01);
        assert_eq!(
            KrpInputPacket::decode(&key_6b).unwrap(),
            KrpInputPacket::HidKey {
                usb_hid_usage: 0x0004,
                pressed: true,
                modifiers: 0x02,
                lock_flags: 0x01,
            }
        );

        // 3. OP_INPUT_WHEEL_SCROLL (0x07)
        let mut wheel_bytes = vec![0x07, 0];
        wheel_bytes.extend_from_slice(&0.0_f32.to_le_bytes());
        wheel_bytes.extend_from_slice(&(-120.0_f32).to_le_bytes());
        assert_eq!(
            KrpInputPacket::decode(&wheel_bytes).unwrap(),
            KrpInputPacket::WheelScroll {
                line_units: false,
                dx: 0.0,
                dy: -120.0,
                phase_flags: 0,
            }
        );

        // 4. OP_VIDEO_ACK (0x11): 8B compact keyframe request & normal frame ack
        let mut ack_kf = [0u8; 8];
        ack_kf[0] = OP_VIDEO_ACK;
        ack_kf[1..5].copy_from_slice(&42_u32.to_le_bytes());
        ack_kf[5] = 0x01; // VIDEO_ACK_FLAG_REQUEST_KEYFRAME
        ack_kf[6..8].copy_from_slice(&5_u16.to_le_bytes());
        let decoded_ack = VideoFrameAck::decode(&ack_kf).unwrap();
        assert_eq!(decoded_ack.acked_seq, 42);
        assert!(decoded_ack.requests_keyframe());
        assert_eq!(decoded_ack.render_delay_ms, 5);

        // 5. OP_INPUT_TEXT_COMMIT (0x04) & OP_INPUT_RELEASE_ALL (0x0A)
        let text = "你好DeskHub";
        let mut text_bytes = vec![0x04];
        text_bytes.extend_from_slice(&(text.len() as u16).to_le_bytes());
        text_bytes.extend_from_slice(text.as_bytes());
        assert_eq!(
            KrpInputPacket::decode(&text_bytes).unwrap(),
            KrpInputPacket::TextCommit(text.to_string())
        );
        assert_eq!(KrpInputPacket::decode(&[0x0A]).unwrap(), KrpInputPacket::ReleaseAll);
    }

    #[tokio::test]
    async fn e2e_lan_direct_frame_ws_delivers_all_mouse_keyboard_and_cursor_sync() {
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicU32, Ordering};
        use kuku_proto::{
            CursorShapeKind, CursorShapeSync, KrpInputPacket, RemoteAppEntry,
            RemoteNodeKind, RemoteTargetSummary, TargetCapabilities,
        };
        use kuku_remote::{RemoteHostBackend, spawn_krp_host_server};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;

        struct MockDesktopHost {
            inputs: StdMutex<Vec<(String, KrpInputPacket)>>,
            cursor_capture: StdMutex<Vec<(String, bool)>>,
            cursor_shape: StdMutex<CursorShapeSync>,
            seq: AtomicU32,
        }
        impl MockDesktopHost {
            fn new() -> Self {
                Self {
                    inputs: StdMutex::new(Vec::new()),
                    cursor_capture: StdMutex::new(Vec::new()),
                    cursor_shape: StdMutex::new(CursorShapeSync {
                        shape: CursorShapeKind::EmbeddedInVideo,
                        visible: true,
                        hot_x: 0,
                        hot_y: 0,
                    }),
                    seq: AtomicU32::new(1),
                }
            }
        }
        impl RemoteHostBackend for MockDesktopHost {
            fn host_identity(&self) -> (String, String, String) {
                ("mock-lan-win".into(), "MockWinPC".into(), "windows".into())
            }
            fn requires_pin(&self) -> bool {
                true
            }
            fn verify_pin(&self, pin: Option<&str>) -> bool {
                pin == Some("654321")
            }
            fn verify_pin_channel_bound(&self, tid: &[u8; 32], proof: &str) -> Option<bool> {
                Some(kuku_remote::verify_exact_pin_channel_binding(tid, proof, "654321"))
            }
            fn staging_dir(&self) -> PathBuf {
                std::env::temp_dir()
            }
            fn list_targets(&self) -> Vec<RemoteTargetSummary> {
                vec![RemoteTargetSummary {
                    id: "display-0".into(),
                    name: "Display 1".into(),
                    status: "online".into(),
                    resolution: (1920, 1080),
                    refresh_rate: 60,
                    android_api: None,
                    capabilities: TargetCapabilities::for_desktop_host(
                        RemoteNodeKind::WindowsDesktop,
                        1,
                        60,
                    ),
                    battery_percent: None,
                }]
            }
            fn start_target(&self, _: &str) -> Result<(), String> { Ok(()) }
            fn stop_target(&self, _: &str) -> Result<(), String> { Ok(()) }
            fn clone_target(&self, _: &str, _: Option<&str>) -> Result<String, String> {
                Err("unsupported".into())
            }
            fn list_apps(&self, _: &str) -> Result<Vec<RemoteAppEntry>, String> { Ok(vec![]) }
            fn launch_app(&self, _: &str, _: &str, _: bool, _: Option<&str>) -> Result<String, String> {
                Ok("ok".into())
            }
            fn install_staged_package(&self, _: &str, _: &Path, _: bool) -> Result<(Option<String>, String), String> {
                Ok((None, "ok".into()))
            }
            fn latest_frame_seq(&self, _: &str) -> Option<u32> {
                Some(self.seq.load(Ordering::Relaxed))
            }
            fn latest_rgba_frame(&self, _: &str) -> Option<(u32, u32, u32, u16, Arc<Vec<u8>>)> {
                None
            }
            fn has_native_h264_ring(&self, _: &str) -> bool {
                true
            }
            fn latest_video_frame(
                &self,
                _: &str,
                after_seq: u32,
            ) -> Option<(VideoFrameCodec, u32, u32, u32, u16, bool, Arc<Vec<u8>>)> {
                let s = self.seq.load(Ordering::Relaxed);
                if after_seq >= s {
                    return None;
                }
                let annex_b = Arc::new(vec![
                    0, 0, 0, 1, 0x67, 0x42, 0xe0, 0x28,
                    0, 0, 0, 1, 0x68, 0xce, 0x38, 0x80,
                    0, 0, 0, 1, 0x65, 0x88, 0x01,
                ]);
                Some((VideoFrameCodec::H264AnnexB, 1920, 1080, s, 0, true, annex_b))
            }
            fn latest_cursor_shape(&self, _: &str) -> Option<CursorShapeSync> {
                self.cursor_shape.lock().ok().map(|g| *g)
            }
            fn set_cursor_capture(&self, target_id: &str, capture_cursor: bool) {
                if let Ok(mut g) = self.cursor_capture.lock() {
                    g.push((target_id.to_owned(), capture_cursor));
                }
            }
            fn dispatch_input(&self, target_id: &str, packet: KrpInputPacket) -> Result<(), String> {
                if let Ok(mut g) = self.inputs.lock() {
                    g.push((target_id.to_owned(), packet));
                }
                Ok(())
            }
        }

        fn mask_ws_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
            let mask = [0x37, 0xfa, 0x21, 0x3d];
            let mut out = Vec::with_capacity(14 + payload.len());
            out.push(0x80 | (opcode & 0x0f));
            if payload.len() < 126 {
                out.push(0x80 | (payload.len() as u8));
            } else {
                out.push(0x80 | 126);
                out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
            }
            out.extend_from_slice(&mask);
            for (i, b) in payload.iter().enumerate() {
                out.push(b ^ mask[i & 3]);
            }
            out
        }

        let host = Arc::new(MockDesktopHost::new());
        let (shut_tx, shut_rx) = tokio::sync::watch::channel(false);
        let server_port = spawn_krp_host_server("127.0.0.1:0", host.clone(), shut_rx)
            .expect("spawn mock KRP server");
        let server_addr = format!("127.0.0.1:{server_port}");

        let dir = std::env::temp_dir().join(format!("deskhub-krp-e2e-{}", Uuid::new_v4()));
        let mgr = KrpManager::new(&dir, |_| {}, |_, _| {}).expect("init KrpManager");
        let sid = Uuid::new_v4();
        let ep = mgr
            .connect(KrpConnectParams {
                session_id: sid,
                mode: KrpConnectionMode::LanDirect,
                direct_addr: Some(server_addr),
                peer_code: None,
                relay_ws_url: None,
                relay_access_key: None,
                relay_pubkey_hex: None,
                relay_connection_mode: None,
                password: Some("654321".into()),
                target_fps: Some(60),
                enable_audio: true,
                prefer_yuv444: false,
            })
            .await
            .expect("KrpManager::connect LanDirect");

        let ws_port: u16 = ep
            .ws_url
            .strip_prefix("ws://127.0.0.1:")
            .unwrap()
            .split('/')
            .next()
            .unwrap()
            .parse()
            .unwrap();

        let mut ws = TcpStream::connect(("127.0.0.1", ws_port))
            .await
            .expect("connect frame_ws");
        let req = format!(
            "GET /frame-ws HTTP/1.1\r\n\
             Host: 127.0.0.1:{ws_port}\r\n\
             Origin: http://tauri.localhost\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        ws.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        let mut b = [0u8; 1];
        while !resp.ends_with(b"\r\n\r\n") {
            ws.read_exact(&mut b).await.unwrap();
            resp.push(b[0]);
        }
        assert!(
            String::from_utf8_lossy(&resp).starts_with("HTTP/1.1 101"),
            "handshake failed: {}",
            String::from_utf8_lossy(&resp)
        );

        // Exact sequence KrpStageCanvas.tsx sends in ws.onopen
        let auth_json = format!(r#"{{"op":"auth","ticket":"{}"}}"#, ep.ticket);
        ws.write_all(&mask_ws_frame(0x1, auth_json.as_bytes())).await.unwrap();
        let video_ack = [0x11u8, 0, 0, 0, 0, 1, 0, 0];
        ws.write_all(&mask_ws_frame(0x2, &video_ack)).await.unwrap();

        // Hover + Left Down + Left Up + KeyA Down (6B with lockFlags) + KeyA Up + Wheel + TextCommit
        let mut hover = vec![0x06, 0, 0];
        hover.extend_from_slice(&32768_i32.to_le_bytes());
        hover.extend_from_slice(&16384_i32.to_le_bytes());
        let mut ldown = vec![0x06, 0, 1];
        ldown.extend_from_slice(&32768_i32.to_le_bytes());
        ldown.extend_from_slice(&16384_i32.to_le_bytes());
        let mut lup = vec![0x06, 0, 0];
        lup.extend_from_slice(&32768_i32.to_le_bytes());
        lup.extend_from_slice(&16384_i32.to_le_bytes());
        let key_down = vec![0x02, 0x04, 0x00, 1, 0, 0x05]; // KeyA down, caps_sync + num_sync
        let key_up = vec![0x02, 0x04, 0x00, 0, 0, 0x05];
        let mut wheel = vec![0x07, 0];
        wheel.extend_from_slice(&0.0_f32.to_le_bytes());
        wheel.extend_from_slice(&(-120.0_f32).to_le_bytes());
        let mut txt = vec![0x04];
        let hello = "测试".as_bytes();
        txt.extend_from_slice(&(hello.len() as u16).to_le_bytes());
        txt.extend_from_slice(hello);

        for pkt in [&hover, &ldown, &lup, &key_down, &key_up, &wheel, &txt] {
            ws.write_all(&mask_ws_frame(0x2, pkt)).await.unwrap();
        }
        ws.flush().await.unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let count = host.inputs.lock().unwrap().len();
            if count >= 6 {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let received = host.inputs.lock().unwrap().clone();
        assert!(
            received.iter().any(|(_, p)| matches!(p, KrpInputPacket::PointerMouse { buttons: 1, .. })),
            "missing left mouse down"
        );
        assert!(
            received.iter().any(|(_, p)| matches!(p, KrpInputPacket::HidKey { usb_hid_usage: 0x04, pressed: true, .. })),
            "missing KeyA down"
        );
        assert!(
            received.iter().any(|(_, p)| matches!(p, KrpInputPacket::TextCommit(s) if s == "测试")),
            "missing TextCommit"
        );
        // 1. 验证建连自动下发 set_cursor_capture(false)，防止远端遗留 video cursor 隐藏本地光标
        {
            let cap_calls = host.cursor_capture.lock().unwrap();
            assert!(
                cap_calls.iter().any(|(tid, cap)| tid == "display-0" && !cap),
                "expected set_cursor_capture(display-0, false) on connect, got {:?}",
                *cap_calls
            );
        }
        // 2. 验证运行时动态切换远端光标合入
        mgr.set_cursor_capture(sid, true).await.expect("enable cursor capture");
        {
            let cap_calls = host.cursor_capture.lock().unwrap();
            assert_eq!(cap_calls.last(), Some(&("display-0".to_string(), true)));
        }
        // 3. 验证诊断回执返回 acked 且 bound_target 已同步绑定
        let diag = mgr.get_input_diagnostics(sid).expect("get_input_diagnostics");
        assert!(diag.connected);
        assert_eq!(diag.target_id, "display-0");
        assert!(diag.cursor_capture);
        assert_eq!(diag.last_input_ack_status, "acked");
        {
            let slot = mgr.bound_targets.lock().get(&sid).cloned().expect("bound_target slot");
            assert_eq!(slot.lock().unwrap().as_deref(), Some("display-0"));
        }

        // 4. 验证 IPC 兜底链路（无 frame_ws 时也可直发鼠标/键盘/滚轮/文本/释放全部按键）
        let before_ipc = host.inputs.lock().unwrap().len();
        mgr.send_pointer(sid, false, 0x02, 12345, 23456).expect("ipc send_pointer");
        mgr.send_hid_key(sid, 0x05, true, 0x01, 0).expect("ipc send_hid_key");
        mgr.send_wheel(sid, true, 0.0, -3.0).expect("ipc send_wheel");
        mgr.send_text_commit(sid, "IPC回退").expect("ipc send_text_commit");
        mgr.release_all_inputs(sid).expect("ipc release_all_inputs");

        let ipc_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            if host.inputs.lock().unwrap().len() >= before_ipc + 5 {
                break;
            }
            if tokio::time::Instant::now() >= ipc_deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let all_received = host.inputs.lock().unwrap().clone();
        assert!(
            all_received.iter().any(|(_, p)| matches!(
                p,
                KrpInputPacket::PointerMouse {
                    relative: false,
                    buttons: 0x02,
                    x_or_dx: 12345,
                    y_or_dy: 23456
                }
            )),
            "missing IPC fallback right-click"
        );
        assert!(
            all_received.iter().any(|(_, p)| matches!(
                p,
                KrpInputPacket::HidKey {
                    usb_hid_usage: 0x05,
                    pressed: true,
                    modifiers: 0x01,
                    ..
                }
            )),
            "missing IPC fallback HidKey"
        );
        assert!(
            all_received
                .iter()
                .any(|(_, p)| matches!(p, KrpInputPacket::TextCommit(s) if s == "IPC回退")),
            "missing IPC fallback TextCommit"
        );
        assert!(
            all_received
                .iter()
                .any(|(_, p)| matches!(p, KrpInputPacket::ReleaseAll)),
            "missing IPC fallback ReleaseAll"
        );

        mgr.disconnect(sid);
        let _ = shut_tx.send(true);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn e2e_lan_input_diagnostics_surfaces_rejected_permission_and_missing_hint() {
        use std::path::PathBuf;
        use kuku_proto::{
            KrpInputPacket, McpTargetCapabilities, RemoteAppEntry, RemoteNodeKind,
            RemoteTargetSummary, TargetCapabilities,
        };
        use kuku_remote::{RemoteHostBackend, spawn_krp_host_server};

        struct RestrictedDesktopHost;
        impl RemoteHostBackend for RestrictedDesktopHost {
            fn host_identity(&self) -> (String, String, String) {
                ("mock-view-only".into(), "ViewOnlyHost".into(), "macos".into())
            }
            fn requires_pin(&self) -> bool {
                true
            }
            fn verify_pin(&self, pin: Option<&str>) -> bool {
                pin == Some("654321")
            }
            fn verify_pin_channel_bound(&self, tid: &[u8; 32], proof: &str) -> Option<bool> {
                Some(kuku_remote::verify_exact_pin_channel_binding(tid, proof, "654321"))
            }
            fn check_controller_scope(
                &self,
                _controller_pubkey_hex: Option<&str>,
                scope: &str,
            ) -> Result<(), String> {
                if scope == "desktop_control" {
                    return Err("SCOPE_DENIED: view-only mode".into());
                }
                Ok(())
            }
            fn staging_dir(&self) -> PathBuf {
                std::env::temp_dir()
            }
            fn list_targets(&self) -> Vec<RemoteTargetSummary> {
                let mut caps = TargetCapabilities::for_desktop_host(
                    RemoteNodeKind::MacOsDesktop,
                    1,
                    60,
                );
                caps.mcp = Some(McpTargetCapabilities {
                    missing_permissions_hint: Some(
                        "macOS System Settings -> Privacy & Security: grant Accessibility permission".into(),
                    ),
                    ..Default::default()
                });
                vec![RemoteTargetSummary {
                    id: "display-0".into(),
                    name: "Built-in Retina".into(),
                    status: "online".into(),
                    resolution: (2560, 1600),
                    refresh_rate: 60,
                    android_api: None,
                    capabilities: caps,
                    battery_percent: None,
                }]
            }
            fn start_target(&self, _: &str) -> Result<(), String> { Ok(()) }
            fn stop_target(&self, _: &str) -> Result<(), String> { Ok(()) }
            fn clone_target(&self, _: &str, _: Option<&str>) -> Result<String, String> {
                Err("unsupported".into())
            }
            fn list_apps(&self, _: &str) -> Result<Vec<RemoteAppEntry>, String> { Ok(vec![]) }
            fn launch_app(&self, _: &str, _: &str, _: bool, _: Option<&str>) -> Result<String, String> {
                Ok("ok".into())
            }
            fn install_staged_package(&self, _: &str, _: &Path, _: bool) -> Result<(Option<String>, String), String> {
                Ok((None, "ok".into()))
            }
            fn latest_frame_seq(&self, _: &str) -> Option<u32> { Some(1) }
            fn latest_rgba_frame(&self, _: &str) -> Option<(u32, u32, u32, u16, Arc<Vec<u8>>)> { None }
            fn dispatch_input(&self, _: &str, _: KrpInputPacket) -> Result<(), String> { Ok(()) }
        }

        let host = Arc::new(RestrictedDesktopHost);
        let (shut_tx, shut_rx) = tokio::sync::watch::channel(false);
        let server_port = spawn_krp_host_server("127.0.0.1:0", host, shut_rx)
            .expect("spawn restricted mock KRP server");
        let dir = std::env::temp_dir().join(format!("deskhub-krp-perm-{}", Uuid::new_v4()));
        let mgr = KrpManager::new(&dir, |_| {}, |_, _| {}).expect("init KrpManager");
        let sid = Uuid::new_v4();
        let ep = mgr
            .connect(KrpConnectParams {
                session_id: sid,
                mode: KrpConnectionMode::LanDirect,
                direct_addr: Some(format!("127.0.0.1:{server_port}")),
                peer_code: None,
                relay_ws_url: None,
                relay_access_key: None,
                relay_pubkey_hex: None,
                relay_connection_mode: None,
                password: Some("654321".into()),
                target_fps: Some(60),
                enable_audio: false,
                prefer_yuv444: false,
            })
            .await
            .expect("connect view-only host");
        assert!(
            ep.missing_permissions_hint
                .as_deref()
                .is_some_and(|h| h.contains("Accessibility")),
            "expected missing_permissions_hint on endpoint, got {:?}",
            ep.missing_permissions_hint
        );

        mgr.send_pointer(sid, false, 0x01, 1000, 1000).expect("send pointer");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let status = loop {
            let diag = mgr.get_input_diagnostics(sid).expect("diag");
            if diag.last_input_ack_status == "rejected_permission"
                || tokio::time::Instant::now() >= deadline
            {
                break diag.last_input_ack_status;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        };
        assert_eq!(status, "rejected_permission");

        mgr.disconnect(sid);
        let _ = shut_tx.send(true);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn e2e_lan_display_modes_resolution_and_virtual_display() {
        use std::path::PathBuf;
        use kuku_proto::{
            AppliedDisplayResolution, DisplayModesSnapshot, DisplayResolutionOption,
            KrpInputPacket, RemoteAppEntry, RemoteNodeKind, RemoteTargetSummary,
            TargetCapabilities,
        };
        use kuku_remote::{RemoteHostBackend, spawn_krp_host_server};

        struct MockVirtualDisplay {
            id: String,
            name: String,
            width: u32,
            height: u32,
            refresh_rate: u32,
        }
        struct DisplayAwareHost {
            cur_res: StdMutex<(u32, u32)>,
            cur_scale: StdMutex<u32>,
            virtuals: StdMutex<Vec<MockVirtualDisplay>>,
        }
        impl DisplayAwareHost {
            fn new() -> Self {
                Self {
                    cur_res: StdMutex::new((1920, 1080)),
                    cur_scale: StdMutex::new(100),
                    virtuals: StdMutex::new(Vec::new()),
                }
            }
        }
        impl RemoteHostBackend for DisplayAwareHost {
            fn host_identity(&self) -> (String, String, String) {
                ("mock-vdd-win".into(), "WinHeadlessPC".into(), "windows".into())
            }
            fn requires_pin(&self) -> bool { true }
            fn verify_pin(&self, pin: Option<&str>) -> bool { pin == Some("654321") }
            fn verify_pin_channel_bound(&self, tid: &[u8; 32], proof: &str) -> Option<bool> {
                Some(kuku_remote::verify_exact_pin_channel_binding(tid, proof, "654321"))
            }
            fn staging_dir(&self) -> PathBuf { std::env::temp_dir() }
            fn list_targets(&self) -> Vec<RemoteTargetSummary> {
                let res = *self.cur_res.lock().unwrap();
                let mut primary_caps =
                    TargetCapabilities::for_desktop_host(RemoteNodeKind::WindowsDesktop, 1, 60);
                if let Some(ref mut d) = primary_caps.desktop {
                    d.supports_virtual_display = true;
                    d.virtual_display_ready = Some(true);
                }
                let mut out = vec![RemoteTargetSummary {
                    id: "display-0".into(),
                    name: "Primary".into(),
                    status: "online".into(),
                    resolution: res,
                    refresh_rate: 60,
                    android_api: None,
                    capabilities: primary_caps,
                    battery_percent: None,
                }];
                for vd in self.virtuals.lock().unwrap().iter() {
                    let mut vcaps = TargetCapabilities::for_desktop_host(
                        RemoteNodeKind::WindowsDesktop,
                        2,
                        vd.refresh_rate,
                    );
                    if let Some(ref mut d) = vcaps.desktop {
                        d.is_virtual = true;
                        d.supports_virtual_display = true;
                        d.virtual_display_ready = Some(true);
                    }
                    out.push(RemoteTargetSummary {
                        id: vd.id.clone(),
                        name: vd.name.clone(),
                        status: "online".into(),
                        resolution: (vd.width, vd.height),
                        refresh_rate: vd.refresh_rate,
                        android_api: None,
                        capabilities: vcaps,
                        battery_percent: None,
                    });
                }
                out
            }
            fn list_display_modes(&self, _target_id: &str) -> Result<DisplayModesSnapshot, String> {
                let cur = *self.cur_res.lock().unwrap();
                let scale = *self.cur_scale.lock().unwrap();
                Ok(DisplayModesSnapshot {
                    current: cur,
                    original: (1920, 1080),
                    modes: vec![
                        DisplayResolutionOption {
                            width: 1920,
                            height: 1080,
                            is_native: true,
                            has_hi_dpi: false,
                            has_lo_dpi: true,
                        },
                        DisplayResolutionOption {
                            width: 2560,
                            height: 1440,
                            is_native: false,
                            has_hi_dpi: true,
                            has_lo_dpi: true,
                        },
                    ],
                    current_hi_dpi: scale > 100,
                    supports_hi_dpi: true,
                    current_scale_percent: Some(scale),
                    recommended_scale_percent: Some(125),
                    scale_options: vec![100, 125, 150, 200],
                })
            }
            fn set_display_resolution_with_options(
                &self,
                _target_id: &str,
                width: u32,
                height: u32,
                hi_dpi: Option<bool>,
                _permanent: bool,
                scale_percent: Option<u32>,
            ) -> Result<AppliedDisplayResolution, String> {
                let next = if width == 0 && height == 0 {
                    (1920, 1080)
                } else {
                    (width, height)
                };
                *self.cur_res.lock().unwrap() = next;
                if let Some(s) = scale_percent {
                    *self.cur_scale.lock().unwrap() = s;
                }
                let eff_scale = *self.cur_scale.lock().unwrap();
                Ok(AppliedDisplayResolution {
                    logical: next,
                    pixel: next,
                    hi_dpi: hi_dpi.unwrap_or(eff_scale > 100),
                    scale_percent: Some(eff_scale),
                })
            }
            fn create_virtual_display_with_scale(
                &self,
                width: u32,
                height: u32,
                refresh_rate: u32,
                _hi_dpi: bool,
                name: Option<&str>,
                _scale_percent: Option<u32>,
            ) -> Result<String, String> {
                let mut g = self.virtuals.lock().unwrap();
                let id = format!("virtual-{}", g.len() + 1);
                g.push(MockVirtualDisplay {
                    id: id.clone(),
                    name: name.unwrap_or("KuKu Virtual Display").to_owned(),
                    width,
                    height,
                    refresh_rate,
                });
                Ok(id)
            }
            fn remove_virtual_display(&self, target_id: &str) -> Result<(), String> {
                let mut g = self.virtuals.lock().unwrap();
                g.retain(|vd| vd.id != target_id);
                Ok(())
            }
            fn start_target(&self, _: &str) -> Result<(), String> { Ok(()) }
            fn stop_target(&self, _: &str) -> Result<(), String> { Ok(()) }
            fn clone_target(&self, _: &str, _: Option<&str>) -> Result<String, String> {
                Err("unsupported".into())
            }
            fn list_apps(&self, _: &str) -> Result<Vec<RemoteAppEntry>, String> { Ok(vec![]) }
            fn launch_app(&self, _: &str, _: &str, _: bool, _: Option<&str>) -> Result<String, String> {
                Ok("ok".into())
            }
            fn install_staged_package(&self, _: &str, _: &Path, _: bool) -> Result<(Option<String>, String), String> {
                Ok((None, "ok".into()))
            }
            fn latest_frame_seq(&self, _: &str) -> Option<u32> { Some(1) }
            fn latest_rgba_frame(&self, _: &str) -> Option<(u32, u32, u32, u16, Arc<Vec<u8>>)> { None }
            fn dispatch_input(&self, _: &str, _: KrpInputPacket) -> Result<(), String> { Ok(()) }
        }

        let host = Arc::new(DisplayAwareHost::new());
        let (shut_tx, shut_rx) = tokio::sync::watch::channel(false);
        let server_port = spawn_krp_host_server("127.0.0.1:0", host, shut_rx)
            .expect("spawn display-aware mock server");
        let dir = std::env::temp_dir().join(format!("deskhub-krp-vdd-{}", Uuid::new_v4()));
        let mgr = KrpManager::new(&dir, |_| {}, |_, _| {}).expect("init KrpManager");
        let sid = Uuid::new_v4();
        let ep = mgr
            .connect(KrpConnectParams {
                session_id: sid,
                mode: KrpConnectionMode::LanDirect,
                direct_addr: Some(format!("127.0.0.1:{server_port}")),
                peer_code: None,
                relay_ws_url: None,
                relay_access_key: None,
                relay_pubkey_hex: None,
                relay_connection_mode: None,
                password: Some("654321".into()),
                target_fps: Some(60),
                enable_audio: false,
                prefer_yuv444: false,
            })
            .await
            .expect("connect display-aware host");
        assert!(ep.targets[0].supports_virtual_display);
        assert_eq!(ep.targets[0].virtual_display_ready, Some(true));

        // 1. 列出分辨率并切换至 2560x1440 @ 150%，再一键还原 0x0
        let modes = mgr.list_display_modes(sid, None).await.expect("list_display_modes");
        assert_eq!((modes.current_width, modes.current_height), (1920, 1080));
        assert_eq!(modes.scale_options, vec![100, 125, 150, 200]);

        mgr.set_display_resolution(sid, None, 2560, 1440, Some(true), false, Some(150))
            .await
            .expect("set_display_resolution");
        let after = mgr.list_display_modes(sid, None).await.expect("list after set");
        assert_eq!((after.current_width, after.current_height), (2560, 1440));
        assert_eq!(after.current_scale_percent, Some(150));

        mgr.set_display_resolution(sid, None, 0, 0, None, false, None)
            .await
            .expect("restore original resolution");
        let restored = mgr.list_display_modes(sid, None).await.expect("list after restore");
        assert_eq!((restored.current_width, restored.current_height), (1920, 1080));

        // 2. 创建虚拟显示器 -> 切换观看 -> 移除虚拟显示器并自动切回主屏
        let targets_with_vdd = mgr
            .create_virtual_display(sid, 2560, 1600, 60, true, Some("DeskHub-VScreen".into()), Some(125))
            .await
            .expect("create_virtual_display");
        let vdd = targets_with_vdd
            .iter()
            .find(|t| t.is_virtual)
            .expect("virtual display must appear in refreshed targets");
        assert_eq!((vdd.width, vdd.height), (2560, 1600));

        mgr.switch_target(sid, &vdd.id, 60).await.expect("switch to virtual display");
        assert_eq!(mgr.active_target_id(sid), vdd.id);

        let targets_after_rm = mgr
            .remove_virtual_display(sid, &vdd.id)
            .await
            .expect("remove_virtual_display");
        assert!(targets_after_rm.iter().all(|t| !t.is_virtual));
        assert_eq!(mgr.active_target_id(sid), "display-0");

        mgr.disconnect(sid);
        let _ = shut_tx.send(true);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
