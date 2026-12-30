pub mod ai_bridge;
pub mod catalog;
pub mod single_instance;

pub use ai_bridge::*;
pub use catalog::*;
pub use single_instance::*;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use chrono::Utc;
use deskhub_ai::{
    AgentEvent, ChatCompletionConfig, FileRollbackRecord, OpenAiLlmProvider, OpsAgentRuntime,
    PersistedOpsSession, SafetyMode, complete_chat, list_models, load_ops_skills, test_connection,
};
use deskhub_domain::{
    ConnectionProtocol, CredentialProfile, GatewayProfile, KrpKnownHost, OsType,
    RECONNECT_COOLDOWN_MS, ReconnectPolicy, RemoteSessionState, ResolutionMode, SelfHostedRelay,
    Server, ServerGroup, ServerSettings, SmartGroup, SshAuthType, SshKnownHost, VaultStatus,
    describe_rdp_disconnect_reason, suppress_auto_reconnect,
};
use deskhub_krp::{
    DEFAULT_KRP_PORT, KrpAuthPendingEvent, KrpConnectParams, KrpConnectionMode, KrpDiscoveredPeer,
    KrpDisplayModesView, KrpError, KrpFrameWsEndpoint, KrpHostKeyChangedNotice,
    KrpInputDiagnosticsView, KrpManager, KrpRelayProbeView, KrpRelayShareItem, KrpServerOptions,
    KrpTargetView, decode_relay_share_code, discover_lan_peers, encode_relay_share_code,
    extract_pure_nine_digit_peer_code, is_cloud_disabled, normalize_direct_krp_addr,
    probe_self_hosted_relay, unpin_krp_host_key,
};
use deskhub_import_export::{
    DuplicatePolicy, ImportPreview, ImportSummary, MigrationImportReport, MigrationManifest,
    MigrationPackageService, PreferencesImportResult, RdgImportReport, build_rdp_file_content,
    export_preferences, export_servers_csv, export_servers_json, import_preferences, import_rdg,
    import_servers_csv, import_servers_json, preview_servers_import,
};
use deskhub_rdp::{
    DirtyRectFrame, RdpAuthRequest, RdpAuthResponse, RdpBackend, RdpConnectConfig, RdpFrameSink,
    RdpMaintenanceAction, RdpSessionHandle, build_compact_launch_command, default_rdp_backend,
    security_screen_events, task_manager_events,
};
use deskhub_ssh::{
    CustomDangerRule, HostKeyVerifyInfo, HostSystemInfo, QuickCommand, SftpDirListing,
    SftpTransferProgress, SshAuthRequest, SshAuthResponse, SshConnectRequest, SshResourceFrame,
    SshSessionHandle, TerminalSink, default_global_quick_commands, list_local_dir,
    match_danger_command_with_custom, spawn_ssh_session, validate_danger_regex,
};
use deskhub_storage::{
    AiSettings, AiSettingsStore, AuditEventRecord, CredentialProfileRepository, CredentialVault,
    DatabaseOptions, GatewayProfileRepository, KnownHostRepository, KrpKnownHostRepository,
    SchemaMigrationStatus, SchemaMigrator, SelfHostedRelayRepository, ServerGroupRepository,
    ServerRepository, SettingsRepository, SmartGroupRepository, SqliteAuditLog,
    SqliteConnectionFactory, StorageError, VirtualGroupRepository,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{Semaphore, oneshot};
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("存储错误：{0}")]
    Storage(#[from] StorageError),
    #[error("RDP 错误：{0}")]
    Rdp(#[from] deskhub_rdp::RdpError),
    #[error("SSH 错误：{0}")]
    Ssh(#[from] deskhub_ssh::SshError),
    #[error("KRP 错误：{0}")]
    Krp(#[from] deskhub_krp::KrpError),
    #[error("导入导出错误：{0}")]
    ImportExport(String),
    #[error("AI 错误：{0}")]
    Ai(String),
    #[error("会话不存在：{0}")]
    SessionNotFound(Uuid),
    #[error("剪贴板错误：{0}")]
    Clipboard(String),
    #[error("{0}")]
    InvalidRequest(String),
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum AppEvent {
    CatalogChanged,
    SettingsChanged {
        key: String,
        value: String,
    },
    VaultStatusChanged {
        status: VaultStatus,
    },
    LaunchIntentReceived {
        intent: LaunchIntent,
    },
    SessionStateChanged {
        session_id: Uuid,
        protocol: &'static str,
        state: RemoteSessionState,
        disconnect_reason: u32,
        disconnect_label: Option<String>,
        message: Option<String>,
    },
    RdpReconnectScheduled {
        session_id: Uuid,
        attempt: u32,
        max_attempts: u32,
        delay_secs: u64,
    },
    RdpDesktopResized {
        session_id: Uuid,
        width: u32,
        height: u32,
    },
    RdpAuthPrompt {
        session_id: Uuid,
        prompt_id: Uuid,
        server_id: Option<Uuid>,
        title: String,
        host: String,
        port: u16,
        username: String,
        domain: String,
        is_gateway: bool,
    },
    SshOutput {
        session_id: Uuid,
        data_utf8_lossy: String,
    },
    SshCwdChanged {
        session_id: Uuid,
        cwd: String,
    },
    SshHostInfo {
        session_id: Uuid,
        info: HostSystemInfo,
    },
    SshResourceFrame {
        session_id: Uuid,
        frame: SshResourceFrame,
    },
    SshHostKeyPrompt {
        session_id: Uuid,
        prompt_id: Uuid,
        info: HostKeyVerifyInfo,
        is_changed: bool,
        previous_fingerprint: Option<String>,
    },
    SshAuthPrompt {
        session_id: Uuid,
        prompt_id: Uuid,
        server_id: Option<Uuid>,
        title: String,
        host: String,
        port: u16,
        username: String,
    },
    SftpTransferProgress {
        session_id: Uuid,
        progress: SftpTransferProgress,
    },
    DangerCommandBlocked {
        session_id: Uuid,
        command: String,
        rule_name: String,
        description: String,
        critical: bool,
        is_multiline: bool,
        full_input: String,
    },
    AiAgentEvent {
        session_id: Uuid,
        event: AgentEvent,
    },
    KrpAuthPending {
        notice: KrpAuthPendingEvent,
    },
    KrpHostKeyChanged {
        session_id: Uuid,
        notice: KrpHostKeyChangedNotice,
    },
}

/// 抽象 UI 回调接收器（铁律 #1/#3：零 Tauri 依赖，阶段一接 Tauri Event/Raw Channel，阶段二接 GPUI）。
pub trait UiEventBridge: Send + Sync + 'static {
    fn emit_event(&self, event: AppEvent);
    fn emit_rdp_frame(&self, frame: DirtyRectFrame);
}

/// 组合事件桥：同时向多个前端接收端（如桌面 Tauri 窗口 + 浏览器 Web 工作台）广播事件与二进制 RDP 脏矩形帧。
#[derive(Default)]
pub struct CompositeEventBridge {
    sinks: Mutex<Vec<Arc<dyn UiEventBridge>>>,
}

impl CompositeEventBridge {
    pub fn new(initial: Vec<Arc<dyn UiEventBridge>>) -> Self {
        Self {
            sinks: Mutex::new(initial),
        }
    }

    pub fn add_sink(&self, sink: Arc<dyn UiEventBridge>) {
        self.sinks.lock().push(sink);
    }
}

impl UiEventBridge for CompositeEventBridge {
    fn emit_event(&self, event: AppEvent) {
        let sinks = self.sinks.lock().clone();
        if sinks.len() == 1 {
            sinks[0].emit_event(event);
        } else {
            for sink in sinks {
                sink.emit_event(event.clone());
            }
        }
    }

    fn emit_rdp_frame(&self, frame: DirtyRectFrame) {
        let sinks = self.sinks.lock().clone();
        if sinks.len() == 1 {
            sinks[0].emit_rdp_frame(frame);
        } else {
            for sink in sinks {
                sink.emit_rdp_frame(frame.clone());
            }
        }
    }
}

#[derive(Clone)]
struct RdpSessionMeta {
    config: RdpConnectConfig,
    server_id: Option<Uuid>,
    generation: u64,
    reconnect_attempt: u32,
    reconnect_paused: bool,
    last_state: RemoteSessionState,
    last_disconnect_at: Option<Instant>,
    last_disconnect_reason: u32,
    last_auth_failed: bool,
    connected_once: bool,
}

const SSH_SCROLLBACK_MAX_BYTES: usize = 32 * 1024;

#[derive(Clone)]
struct SshSessionMeta {
    request: SshConnectRequest,
    server_id: Option<Uuid>,
    cwd: String,
    host_info: Option<HostSystemInfo>,
    scrollback: String,
    connected_once: bool,
    user_disconnected: bool,
    last_disconnect_at: Option<Instant>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SshSessionSnapshot {
    pub cwd: String,
    pub host_info: Option<HostSystemInfo>,
    pub scrollback: String,
}

#[derive(Clone)]
struct PendingHostKeyContext {
    session_id: Uuid,
    tx: Arc<Mutex<Option<oneshot::Sender<bool>>>>,
    info: HostKeyVerifyInfo,
    is_changed: bool,
    previous_fingerprint: Option<String>,
}

#[derive(Clone)]
struct PendingRdpAuthContext {
    session_id: Uuid,
    server_id: Option<Uuid>,
    title: String,
    host: String,
    port: u16,
    username: String,
    domain: String,
    is_gateway: bool,
    tx: Arc<Mutex<Option<std::sync::mpsc::SyncSender<Option<RdpAuthResponse>>>>>,
}

#[derive(Clone)]
struct PendingSshAuthContext {
    session_id: Uuid,
    server_id: Option<Uuid>,
    title: String,
    host: String,
    port: u16,
    username: String,
    tx: Arc<Mutex<Option<oneshot::Sender<Option<SshAuthResponse>>>>>,
}

fn is_rdp_auth_failure(message: Option<&str>) -> bool {
    let Some(msg) = message else {
        return false;
    };
    let upper = msg.to_ascii_uppercase();
    upper.contains("LOGON_FAILURE")
        || upper.contains("AUTHENTICATION")
        || upper.contains("CREDSSP")
        || upper.contains("ACCOUNT_LOCKED")
        || upper.contains("ACCOUNT_DISABLED")
        || upper.contains("PASSWORD_EXPIRED")
        || upper.contains("PASSWORD_MUST_CHANGE")
        || msg.contains("已取消身份验证")
}

fn append_bounded_scrollback(buf: &mut String, chunk: &str) {
    buf.push_str(chunk);
    if buf.len() > SSH_SCROLLBACK_MAX_BYTES {
        let mut cut = buf.len() - SSH_SCROLLBACK_MAX_BYTES;
        while cut < buf.len() && !buf.is_char_boundary(cut) {
            cut += 1;
        }
        buf.drain(..cut);
    }
}

struct RuntimeSinks {
    factory: SqliteConnectionFactory,
    bridge: Arc<dyn UiEventBridge>,
    pending_host_keys: Arc<Mutex<HashMap<Uuid, PendingHostKeyContext>>>,
    pending_rdp_auth: Arc<Mutex<HashMap<Uuid, PendingRdpAuthContext>>>,
    pending_ssh_auth: Arc<Mutex<HashMap<Uuid, PendingSshAuthContext>>>,
    rdp_meta: Arc<Mutex<HashMap<Uuid, RdpSessionMeta>>>,
    rdp_sessions: Arc<Mutex<HashMap<Uuid, Arc<dyn RdpSessionHandle>>>>,
    last_rdp_clipboard: Arc<Mutex<HashMap<Uuid, [u8; 32]>>>,
    rdp_backend: Arc<dyn RdpBackend>,
    ssh_sessions: Arc<Mutex<HashMap<Uuid, SshSessionHandle>>>,
    ssh_meta: Arc<Mutex<HashMap<Uuid, SshSessionMeta>>>,
    ssh_titles: Arc<Mutex<HashMap<Uuid, String>>>,
    ssh_line_buffers: Arc<Mutex<HashMap<Uuid, String>>>,
    ai_agents: Arc<Mutex<HashMap<Uuid, Arc<OpsAgentRuntime>>>>,
    reconnect_cancels: Arc<Mutex<HashMap<Uuid, Arc<AtomicBool>>>>,
    /// 红线 #11：连接代际号，旧连接的异步事件与脏矩形帧代际不符一律丢弃。
    expected_generation: u64,
}

impl RuntimeSinks {
    fn is_stale_rdp_generation(&self, session_id: Uuid) -> bool {
        if self.expected_generation == 0 {
            return false;
        }
        match self.rdp_meta.lock().get(&session_id) {
            Some(meta) => meta.generation != self.expected_generation,
            None => true,
        }
    }
    fn load_reconnect_policy(&self) -> ReconnectPolicy {
        let settings = SettingsRepository::new(self.factory.clone());
        let enabled = settings
            .get_app_setting("ui.autoReconnect.enabled")
            .ok()
            .flatten()
            .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false"))
            .unwrap_or(true);
        let max_attempts = settings
            .get_app_setting("ui.autoReconnect.max")
            .ok()
            .flatten()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(3)
            .clamp(1, 10);
        let delays_ms = settings
            .get_app_setting("ui.autoReconnect.delays")
            .ok()
            .flatten()
            .map(|raw| {
                raw.split(',')
                    .filter_map(|s| s.trim().parse::<u64>().ok())
                    .filter(|&d| d > 0)
                    // 兼容 .NET 偏好规范（毫秒 >=500）与人工简写秒数（<500 自动乘 1000）
                    .map(|d| if d >= 500 { d } else { d * 1000 })
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| vec![5_000, 15_000, 60_000]);
        ReconnectPolicy {
            enabled,
            max_attempts,
            delays_ms,
        }
    }

    fn spawn_rdp_reconnect_timer(
        &self,
        session_id: Uuid,
        cfg: RdpConnectConfig,
        scheduled_gen: u64,
        attempt: u32,
        max_attempts: u32,
        delay: Duration,
    ) {
        let cancel = Arc::new(AtomicBool::new(false));
        if let Some(prev) = self.reconnect_cancels.lock().insert(session_id, cancel.clone()) {
            prev.store(true, Ordering::Relaxed);
        }
        self.bridge.emit_event(AppEvent::RdpReconnectScheduled {
            session_id,
            attempt,
            max_attempts,
            delay_secs: delay.as_secs(),
        });

        let backend = self.rdp_backend.clone();
        let sessions = self.rdp_sessions.clone();
        let meta_map = self.rdp_meta.clone();
        let last_rdp_clipboard = self.last_rdp_clipboard.clone();
        let factory = self.factory.clone();
        let bridge = self.bridge.clone();
        let pending_hk = self.pending_host_keys.clone();
        let pending_rdp_auth = self.pending_rdp_auth.clone();
        let pending_ssh_auth = self.pending_ssh_auth.clone();
        let ssh_sessions = self.ssh_sessions.clone();
        let ssh_meta = self.ssh_meta.clone();
        let ssh_titles = self.ssh_titles.clone();
        let ssh_line_buffers = self.ssh_line_buffers.clone();
        let agents = self.ai_agents.clone();
        let cancels = self.reconnect_cancels.clone();

        // 使用独立轻量可中断定时线程（不依赖 Tokio 上下文，确保 FreeRDP 原生 OS 线程回调 100% 触发重连！）
        let _ = std::thread::Builder::new()
            .name(format!("deskhub-rdp-reconn-{}", &session_id.simple().to_string()[..6]))
            .spawn(move || {
                let step = Duration::from_millis(100);
                let mut slept = Duration::ZERO;
                while slept < delay {
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let chunk = (delay - slept).min(step);
                    std::thread::sleep(chunk);
                    slept += chunk;
                }
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                let next_gen = {
                    let mut map = meta_map.lock();
                    let Some(meta) = map.get_mut(&session_id) else {
                        return;
                    };
                    if meta.reconnect_paused || meta.generation != scheduled_gen {
                        return;
                    }
                    meta.generation = meta.generation.saturating_add(1);
                    meta.last_state = RemoteSessionState::Connecting;
                    meta.generation
                };
                let sinks = Arc::new(RuntimeSinks {
                    factory,
                    bridge,
                    pending_host_keys: pending_hk,
                    pending_rdp_auth,
                    pending_ssh_auth,
                    rdp_meta: meta_map.clone(),
                    rdp_sessions: sessions.clone(),
                    last_rdp_clipboard,
                    rdp_backend: backend.clone(),
                    ssh_sessions,
                    ssh_meta,
                    ssh_titles,
                    ssh_line_buffers,
                    ai_agents: agents,
                    reconnect_cancels: cancels,
                    expected_generation: next_gen,
                });
                if let Ok(handle) = backend.connect(cfg, sinks) {
                    // 严格按 rdp_meta -> rdp_sessions 顺序加锁校验并写入，杜绝与 disconnect_rdp 的 TOCTOU 泄漏
                    let old_to_disconnect = {
                        let map = meta_map.lock();
                        let still_valid = !cancel.load(Ordering::Relaxed)
                            && map
                                .get(&session_id)
                                .is_some_and(|m| m.generation == next_gen && !m.reconnect_paused);
                        if !still_valid {
                            drop(map);
                            handle.disconnect();
                            return;
                        }
                        sessions.lock().insert(session_id, handle)
                    };
                    if let Some(old) = old_to_disconnect {
                        old.disconnect();
                    }
                }
            });
    }
}

impl RdpFrameSink for RuntimeSinks {
    fn on_state(
        &self,
        session_id: Uuid,
        state: RemoteSessionState,
        disconnect_reason: u32,
        message: Option<String>,
    ) {
        if self.is_stale_rdp_generation(session_id) {
            return;
        }
        let disconnect_label = if disconnect_reason > 0 {
            Some(describe_rdp_disconnect_reason(disconnect_reason).to_string())
        } else {
            None
        };
        let auth_failed = is_rdp_auth_failure(message.as_deref());

        if let Some(meta) = self.rdp_meta.lock().get_mut(&session_id) {
            meta.last_state = state;
            if state == RemoteSessionState::Connected {
                meta.reconnect_attempt = 0;
                meta.connected_once = true;
                meta.last_disconnect_reason = 0;
                meta.last_auth_failed = false;
            } else if matches!(state, RemoteSessionState::Disconnected | RemoteSessionState::Failed) {
                meta.last_disconnect_reason = disconnect_reason;
                meta.last_auth_failed = auth_failed;
            }
        }

        self.bridge.emit_event(AppEvent::SessionStateChanged {
            session_id,
            protocol: "rdp",
            state,
            disconnect_reason,
            disconnect_label,
            message,
        });

        // 红线 #10：意外断开时播放提示音并按退避策略调度自动重连（原因码 1/2/5/7..=12 或认证失败严禁自动重连，600ms 冷却防双发）
        if matches!(state, RemoteSessionState::Disconnected | RemoteSessionState::Failed) && !auth_failed {
            let mut play_sound = false;
            let mut candidate: Option<(u64, u32, bool)> = None;
            {
                let mut map = self.rdp_meta.lock();
                if let Some(meta) = map.get_mut(&session_id) {
                    let in_cooldown = meta
                        .last_disconnect_at
                        .map(|t| t.elapsed() < Duration::from_millis(RECONNECT_COOLDOWN_MS))
                        .unwrap_or(false);
                    if !in_cooldown && !meta.reconnect_paused {
                        meta.last_disconnect_at = Some(Instant::now());
                        let is_unexpected_drop = (disconnect_reason == 0
                            && (meta.connected_once || meta.reconnect_attempt > 0))
                            || (disconnect_reason > 0 && !suppress_auto_reconnect(disconnect_reason));
                        if meta.connected_once && is_unexpected_drop {
                            play_sound = true;
                        }
                        if is_unexpected_drop {
                            candidate = Some((meta.generation, meta.reconnect_attempt, meta.reconnect_paused));
                        }
                    }
                }
            }

            if play_sound {
                let sound_enabled = SettingsRepository::new(self.factory.clone())
                    .get_app_setting("ui.soundOnDisconnect")
                    .ok()
                    .flatten()
                    .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false"))
                    .unwrap_or(true);
                if sound_enabled {
                    deskhub_win32::play_disconnect_sound();
                }
            }

            let mut should_schedule = None;
            if let Some((expected_gen, _, _)) = candidate {
                let policy = self.load_reconnect_policy();
                if policy.enabled {
                    let mut map = self.rdp_meta.lock();
                    if let Some(meta) = map.get_mut(&session_id)
                        && meta.generation == expected_gen
                        && !meta.reconnect_paused
                    {
                        let next_attempt = meta.reconnect_attempt + 1;
                        if next_attempt <= policy.max_attempts {
                            let delay = Duration::from_millis(
                                policy.delay_for_attempt(meta.reconnect_attempt),
                            );
                            meta.reconnect_attempt = next_attempt;
                            should_schedule = Some((
                                meta.config.clone(),
                                expected_gen,
                                next_attempt,
                                policy.max_attempts,
                                delay,
                            ));
                        }
                    }
                }
            }

            if let Some((cfg, scheduled_gen, attempt, max_attempts, delay)) = should_schedule {
                self.spawn_rdp_reconnect_timer(
                    session_id,
                    cfg,
                    scheduled_gen,
                    attempt,
                    max_attempts,
                    delay,
                );
            }
        }
    }

    fn on_desktop_resize(&self, session_id: Uuid, width: u32, height: u32) {
        if self.is_stale_rdp_generation(session_id) {
            return;
        }
        self.bridge.emit_event(AppEvent::RdpDesktopResized {
            session_id,
            width,
            height,
        });
    }

    fn on_dirty_rect(&self, frame: DirtyRectFrame) {
        if self.is_stale_rdp_generation(frame.session_id) {
            return;
        }
        self.bridge.emit_rdp_frame(frame);
    }

    fn on_clipboard_text(&self, session_id: Uuid, text: String) {
        let digest = deskhub_krp::ClipboardLoopGuard::hash_text(&text);
        self.last_rdp_clipboard.lock().insert(session_id, digest);
        if let Ok(mut cb) = arboard::Clipboard::new() {
            let _ = cb.set_text(text);
        }
    }

    fn on_clipboard_image(&self, session_id: Uuid, width: u32, height: u32, rgba: Vec<u8>) {
        let digest = deskhub_krp::ClipboardLoopGuard::hash_rgba(width, height, &rgba);
        self.last_rdp_clipboard.lock().insert(session_id, digest);
        if let Ok(mut cb) = arboard::Clipboard::new() {
            let _ = cb.set_image(arboard::ImageData {
                width: width as usize,
                height: height as usize,
                bytes: std::borrow::Cow::Owned(rgba),
            });
        }
    }

    fn on_authenticate(&self, session_id: Uuid, req: RdpAuthRequest) -> Option<RdpAuthResponse> {
        if self.is_stale_rdp_generation(session_id) {
            return None;
        }
        let (title, host, port, server_id, fallback_user, fallback_domain) = {
            let map = self.rdp_meta.lock();
            let meta = map.get(&session_id)?;
            (
                meta.config.title.clone(),
                meta.config.host.clone(),
                meta.config.port,
                meta.server_id,
                if req.is_gateway {
                    meta.config.gateway_username.clone().unwrap_or_default()
                } else {
                    meta.config.username.clone().unwrap_or_default()
                },
                if req.is_gateway {
                    meta.config.gateway_domain.clone().unwrap_or_default()
                } else {
                    meta.config.domain.clone().unwrap_or_default()
                },
            )
        };

        let prompt_id = Uuid::new_v4();
        let (tx, rx) = std::sync::mpsc::sync_channel::<Option<RdpAuthResponse>>(1);
        let username = if !req.current_username.is_empty() {
            req.current_username
        } else {
            fallback_user
        };
        let domain = if !req.current_domain.is_empty() {
            req.current_domain
        } else {
            fallback_domain
        };

        self.pending_rdp_auth.lock().insert(
            prompt_id,
            PendingRdpAuthContext {
                session_id,
                server_id,
                title: title.clone(),
                host: host.clone(),
                port,
                username: username.clone(),
                domain: domain.clone(),
                is_gateway: req.is_gateway,
                tx: Arc::new(Mutex::new(Some(tx))),
            },
        );

        self.bridge.emit_event(AppEvent::RdpAuthPrompt {
            session_id,
            prompt_id,
            server_id,
            title,
            host,
            port,
            username,
            domain,
            is_gateway: req.is_gateway,
        });

        let result = rx.recv().ok().flatten();
        self.pending_rdp_auth.lock().remove(&prompt_id);

        if let Some(ref resp) = result
            && let Some(meta) = self.rdp_meta.lock().get_mut(&session_id)
        {
            if req.is_gateway {
                meta.config.gateway_username = Some(resp.username.clone());
                meta.config.gateway_domain = if resp.domain.trim().is_empty() {
                    None
                } else {
                    Some(resp.domain.clone())
                };
                meta.config.gateway_password = Some(resp.password.clone());
            } else {
                meta.config.username = Some(resp.username.clone());
                meta.config.domain = if resp.domain.trim().is_empty() {
                    None
                } else {
                    Some(resp.domain.clone())
                };
                meta.config.password = Some(resp.password.clone());
            }
        }
        result
    }
}

impl TerminalSink for RuntimeSinks {
    fn on_state(&self, session_id: Uuid, state: RemoteSessionState, error: Option<String>) {
        if state == RemoteSessionState::Connected {
            if let Some(meta) = self.ssh_meta.lock().get_mut(&session_id) {
                meta.connected_once = true;
            }
        } else if matches!(state, RemoteSessionState::Disconnected | RemoteSessionState::Failed) {
            let mut play_sound = false;
            {
                let mut map = self.ssh_meta.lock();
                if let Some(meta) = map.get_mut(&session_id) {
                    let in_cooldown = meta
                        .last_disconnect_at
                        .map(|t| t.elapsed() < Duration::from_millis(RECONNECT_COOLDOWN_MS))
                        .unwrap_or(false);
                    if !in_cooldown && !meta.user_disconnected && meta.connected_once {
                        meta.last_disconnect_at = Some(Instant::now());
                        play_sound = true;
                    }
                }
            }
            if play_sound {
                let sound_enabled = SettingsRepository::new(self.factory.clone())
                    .get_app_setting("ui.soundOnDisconnect")
                    .ok()
                    .flatten()
                    .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false"))
                    .unwrap_or(true);
                if sound_enabled {
                    deskhub_win32::play_disconnect_sound();
                }
            }
            self.ssh_line_buffers.lock().remove(&session_id);
            let agent = self.ai_agents.lock().remove(&session_id);
            if let Some(a) = agent {
                a.abort();
            }
            self.ssh_sessions.lock().remove(&session_id);
        }
        self.bridge.emit_event(AppEvent::SessionStateChanged {
            session_id,
            protocol: "ssh",
            state,
            disconnect_reason: 0,
            disconnect_label: None,
            message: error,
        });
    }

    fn on_stdout(&self, session_id: Uuid, data: Bytes) {
        let text = String::from_utf8_lossy(&data).into_owned();
        if let Some(meta) = self.ssh_meta.lock().get_mut(&session_id) {
            append_bounded_scrollback(&mut meta.scrollback, &text);
        }
        self.bridge.emit_event(AppEvent::SshOutput {
            session_id,
            data_utf8_lossy: text,
        });
    }

    fn on_cwd_changed(&self, session_id: Uuid, cwd: String) {
        if let Some(meta) = self.ssh_meta.lock().get_mut(&session_id) {
            meta.cwd = cwd.clone();
        }
        if let Some(agent) = self.ai_agents.lock().get(&session_id).cloned() {
            agent.update_cwd(cwd.clone());
        }
        self.bridge.emit_event(AppEvent::SshCwdChanged { session_id, cwd });
    }

    fn on_host_info(&self, session_id: Uuid, info: HostSystemInfo) {
        if let Some(meta) = self.ssh_meta.lock().get_mut(&session_id) {
            meta.host_info = Some(info.clone());
        }
        self.bridge
            .emit_event(AppEvent::SshHostInfo { session_id, info });
    }

    fn on_resource_frame(&self, session_id: Uuid, frame: SshResourceFrame) {
        self.bridge
            .emit_event(AppEvent::SshResourceFrame { session_id, frame });
    }

    /// 交互式 SSH 凭据弹窗（支持快速连接与无密码服务器，点击关闭或取消安全返回 None）。
    fn on_authenticate(
        &self,
        session_id: Uuid,
        req: SshAuthRequest,
    ) -> oneshot::Receiver<Option<SshAuthResponse>> {
        let (tx, rx) = oneshot::channel();
        let (server_id, title) = self
            .ssh_meta
            .lock()
            .get(&session_id)
            .map(|m| (m.server_id, m.request.title.clone()))
            .unwrap_or_else(|| (None, format!("{}:{}", req.host, req.port)));
        let prompt_id = Uuid::new_v4();
        self.pending_ssh_auth.lock().insert(
            prompt_id,
            PendingSshAuthContext {
                session_id,
                server_id,
                title: title.clone(),
                host: req.host.clone(),
                port: req.port,
                username: req.username.clone(),
                tx: Arc::new(Mutex::new(Some(tx))),
            },
        );
        self.bridge.emit_event(AppEvent::SshAuthPrompt {
            session_id,
            prompt_id,
            server_id,
            title,
            host: req.host,
            port: req.port,
            username: req.username,
        });
        rx
    }

    /// 红线 #15：先查 KnownHosts；完全一致直接放行，首次连接或指纹变更强制弹人工确认窗。
    fn verify_host_key(&self, session_id: Uuid, info: HostKeyVerifyInfo) -> oneshot::Receiver<bool> {
        let (tx, rx) = oneshot::channel();
        let repo = KnownHostRepository::new(self.factory.clone());
        match repo.find(&info.host, info.port) {
            Ok(Some(existing)) if existing.fingerprint == info.fingerprint_sha256 => {
                let _ = tx.send(true);
                rx
            }
            Ok(existing) => {
                let prompt_id = Uuid::new_v4();
                let is_changed = existing.is_some();
                let previous_fingerprint = existing.map(|e| e.fingerprint);
                self.pending_host_keys.lock().insert(
                    prompt_id,
                    PendingHostKeyContext {
                        session_id,
                        tx: Arc::new(Mutex::new(Some(tx))),
                        info: info.clone(),
                        is_changed,
                        previous_fingerprint: previous_fingerprint.clone(),
                    },
                );
                self.bridge.emit_event(AppEvent::SshHostKeyPrompt {
                    session_id,
                    prompt_id,
                    info,
                    is_changed,
                    previous_fingerprint,
                });
                rx
            }
            Err(_) => {
                let _ = tx.send(false);
                rx
            }
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeInfo {
    pub app_version: String,
    pub rdp_engine_name: String,
    pub rdp_is_real_engine: bool,
    pub krp_cloud_disabled: bool,
    pub schema_version: i32,
    pub database_path: String,
    pub vault_status: VaultStatus,
    pub is_dpapi_mode: bool,
    pub is_dpapi_unreadable: bool,
    pub monitors: Vec<deskhub_win32::MonitorMetrics>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpsertRelayRequest {
    pub id: Option<Uuid>,
    pub name: String,
    pub ws_url: String,
    pub server_pubkey_hex: Option<String>,
    pub connection_mode: Option<String>,
    pub access_key: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpsertGroupRequest {
    pub id: Option<Uuid>,
    pub parent_id: Option<Uuid>,
    pub name: String,
    pub sort_order: Option<i32>,
    pub settings_json: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpsertServerRequest {
    pub id: Option<Uuid>,
    pub group_id: Option<Uuid>,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub os_type: OsType,
    pub protocol: Option<ConnectionProtocol>,
    pub notes: Option<String>,
    pub tags_json: Option<String>,
    pub credential_profile_id: Option<Uuid>,
    pub gateway_profile_id: Option<Uuid>,
    pub settings_json: Option<String>,
    pub sort_order: Option<i32>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpsertCredentialRequest {
    pub id: Option<Uuid>,
    pub name: String,
    pub username: String,
    pub domain: Option<String>,
    pub auth_type: SshAuthType,
    pub key_path: Option<String>,
    /// `Some("")` 保留不改（除非 `clear_password == true`）；`Some(non_empty)` 更新密文；`None` 保留不改。
    pub password: Option<String>,
    #[serde(default)]
    pub clear_password: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectedSessionDescriptor {
    pub session_id: Uuid,
    pub server_id: Option<Uuid>,
    pub title: String,
    pub host: String,
    pub port: u16,
    pub protocol: &'static str,
    pub color_tag: Option<String>,
}

pub struct DeskHubRuntime {
    factory: SqliteConnectionFactory,
    vault: CredentialVault,
    catalog: CatalogService,
    rdp_backend: Arc<dyn RdpBackend>,
    rdp_sessions: Arc<Mutex<HashMap<Uuid, Arc<dyn RdpSessionHandle>>>>,
    rdp_meta: Arc<Mutex<HashMap<Uuid, RdpSessionMeta>>>,
    last_rdp_clipboard: Arc<Mutex<HashMap<Uuid, [u8; 32]>>>,
    reconnect_cancels: Arc<Mutex<HashMap<Uuid, Arc<AtomicBool>>>>,
    ssh_sessions: Arc<Mutex<HashMap<Uuid, SshSessionHandle>>>,
    ssh_meta: Arc<Mutex<HashMap<Uuid, SshSessionMeta>>>,
    ssh_titles: Arc<Mutex<HashMap<Uuid, String>>>,
    ssh_line_buffers: Arc<Mutex<HashMap<Uuid, String>>>,
    sftp_transfers: Mutex<HashMap<String, Arc<AtomicBool>>>,
    ai_agents: Arc<Mutex<HashMap<Uuid, Arc<OpsAgentRuntime>>>>,
    pending_host_keys: Arc<Mutex<HashMap<Uuid, PendingHostKeyContext>>>,
    pending_rdp_auth: Arc<Mutex<HashMap<Uuid, PendingRdpAuthContext>>>,
    pending_ssh_auth: Arc<Mutex<HashMap<Uuid, PendingSshAuthContext>>>,
    custom_danger_cache: Mutex<Option<Vec<CustomDangerRule>>>,
    krp: KrpManager,
    bridge: Arc<dyn UiEventBridge>,
}

impl DeskHubRuntime {
    pub fn initialize(
        override_db_path: Option<&Path>,
        bridge: Arc<dyn UiEventBridge>,
    ) -> Result<Self, RuntimeError> {
        let opts = DatabaseOptions::resolve(override_db_path);
        let factory = SqliteConnectionFactory::new(opts)?;
        let migrator = SchemaMigrator::new(factory.clone());
        let res = migrator.migrate()?;
        if matches!(
            res.status,
            SchemaMigrationStatus::Corrupted | SchemaMigrationStatus::UnknownDatabase
        ) {
            return Err(RuntimeError::InvalidRequest(format!(
                "数据库状态异常（{:?}）：{}",
                res.status,
                res.error_message.unwrap_or_else(|| "请检查或恢复有效备份".into())
            )));
        }
        tracing::info!(
            ?res.status,
            from = res.from_version,
            to = res.to_version,
            "SQLite schema ready"
        );

        let data_dir = factory
            .database_path()
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("data"));
        let bridge_for_krp_auth = bridge.clone();
        let bridge_for_krp_disc = bridge.clone();
        let factory_for_krp_disc = factory.clone();
        let krp = KrpManager::new(
            &data_dir,
            move |notice| {
                bridge_for_krp_auth.emit_event(AppEvent::KrpAuthPending { notice });
            },
            move |session_id, reason| {
                let sound_enabled = SettingsRepository::new(factory_for_krp_disc.clone())
                    .get_app_setting("ui.soundOnDisconnect")
                    .ok()
                    .flatten()
                    .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false"))
                    .unwrap_or(true);
                if sound_enabled {
                    deskhub_win32::play_disconnect_sound();
                }
                bridge_for_krp_disc.emit_event(AppEvent::SessionStateChanged {
                    session_id,
                    protocol: "krp",
                    state: RemoteSessionState::Disconnected,
                    disconnect_reason: 0,
                    disconnect_label: Some(reason.clone()),
                    message: Some(reason),
                });
            },
        )?;

        let vault = CredentialVault::new(factory.clone())?;
        let catalog = CatalogService::new(factory.clone());
        let rdp_backend = default_rdp_backend();

        Ok(Self {
            factory,
            vault,
            catalog,
            rdp_backend,
            rdp_sessions: Arc::new(Mutex::new(HashMap::new())),
            rdp_meta: Arc::new(Mutex::new(HashMap::new())),
            last_rdp_clipboard: Arc::new(Mutex::new(HashMap::new())),
            reconnect_cancels: Arc::new(Mutex::new(HashMap::new())),
            ssh_sessions: Arc::new(Mutex::new(HashMap::new())),
            ssh_meta: Arc::new(Mutex::new(HashMap::new())),
            ssh_titles: Arc::new(Mutex::new(HashMap::new())),
            ssh_line_buffers: Arc::new(Mutex::new(HashMap::new())),
            sftp_transfers: Mutex::new(HashMap::new()),
            ai_agents: Arc::new(Mutex::new(HashMap::new())),
            pending_host_keys: Arc::new(Mutex::new(HashMap::new())),
            pending_rdp_auth: Arc::new(Mutex::new(HashMap::new())),
            pending_ssh_auth: Arc::new(Mutex::new(HashMap::new())),
            custom_danger_cache: Mutex::new(None),
            krp,
            bridge,
        })
    }

    pub fn data_dir(&self) -> PathBuf {
        self.factory
            .database_path()
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("data"))
    }

    pub fn info(&self) -> RuntimeInfo {
        RuntimeInfo {
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            rdp_engine_name: self.rdp_backend.name().to_string(),
            rdp_is_real_engine: self.rdp_backend.is_real_engine(),
            krp_cloud_disabled: is_cloud_disabled(),
            schema_version: SchemaMigrator::latest_version(),
            database_path: self.factory.database_path().display().to_string(),
            vault_status: self.vault.status(),
            is_dpapi_mode: self.vault.is_dpapi_mode().unwrap_or(true),
            is_dpapi_unreadable: self.vault.is_dpapi_unreadable(),
            monitors: deskhub_win32::get_all_monitors(),
        }
    }

    pub fn vault(&self) -> &CredentialVault {
        &self.vault
    }

    pub fn catalog(&self) -> &CatalogService {
        &self.catalog
    }

    fn audit(&self) -> SqliteAuditLog {
        SqliteAuditLog::new(self.factory.clone())
    }

    fn notify_catalog_changed(&self) {
        self.bridge.emit_event(AppEvent::CatalogChanged);
    }

    fn sinks(&self) -> Arc<RuntimeSinks> {
        self.sinks_for_generation(0)
    }

    fn sinks_for_generation(&self, expected_generation: u64) -> Arc<RuntimeSinks> {
        Arc::new(RuntimeSinks {
            factory: self.factory.clone(),
            bridge: self.bridge.clone(),
            pending_host_keys: self.pending_host_keys.clone(),
            pending_rdp_auth: self.pending_rdp_auth.clone(),
            pending_ssh_auth: self.pending_ssh_auth.clone(),
            rdp_meta: self.rdp_meta.clone(),
            rdp_sessions: self.rdp_sessions.clone(),
            last_rdp_clipboard: self.last_rdp_clipboard.clone(),
            rdp_backend: self.rdp_backend.clone(),
            ssh_sessions: self.ssh_sessions.clone(),
            ssh_meta: self.ssh_meta.clone(),
            ssh_titles: self.ssh_titles.clone(),
            ssh_line_buffers: self.ssh_line_buffers.clone(),
            ai_agents: self.ai_agents.clone(),
            reconnect_cancels: self.reconnect_cancels.clone(),
            expected_generation,
        })
    }

    // =========================================================================
    // 1. Vault 主密码 / 恢复密钥安全管理（红线 #4 / #7）
    // =========================================================================

    pub fn vault_status(&self) -> VaultStatus {
        self.vault.status()
    }

    pub fn unlock_vault(&self, master_password: &str) -> Result<VaultStatus, RuntimeError> {
        self.vault.unlock(master_password)?;
        let st = self.vault.status();
        self.bridge.emit_event(AppEvent::VaultStatusChanged { status: st });
        Ok(st)
    }

    pub fn unlock_vault_with_recovery(&self, recovery_key: &str) -> Result<VaultStatus, RuntimeError> {
        self.vault.unlock_with_recovery_key(recovery_key)?;
        let st = self.vault.status();
        self.bridge.emit_event(AppEvent::VaultStatusChanged { status: st });
        Ok(st)
    }

    pub fn lock_vault(&self) -> Result<VaultStatus, RuntimeError> {
        self.vault.lock()?;
        let st = self.vault.status();
        self.bridge.emit_event(AppEvent::VaultStatusChanged { status: st });
        Ok(st)
    }

    pub fn enable_master_password(&self, master_password: &str) -> Result<String, RuntimeError> {
        self.vault.initialize_master_password(master_password)?;
        let recovery = self.vault.generate_recovery_key()?;
        self.audit().record("vault.enable_master", None, "ok", None);
        self.bridge.emit_event(AppEvent::VaultStatusChanged {
            status: self.vault.status(),
        });
        Ok(recovery)
    }

    pub fn change_master_password(
        &self,
        old_password: &str,
        new_password: &str,
    ) -> Result<String, RuntimeError> {
        self.vault.change_master_password(old_password, new_password)?;
        let recovery = self.vault.generate_recovery_key()?;
        self.audit().record("vault.change_master", None, "ok", None);
        self.bridge.emit_event(AppEvent::VaultStatusChanged {
            status: self.vault.status(),
        });
        Ok(recovery)
    }

    pub fn disable_master_password(&self, current_password: &str) -> Result<(), RuntimeError> {
        // 若已通过恢复密钥解锁，允许留空当前主密码直接切回本机免密 DPAPI 模式；填写了密码则仍强制校验
        if !(current_password.is_empty() && self.vault.is_unlocked()) {
            self.vault.unlock(current_password)?;
        }
        self.vault.remove_master_password()?;
        self.audit().record("vault.disable_master", None, "ok", None);
        self.bridge.emit_event(AppEvent::VaultStatusChanged {
            status: self.vault.status(),
        });
        Ok(())
    }

    /// 跨机恢复：当 DPAPI 凭据槽来自另一台电脑无法解密时，为本机重建 DPAPI 槽并清空无法解密的旧密文（保留全部服务器/分组/用户名）。
    pub fn reset_dpapi_vault(&self) -> Result<(), RuntimeError> {
        self.vault.reset_dpapi_vault()?;
        self.audit().record("vault.reset_dpapi", None, "ok", None);
        self.bridge.emit_event(AppEvent::VaultStatusChanged {
            status: self.vault.status(),
        });
        self.notify_catalog_changed();
        Ok(())
    }

    // =========================================================================
    // 2. 完整资产目录 CRUD（红线 #3 / #5 / #30 统一广播 CatalogChanged）
    // =========================================================================

    pub fn get_catalog_snapshot(&self) -> Result<CatalogSnapshot, RuntimeError> {
        Ok(self
            .catalog
            .load_snapshot_with_vault_status(self.vault.status())?)
    }

    pub fn upsert_group(&self, req: UpsertGroupRequest) -> Result<Uuid, RuntimeError> {
        let repo = ServerGroupRepository::new(self.factory.clone());
        let now = Utc::now();
        let id = req.id.unwrap_or_else(Uuid::new_v4);
        let group = ServerGroup {
            id,
            parent_id: req.parent_id,
            name: req.name,
            sort_order: req.sort_order.unwrap_or(0),
            settings_json: req.settings_json,
            created_at: now,
            updated_at: now,
        };
        if req.id.is_some() {
            repo.update(&group)?;
        } else {
            repo.add(&group)?;
        }
        self.audit().record("group.upsert", Some(&id.to_string()), "ok", None);
        self.notify_catalog_changed();
        Ok(id)
    }

    pub fn delete_group(&self, group_id: Uuid) -> Result<(), RuntimeError> {
        ServerGroupRepository::new(self.factory.clone()).delete(&group_id)?;
        self.audit().record("group.delete", Some(&group_id.to_string()), "ok", None);
        self.notify_catalog_changed();
        Ok(())
    }

    pub fn upsert_server(&self, req: UpsertServerRequest) -> Result<Uuid, RuntimeError> {
        let clean_name = req.name.trim().to_string();
        let clean_host = req.host.trim().to_string();
        if clean_name.is_empty() {
            return Err(RuntimeError::InvalidRequest("服务器显示名称不能为空。".into()));
        }
        if clean_host.is_empty() {
            return Err(RuntimeError::InvalidRequest("服务器主机地址不能为空。".into()));
        }
        if req.port == 0 {
            return Err(RuntimeError::InvalidRequest("服务器端口必须大于 0。".into()));
        }
        let group_id = match req.group_id {
            Some(gid) => gid,
            None => ServerGroupRepository::new(self.factory.clone()).ensure_ungrouped()?,
        };
        let repo = ServerRepository::new(self.factory.clone());
        let now = Utc::now();
        let id = req.id.unwrap_or_else(Uuid::new_v4);
        let srv = Server {
            id,
            group_id,
            name: clean_name,
            host: clean_host,
            port: req.port,
            os_type: req.os_type,
            protocol: req.protocol.unwrap_or(ConnectionProtocol::Auto),
            notes: req.notes,
            tags_json: req.tags_json,
            credential_profile_id: req.credential_profile_id,
            gateway_profile_id: req.gateway_profile_id,
            settings_json: req.settings_json,
            sort_order: req.sort_order.unwrap_or(0),
            created_at: now,
            updated_at: now,
        };
        if req.id.is_some() {
            repo.update(&srv)?;
        } else {
            repo.add(&srv)?;
        }
        self.audit().record("server.upsert", Some(&id.to_string()), "ok", None);
        self.notify_catalog_changed();
        Ok(id)
    }

    pub fn batch_add_servers(&self, items: Vec<UpsertServerRequest>) -> Result<Vec<Uuid>, RuntimeError> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        // 前置全量校验，杜绝写入一半失败留下脏数据
        let mut sanitized = Vec::with_capacity(items.len());
        for (idx, req) in items.into_iter().enumerate() {
            let clean_name = req.name.trim().to_string();
            let clean_host = req.host.trim().to_string();
            if clean_name.is_empty() || clean_host.is_empty() {
                return Err(RuntimeError::InvalidRequest(format!(
                    "第 {} 条服务器名称或主机地址不能为空。",
                    idx + 1
                )));
            }
            if req.port == 0 {
                return Err(RuntimeError::InvalidRequest(format!(
                    "第 {} 条服务器端口必须大于 0。",
                    idx + 1
                )));
            }
            sanitized.push((clean_name, clean_host, req));
        }
        let default_gid = ServerGroupRepository::new(self.factory.clone()).ensure_ungrouped()?;
        let repo = ServerRepository::new(self.factory.clone());
        let now = Utc::now();
        let mut created = Vec::with_capacity(sanitized.len());
        for (clean_name, clean_host, req) in sanitized {
            let id = Uuid::new_v4();
            let srv = Server {
                id,
                group_id: req.group_id.unwrap_or(default_gid),
                name: clean_name,
                host: clean_host,
                port: req.port,
                os_type: req.os_type,
                protocol: req.protocol.unwrap_or(ConnectionProtocol::Auto),
                notes: req.notes,
                tags_json: req.tags_json,
                credential_profile_id: req.credential_profile_id,
                gateway_profile_id: req.gateway_profile_id,
                settings_json: req.settings_json,
                sort_order: req.sort_order.unwrap_or(0),
                created_at: now,
                updated_at: now,
            };
            if let Err(e) = repo.add(&srv) {
                if !created.is_empty() {
                    self.notify_catalog_changed();
                }
                return Err(e.into());
            }
            created.push(id);
        }
        self.audit().record(
            "server.batch_add",
            None,
            "ok",
            Some(&format!("{{\"count\":{}}}", created.len())),
        );
        self.notify_catalog_changed();
        Ok(created)
    }

    pub fn delete_server(&self, server_id: Uuid) -> Result<(), RuntimeError> {
        ServerRepository::new(self.factory.clone()).delete(&server_id)?;
        self.audit().record("server.delete", Some(&server_id.to_string()), "ok", None);
        self.notify_catalog_changed();
        Ok(())
    }

    pub fn set_favorite(&self, server_id: Uuid, favorite: bool) -> Result<(), RuntimeError> {
        VirtualGroupRepository::new(self.factory.clone()).set_favorite(&server_id, favorite)?;
        self.notify_catalog_changed();
        Ok(())
    }

    pub fn upsert_credential(&self, req: UpsertCredentialRequest) -> Result<Uuid, RuntimeError> {
        let has_new_pw = req.password.as_deref().is_some_and(|s| !s.is_empty());
        if has_new_pw {
            self.vault.ensure_writable()?;
        }
        let repo = CredentialProfileRepository::new(self.factory.clone());
        let now = Utc::now();
        let id = req.id.unwrap_or_else(Uuid::new_v4);
        let profile = CredentialProfile {
            id,
            name: req.name,
            username: req.username,
            domain: req.domain,
            auth_type: req.auth_type,
            key_path: req.key_path,
            has_password: false,
            created_at: now,
            updated_at: now,
        };
        if req.id.is_some() {
            repo.update(&profile)?;
        } else {
            repo.add(&profile)?;
        }
        if let Some(pw) = req.password.as_deref().filter(|s| !s.is_empty()) {
            self.vault.set_password(&id, pw)?;
        } else if req.clear_password {
            self.vault.clear_password(&id)?;
        }
        self.audit().record("credential.upsert", Some(&id.to_string()), "ok", None);
        self.notify_catalog_changed();
        Ok(id)
    }

    pub fn delete_credential(&self, credential_id: Uuid) -> Result<(), RuntimeError> {
        CredentialProfileRepository::new(self.factory.clone()).delete(&credential_id)?;
        self.audit()
            .record("credential.delete", Some(&credential_id.to_string()), "ok", None);
        self.notify_catalog_changed();
        Ok(())
    }

    pub fn upsert_gateway(&self, gw: GatewayProfile) -> Result<Uuid, RuntimeError> {
        let id = gw.id;
        GatewayProfileRepository::new(self.factory.clone()).upsert(&gw)?;
        self.notify_catalog_changed();
        Ok(id)
    }

    pub fn delete_gateway(&self, gateway_id: Uuid) -> Result<(), RuntimeError> {
        GatewayProfileRepository::new(self.factory.clone()).delete(&gateway_id)?;
        self.notify_catalog_changed();
        Ok(())
    }

    pub fn upsert_smart_group(&self, sg: SmartGroup) -> Result<Uuid, RuntimeError> {
        let id = sg.id;
        SmartGroupRepository::new(self.factory.clone()).upsert(&sg)?;
        self.notify_catalog_changed();
        Ok(id)
    }

    pub fn delete_smart_group(&self, smart_group_id: Uuid) -> Result<(), RuntimeError> {
        SmartGroupRepository::new(self.factory.clone()).delete(&smart_group_id)?;
        self.notify_catalog_changed();
        Ok(())
    }

    pub fn delete_known_host(&self, host: &str, port: u16) -> Result<(), RuntimeError> {
        KnownHostRepository::new(self.factory.clone()).delete(host, port)?;
        self.notify_catalog_changed();
        Ok(())
    }

    pub fn delete_krp_known_host(&self, host_id: &str) -> Result<(), RuntimeError> {
        let trimmed = host_id.trim();
        KrpKnownHostRepository::new(self.factory.clone()).delete(trimmed)?;
        unpin_krp_host_key(trimmed);
        self.notify_catalog_changed();
        Ok(())
    }

    pub fn upsert_self_hosted_relay(&self, req: UpsertRelayRequest) -> Result<Uuid, RuntimeError> {
        if req.access_key.as_deref().is_some_and(|s| !s.trim().is_empty()) {
            self.vault.ensure_writable()?;
        }
        let id = req.id.unwrap_or_else(Uuid::new_v4);
        let relay = SelfHostedRelay {
            id,
            name: req.name,
            ws_url: req.ws_url,
            server_pubkey_hex: req.server_pubkey_hex.filter(|s| !s.trim().is_empty()),
            connection_mode: req.connection_mode.unwrap_or_else(|| "auto".into()),
            has_access_key: false,
        };
        SelfHostedRelayRepository::new(self.factory.clone()).upsert(&relay)?;
        if let Some(key) = req.access_key.as_deref().filter(|s| !s.trim().is_empty()) {
            self.vault.set_relay_access_key(&id, key)?;
        }
        self.notify_catalog_changed();
        Ok(id)
    }

    pub fn delete_self_hosted_relay(&self, relay_id: Uuid) -> Result<(), RuntimeError> {
        SelfHostedRelayRepository::new(self.factory.clone()).delete(&relay_id)?;
        self.notify_catalog_changed();
        Ok(())
    }

    // =========================================================================
    // 7.5 KuKu Remote (KRP) 纯主控集成（P4.5，彻底去云端）
    // =========================================================================

    pub async fn krp_scan_lan(&self, timeout_ms: u64) -> Vec<KrpDiscoveredPeer> {
        discover_lan_peers(timeout_ms).await
    }

    pub async fn krp_probe_relay(
        &self,
        ws_url: &str,
        access_key: Option<&str>,
        pubkey_hex: Option<&str>,
    ) -> Result<KrpRelayProbeView, RuntimeError> {
        Ok(probe_self_hosted_relay(ws_url, access_key, pubkey_hex).await?)
    }

    pub fn krp_import_relay_share_code(
        &self,
        code: &str,
        passphrase: Option<&str>,
    ) -> Result<Vec<Uuid>, RuntimeError> {
        let items = decode_relay_share_code(code, passphrase)?;
        let existing = SelfHostedRelayRepository::new(self.factory.clone()).get_all()?;
        let mut by_url: HashMap<String, Uuid> = existing
            .into_iter()
            .map(|r| (r.ws_url.trim().trim_end_matches('/').to_ascii_lowercase(), r.id))
            .collect();
        let mut upserted = Vec::with_capacity(items.len());
        for it in items {
            let norm_url = it.ws_url.trim().trim_end_matches('/').to_ascii_lowercase();
            let existing_id = by_url.get(&norm_url).copied();
            let id = self.upsert_self_hosted_relay(UpsertRelayRequest {
                id: existing_id,
                name: it.name,
                ws_url: it.ws_url,
                server_pubkey_hex: it.server_pubkey_hex,
                connection_mode: Some(it.connection_mode),
                access_key: it.access_token,
            })?;
            by_url.insert(norm_url, id);
            upserted.push(id);
        }
        Ok(upserted)
    }

    pub fn krp_export_relay_share_code(
        &self,
        relay_ids: &[Uuid],
        passphrase: Option<&str>,
    ) -> Result<String, RuntimeError> {
        let all = SelfHostedRelayRepository::new(self.factory.clone()).get_all()?;
        let mut items = Vec::new();
        for r in all {
            if !relay_ids.is_empty() && !relay_ids.contains(&r.id) {
                continue;
            }
            let key = self
                .vault
                .try_get_relay_access_key(&r.id)?
                .map(|z| z.as_str().to_string());
            items.push(KrpRelayShareItem {
                name: r.name,
                ws_url: r.ws_url,
                access_token: key,
                server_pubkey_hex: r.server_pubkey_hex,
                connection_mode: r.connection_mode,
            });
        }
        Ok(encode_relay_share_code(&items, passphrase)?)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KrpQuickConnectRequest {
    #[serde(default)]
    pub session_id: Option<Uuid>,
    #[serde(default)]
    pub mode: KrpConnectionMode,
    #[serde(default)]
    pub direct_addr: Option<String>,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub peer_code: Option<String>,
    #[serde(default)]
    pub relay_id: Option<Uuid>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub target_fps: Option<u32>,
    #[serde(default = "default_krp_true")]
    pub enable_audio: bool,
    #[serde(default)]
    pub prefer_yuv444: bool,
}

fn default_krp_true() -> bool {
    true
}

impl DeskHubRuntime {
    fn record_krp_known_host_if_present(&self, ep: &KrpFrameWsEndpoint) {
        let Some(pubkey_hex) = ep.host_pubkey_hex.as_deref().filter(|s| !s.trim().is_empty()) else {
            return;
        };
        let Some(fingerprint) = ep.host_fingerprint.as_deref().filter(|s| !s.trim().is_empty()) else {
            return;
        };
        let host_id = ep.remote_host_id.trim();
        if host_id.is_empty() {
            return;
        }
        let repo = KrpKnownHostRepository::new(self.factory.clone());
        let entry = KrpKnownHost {
            host_id: host_id.to_string(),
            name: if ep.host_name.trim().is_empty() {
                host_id.to_string()
            } else {
                ep.host_name.clone()
            },
            fingerprint: fingerprint.to_string(),
            pubkey_hex: pubkey_hex.to_string(),
            first_trusted_at: Utc::now(),
        };
        if repo.upsert(&entry).is_ok() {
            self.notify_catalog_changed();
        }
    }

    pub async fn krp_connect(&self, params: KrpConnectParams) -> Result<KrpFrameWsEndpoint, RuntimeError> {
        let sid = params.session_id;
        self.bridge.emit_event(AppEvent::SessionStateChanged {
            session_id: sid,
            protocol: "krp",
            state: RemoteSessionState::Connecting,
            disconnect_reason: 0,
            disconnect_label: None,
            message: None,
        });
        match self.krp.connect(params).await {
            Ok(ep) => {
                self.record_krp_known_host_if_present(&ep);
                self.bridge.emit_event(AppEvent::SessionStateChanged {
                    session_id: sid,
                    protocol: "krp",
                    state: RemoteSessionState::Connected,
                    disconnect_reason: 0,
                    disconnect_label: None,
                    message: Some(format!("{} · {}", ep.transport_label, ep.encryption_label)),
                });
                Ok(ep)
            }
            Err(e) => {
                if let KrpError::HostKeyChanged {
                    ref host_id,
                    ref old_fingerprint,
                    ref new_fingerprint,
                    ref message,
                } = e
                {
                    self.bridge.emit_event(AppEvent::KrpHostKeyChanged {
                        session_id: sid,
                        notice: KrpHostKeyChangedNotice {
                            host_id: host_id.clone(),
                            old_fingerprint: old_fingerprint.clone(),
                            new_fingerprint: new_fingerprint.clone(),
                            message: message.clone(),
                        },
                    });
                }
                self.bridge.emit_event(AppEvent::SessionStateChanged {
                    session_id: sid,
                    protocol: "krp",
                    state: RemoteSessionState::Failed,
                    disconnect_reason: 0,
                    disconnect_label: None,
                    message: Some(e.to_string()),
                });
                Err(RuntimeError::Krp(e))
            }
        }
    }

    /// 读取已存密码：主密码未解锁时严格报错拦截；若是跨机复制的不可解密 DPAPI 槽则降级返回 `None` 以便弹出交互式凭据窗，不砖死连接。
    fn try_get_password_or_prompt(&self, profile_id: &Uuid) -> Result<Option<String>, RuntimeError> {
        match self.vault.try_get_password(profile_id) {
            Ok(opt) => Ok(opt.map(|z| z.as_str().to_string())),
            Err(e) => {
                if self.vault.is_dpapi_unreadable() {
                    Ok(None)
                } else {
                    Err(e.into())
                }
            }
        }
    }

    fn try_get_relay_key_or_none(&self, relay_id: &Uuid) -> Result<Option<String>, RuntimeError> {
        match self.vault.try_get_relay_access_key(relay_id) {
            Ok(opt) => Ok(opt.map(|z| z.as_str().to_string())),
            Err(e) => {
                if self.vault.is_dpapi_unreadable() {
                    Ok(None)
                } else {
                    Err(e.into())
                }
            }
        }
    }

    /// 快速直连 / 局域网发现一键直连 KRP（在 Rust 侧按 `relay_id` 从 Vault 安全读取加密 Access Key）。
    pub async fn krp_quick_connect(
        &self,
        req: KrpQuickConnectRequest,
    ) -> Result<KrpFrameWsEndpoint, RuntimeError> {
        let relay = match req.relay_id {
            Some(rid) => SelfHostedRelayRepository::new(self.factory.clone())
                .get_all()?
                .into_iter()
                .find(|r| r.id == rid),
            None => None,
        };
        let relay_key = match &relay {
            Some(r) => self.try_get_relay_key_or_none(&r.id)?,
            None => None,
        };
        let fallback_port = req.port.filter(|&p| p > 0).unwrap_or(DEFAULT_KRP_PORT);
        let raw_target = req.direct_addr.as_deref().or(req.host.as_deref());
        let inferred_peer = raw_target.and_then(extract_pure_nine_digit_peer_code);
        let peer_code = req
            .peer_code
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or(inferred_peer);
        let direct_addr = raw_target.and_then(|raw| normalize_direct_krp_addr(raw, fallback_port));

        self.krp_connect(KrpConnectParams {
            session_id: req.session_id.unwrap_or_else(Uuid::new_v4),
            mode: req.mode,
            direct_addr,
            peer_code,
            relay_ws_url: relay.as_ref().map(|r| r.ws_url.clone()),
            relay_access_key: relay_key,
            relay_pubkey_hex: relay.as_ref().and_then(|r| r.server_pubkey_hex.clone()),
            relay_connection_mode: relay.as_ref().map(|r| r.connection_mode.clone()),
            password: req.password,
            target_fps: req.target_fps,
            enable_audio: req.enable_audio,
            prefer_yuv444: req.prefer_yuv444,
        })
        .await
    }

    /// 按服务器目录项一键连接 KRP（自动读取 Vault 凭据与自建中继 Access Key）。
    pub async fn krp_connect_server(
        &self,
        server_id: Uuid,
        session_id: Option<Uuid>,
    ) -> Result<KrpFrameWsEndpoint, RuntimeError> {
        let servers = ServerRepository::new(self.factory.clone()).get_all()?;
        let srv = servers
            .into_iter()
            .find(|s| s.id == server_id)
            .ok_or_else(|| RuntimeError::InvalidRequest("服务器不存在。".into()))?;
        let krp_opts: KrpServerOptions = srv
            .settings_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            .and_then(|v| v.get("krp").cloned())
            .and_then(|k| serde_json::from_value(k).ok())
            .unwrap_or_default();

        let password = match self.catalog.resolve_credential(&server_id)? {
            Some(rc) => self.try_get_password_or_prompt(&rc.profile.id)?,
            None => None,
        };

        let relay = match krp_opts.relay_id {
            Some(rid) => SelfHostedRelayRepository::new(self.factory.clone())
                .get_all()?
                .into_iter()
                .find(|r| r.id == rid),
            None => None,
        };
        let relay_key = match &relay {
            Some(r) => self.try_get_relay_key_or_none(&r.id)?,
            None => None,
        };

        let port = if srv.port > 0 { srv.port } else { DEFAULT_KRP_PORT };
        let inferred_peer = extract_pure_nine_digit_peer_code(&srv.host);
        let peer_code = krp_opts
            .peer_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or(inferred_peer);
        let direct_addr = if krp_opts.connection_mode != KrpConnectionMode::SelfHostedRelay {
            normalize_direct_krp_addr(&srv.host, port)
        } else {
            None
        };

        let _ = VirtualGroupRepository::new(self.factory.clone()).record_connection(&server_id, Some(0));
        self.krp_connect(KrpConnectParams {
            session_id: session_id.unwrap_or_else(Uuid::new_v4),
            mode: krp_opts.connection_mode,
            direct_addr,
            peer_code,
            relay_ws_url: relay.as_ref().map(|r| r.ws_url.clone()),
            relay_access_key: relay_key,
            relay_pubkey_hex: relay.as_ref().and_then(|r| r.server_pubkey_hex.clone()),
            relay_connection_mode: relay.as_ref().map(|r| r.connection_mode.clone()),
            password,
            target_fps: krp_opts.target_fps,
            enable_audio: krp_opts.enable_audio,
            prefer_yuv444: krp_opts.prefer_yuv444,
        })
        .await
    }

    pub fn krp_issue_ticket(&self, session_id: Uuid) -> Result<KrpFrameWsEndpoint, RuntimeError> {
        Ok(self.krp.issue_frame_ws_ticket(session_id)?)
    }

    pub async fn krp_subscribe_rgba_fallback(&self, session_id: Uuid) -> Result<(), RuntimeError> {
        Ok(self.krp.subscribe_rgba_fallback(session_id).await?)
    }

    pub async fn krp_switch_target(
        &self,
        session_id: Uuid,
        target_id: &str,
        max_fps: u32,
    ) -> Result<(), RuntimeError> {
        Ok(self.krp.switch_target(session_id, target_id, max_fps).await?)
    }

    pub fn krp_request_keyframe(&self, session_id: Uuid) -> Result<(), RuntimeError> {
        Ok(self.krp.request_keyframe(session_id)?)
    }

    pub async fn krp_set_cursor_capture(
        &self,
        session_id: Uuid,
        capture_cursor: bool,
    ) -> Result<(), RuntimeError> {
        Ok(self.krp.set_cursor_capture(session_id, capture_cursor).await?)
    }

    pub fn krp_send_pointer(
        &self,
        session_id: Uuid,
        relative: bool,
        buttons: u8,
        x_or_dx: i32,
        y_or_dy: i32,
    ) -> Result<(), RuntimeError> {
        Ok(self
            .krp
            .send_pointer(session_id, relative, buttons, x_or_dx, y_or_dy)?)
    }

    pub fn krp_send_hid_key(
        &self,
        session_id: Uuid,
        usb_hid_usage: u16,
        pressed: bool,
        modifiers: u8,
        lock_flags: u8,
    ) -> Result<(), RuntimeError> {
        Ok(self
            .krp
            .send_hid_key(session_id, usb_hid_usage, pressed, modifiers, lock_flags)?)
    }

    pub fn krp_send_wheel(
        &self,
        session_id: Uuid,
        line_units: bool,
        dx: f32,
        dy: f32,
    ) -> Result<(), RuntimeError> {
        Ok(self.krp.send_wheel(session_id, line_units, dx, dy)?)
    }

    pub fn krp_send_text_commit(&self, session_id: Uuid, text: &str) -> Result<(), RuntimeError> {
        Ok(self.krp.send_text_commit(session_id, text)?)
    }

    pub fn krp_release_all_inputs(&self, session_id: Uuid) -> Result<(), RuntimeError> {
        Ok(self.krp.release_all_inputs(session_id)?)
    }

    pub fn krp_get_input_diagnostics(
        &self,
        session_id: Uuid,
    ) -> Result<KrpInputDiagnosticsView, RuntimeError> {
        Ok(self.krp.get_input_diagnostics(session_id)?)
    }

    pub async fn krp_refresh_targets(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<KrpTargetView>, RuntimeError> {
        Ok(self.krp.refresh_targets(session_id).await?)
    }

    pub async fn krp_list_display_modes(
        &self,
        session_id: Uuid,
        target_id: Option<&str>,
    ) -> Result<KrpDisplayModesView, RuntimeError> {
        Ok(self.krp.list_display_modes(session_id, target_id).await?)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn krp_set_display_resolution(
        &self,
        session_id: Uuid,
        target_id: Option<&str>,
        width: u32,
        height: u32,
        hi_dpi: Option<bool>,
        permanent: bool,
        scale_percent: Option<u32>,
    ) -> Result<String, RuntimeError> {
        Ok(self
            .krp
            .set_display_resolution(
                session_id,
                target_id,
                width,
                height,
                hi_dpi,
                permanent,
                scale_percent,
            )
            .await?)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn krp_create_virtual_display(
        &self,
        session_id: Uuid,
        width: u32,
        height: u32,
        refresh_rate: u32,
        hi_dpi: bool,
        name: Option<String>,
        scale_percent: Option<u32>,
    ) -> Result<Vec<KrpTargetView>, RuntimeError> {
        Ok(self
            .krp
            .create_virtual_display(
                session_id,
                width,
                height,
                refresh_rate,
                hi_dpi,
                name,
                scale_percent,
            )
            .await?)
    }

    pub async fn krp_remove_virtual_display(
        &self,
        session_id: Uuid,
        target_id: &str,
    ) -> Result<Vec<KrpTargetView>, RuntimeError> {
        Ok(self.krp.remove_virtual_display(session_id, target_id).await?)
    }

    pub async fn krp_set_quality(
        &self,
        session_id: Uuid,
        preset: &str,
        max_fps: Option<u32>,
        max_height_px: Option<u32>,
        yuv444: Option<bool>,
    ) -> Result<(), RuntimeError> {
        Ok(self
            .krp
            .set_quality(session_id, preset, max_fps, max_height_px, yuv444)
            .await?)
    }

    pub async fn krp_send_key_combo(&self, session_id: Uuid, combo: &str) -> Result<String, RuntimeError> {
        Ok(self.krp.send_key_combo(session_id, combo).await?)
    }

    pub async fn krp_submit_dynamic_auth(
        &self,
        attempt_id: Option<&str>,
        host_id: Option<&str>,
        code: &str,
        trust_device: Option<bool>,
    ) -> Result<(), RuntimeError> {
        Ok(self
            .krp
            .submit_dynamic_auth_code(attempt_id, host_id, code, trust_device)
            .await?)
    }

    pub fn krp_cancel_dynamic_auth(&self, attempt_id: Option<&str>, host_id: Option<&str>) -> bool {
        self.krp.cancel_dynamic_auth_code(attempt_id, host_id)
    }

    pub async fn krp_push_local_clipboard(&self, session_id: Uuid) -> Result<bool, RuntimeError> {
        Ok(self.krp.push_local_clipboard(session_id).await?)
    }

    pub async fn krp_push_clipboard_text(
        &self,
        session_id: Uuid,
        text: &str,
    ) -> Result<bool, RuntimeError> {
        Ok(self.krp.push_clipboard_text(session_id, text).await?)
    }

    pub fn krp_frame_ws_port(&self) -> Option<u16> {
        self.krp.frame_ws_port()
    }

    pub fn krp_retrust_host_key(&self, host_id: &str) -> Result<(), RuntimeError> {
        self.delete_krp_known_host(host_id)
    }

    pub fn disconnect_krp(&self, session_id: Uuid) {
        self.krp.disconnect(session_id);
        self.bridge.emit_event(AppEvent::SessionStateChanged {
            session_id,
            protocol: "krp",
            state: RemoteSessionState::Disconnected,
            disconnect_reason: 0,
            disconnect_label: None,
            message: None,
        });
    }

    pub fn resolve_server_credential(&self, server_id: Uuid) -> Result<Option<ResolvedCredential>, RuntimeError> {
        Ok(self.catalog.resolve_credential(&server_id)?)
    }

    pub async fn probe_server_port(&self, host: &str, port: u16) -> PortProbeResult {
        self.catalog.probe_port(host, port).await
    }

    // =========================================================================
    // 3. 系统设置、UI 状态、AI 设置、快捷命令与审计日志
    // =========================================================================

    pub fn get_all_app_settings(&self) -> Result<HashMap<String, String>, RuntimeError> {
        Ok(SettingsRepository::new(self.factory.clone()).get_all_app_settings()?)
    }

    pub fn set_app_setting(&self, key: &str, value: &str) -> Result<(), RuntimeError> {
        SettingsRepository::new(self.factory.clone()).set_app_setting(key, value)?;
        if key == "ssh.dangerRules" {
            *self.custom_danger_cache.lock() = None;
        }
        self.bridge.emit_event(AppEvent::SettingsChanged {
            key: key.to_string(),
            value: value.to_string(),
        });
        Ok(())
    }

    pub fn get_ui_state(&self, key: &str) -> Result<Option<String>, RuntimeError> {
        Ok(SettingsRepository::new(self.factory.clone()).get_ui_state(key)?)
    }

    pub fn set_ui_state(&self, key: &str, value: &str) -> Result<(), RuntimeError> {
        SettingsRepository::new(self.factory.clone()).set_ui_state(key, value)?;
        Ok(())
    }

    pub fn get_ai_settings(&self) -> Result<Option<AiSettings>, RuntimeError> {
        let repo = SettingsRepository::new(self.factory.clone());
        Ok(AiSettingsStore::new(&repo).load()?)
    }

    pub fn save_ai_settings(&self, settings: &AiSettings) -> Result<(), RuntimeError> {
        let repo = SettingsRepository::new(self.factory.clone());
        AiSettingsStore::new(&repo).save(settings)?;
        let eff_ctx = settings.effective_context_window();
        for agent in self.ai_agents.lock().values() {
            agent.update_context_window(eff_ctx);
        }
        Ok(())
    }

    pub async fn list_ai_models(&self, base_url: &str, api_key: &str) -> Result<Vec<String>, RuntimeError> {
        list_models(base_url, api_key)
            .await
            .map_err(|e| RuntimeError::Ai(e.to_string()))
    }

    pub async fn test_ai_connection(&self, settings: &AiSettings) -> Result<String, RuntimeError> {
        let cfg = ChatCompletionConfig {
            base_url: settings.base_url.clone(),
            api_key: settings.api_key.clone(),
            model: settings.model.clone(),
            reasoning_effort: if settings.reasoning.trim().is_empty() {
                None
            } else {
                Some(settings.reasoning.clone())
            },
        };
        test_connection(&cfg)
            .await
            .map_err(|e| RuntimeError::Ai(e.to_string()))
    }

    pub fn list_quick_commands(&self, server_id: Option<Uuid>) -> Result<Vec<QuickCommand>, RuntimeError> {
        let repo = SettingsRepository::new(self.factory.clone());
        let mut list: Vec<QuickCommand> = repo
            .get_app_setting("ssh.quickCommands")?
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_else(default_global_quick_commands);
        list.retain(|q| q.server_id.is_none() || q.server_id == server_id);
        Ok(list)
    }

    pub fn save_quick_commands(&self, commands: &[QuickCommand]) -> Result<(), RuntimeError> {
        let repo = SettingsRepository::new(self.factory.clone());
        let raw = serde_json::to_string(commands)
            .map_err(|e| RuntimeError::InvalidRequest(e.to_string()))?;
        repo.set_app_setting("ssh.quickCommands", &raw)?;
        Ok(())
    }

    /// 增量新增或更新单条快捷命令（读取完整列表后合并，绝不覆盖其他服务器的专属命令）。
    pub fn upsert_quick_command(&self, cmd: QuickCommand) -> Result<Vec<QuickCommand>, RuntimeError> {
        let repo = SettingsRepository::new(self.factory.clone());
        let mut all: Vec<QuickCommand> = repo
            .get_app_setting("ssh.quickCommands")?
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_else(default_global_quick_commands);
        let server_id = cmd.server_id;
        if let Some(pos) = all.iter().position(|q| q.id == cmd.id) {
            all[pos] = cmd;
        } else {
            all.push(cmd);
        }
        let raw = serde_json::to_string(&all)
            .map_err(|e| RuntimeError::InvalidRequest(e.to_string()))?;
        repo.set_app_setting("ssh.quickCommands", &raw)?;
        all.retain(|q| q.server_id.is_none() || q.server_id == server_id);
        Ok(all)
    }

    /// 按 ID 删除单条快捷命令（保留其他服务器专属命令）。
    pub fn delete_quick_command(
        &self,
        id: &str,
        server_id: Option<Uuid>,
    ) -> Result<Vec<QuickCommand>, RuntimeError> {
        let repo = SettingsRepository::new(self.factory.clone());
        let mut all: Vec<QuickCommand> = repo
            .get_app_setting("ssh.quickCommands")?
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_else(default_global_quick_commands);
        let parsed_id = Uuid::parse_str(id.trim()).ok();
        all.retain(|q| match parsed_id {
            Some(uid) => q.id != uid,
            None => q.id.to_string() != id.trim(),
        });
        let raw = serde_json::to_string(&all)
            .map_err(|e| RuntimeError::InvalidRequest(e.to_string()))?;
        repo.set_app_setting("ssh.quickCommands", &raw)?;
        all.retain(|q| q.server_id.is_none() || q.server_id == server_id);
        Ok(all)
    }

    pub fn validate_danger_regex(&self, pattern: &str) -> Result<(), RuntimeError> {
        validate_danger_regex(pattern).map_err(RuntimeError::InvalidRequest)
    }

    pub fn list_audit_events(&self, limit: usize) -> Result<Vec<AuditEventRecord>, RuntimeError> {
        Ok(self.audit().list_recent(limit.clamp(1, 500))?)
    }

    // =========================================================================
    // 4. 导入导出（RDG / CSV / JSON / .rdp / 偏好包 / .deskhubbk 迁移包）
    // =========================================================================

    pub fn import_rdg_file(
        &self,
        path: &Path,
        target_parent_group_id: Option<Uuid>,
    ) -> Result<RdgImportReport, RuntimeError> {
        let report = import_rdg(&self.factory, &self.vault, path, target_parent_group_id)
            .map_err(|e| RuntimeError::ImportExport(e.to_string()))?;
        self.notify_catalog_changed();
        Ok(report)
    }

    pub fn export_servers_csv_text(&self) -> Result<String, RuntimeError> {
        export_servers_csv(&self.factory).map_err(|e| RuntimeError::ImportExport(e.to_string()))
    }

    pub fn export_servers_json_text(&self) -> Result<String, RuntimeError> {
        export_servers_json(&self.factory).map_err(|e| RuntimeError::ImportExport(e.to_string()))
    }

    pub fn import_servers_json_text(
        &self,
        raw: &str,
        policy: DuplicatePolicy,
    ) -> Result<ImportSummary, RuntimeError> {
        let report = import_servers_json(&self.factory, raw, policy)
            .map_err(|e| RuntimeError::ImportExport(e.to_string()))?;
        self.notify_catalog_changed();
        Ok(report)
    }

    pub fn import_servers_csv_text(
        &self,
        raw: &str,
        policy: DuplicatePolicy,
    ) -> Result<ImportSummary, RuntimeError> {
        let report = import_servers_csv(&self.factory, raw, policy)
            .map_err(|e| RuntimeError::ImportExport(e.to_string()))?;
        self.notify_catalog_changed();
        Ok(report)
    }

    pub fn preview_servers_import_text(
        &self,
        raw: &str,
        is_csv: bool,
    ) -> Result<ImportPreview, RuntimeError> {
        preview_servers_import(&self.factory, raw, is_csv)
            .map_err(|e| RuntimeError::ImportExport(e.to_string()))
    }

    pub fn list_builtin_danger_rules(&self) -> Vec<CustomDangerRule> {
        deskhub_ssh::builtin_danger_rules_summary()
            .into_iter()
            .enumerate()
            .map(|(idx, (name, pattern, desc, critical))| CustomDangerRule {
                id: format!("builtin-{idx}"),
                name: name.to_string(),
                pattern: pattern.to_string(),
                description: desc.to_string(),
                critical,
                enabled: true,
            })
            .collect()
    }

    pub fn export_server_rdp_file(&self, server_id: Uuid, path: &Path) -> Result<(), RuntimeError> {
        let servers = ServerRepository::new(self.factory.clone()).get_all()?;
        let srv = servers
            .into_iter()
            .find(|s| s.id == server_id)
            .ok_or_else(|| RuntimeError::InvalidRequest("服务器不存在。".into()))?;
        let settings = ServerSettings::parse(srv.settings_json.as_deref());
        let cred = self.catalog.resolve_credential(&server_id)?;
        let gw = match srv.gateway_profile_id {
            Some(gid) => GatewayProfileRepository::new(self.factory.clone())
                .get_all()?
                .into_iter()
                .find(|g| g.id == gid),
            None => None,
        };
        let content = build_rdp_file_content(
            &srv,
            &settings,
            cred.as_ref().map(|c| c.profile.username.as_str()),
            cred.as_ref().and_then(|c| c.profile.domain.as_deref()),
            gw.as_ref().map(|g| g.hostname.as_str()),
            gw.as_ref().map(|g| g.port),
        );
        std::fs::write(path, content).map_err(|e| RuntimeError::ImportExport(e.to_string()))?;
        Ok(())
    }

    pub fn export_preferences_file(&self, path: &Path) -> Result<usize, RuntimeError> {
        let repo = SettingsRepository::new(self.factory.clone());
        export_preferences(&repo, path).map_err(|e| RuntimeError::ImportExport(e.to_string()))
    }

    pub fn import_preferences_file(&self, path: &Path) -> Result<PreferencesImportResult, RuntimeError> {
        let repo = SettingsRepository::new(self.factory.clone());
        import_preferences(&repo, path).map_err(|e| RuntimeError::ImportExport(e.to_string()))
    }

    pub fn export_migration_package(&self, path: &Path) -> Result<MigrationManifest, RuntimeError> {
        MigrationPackageService::new(self.factory.clone())
            .export(path)
            .map_err(|e| RuntimeError::ImportExport(e.to_string()))
    }

    pub fn import_migration_package(
        &self,
        path: &Path,
        master_password: Option<String>,
    ) -> Result<MigrationImportReport, RuntimeError> {
        let unlock_pw = master_password.clone();
        let res = MigrationPackageService::new(self.factory.clone())
            .import(path, move || master_password.clone())
            .map_err(|e| RuntimeError::ImportExport(e.to_string()))?;
        *self.custom_danger_cache.lock() = None;
        let mut st = self.vault.reload()?;
        if st == VaultStatus::Locked
            && let Some(pw) = unlock_pw.as_deref().filter(|s| !s.is_empty())
            && self.vault.unlock(pw).is_ok()
        {
            st = self.vault.status();
        }
        self.bridge.emit_event(AppEvent::VaultStatusChanged { status: st });
        self.notify_catalog_changed();
        Ok(res)
    }

    // =========================================================================
    // 5. 统一连接入口、批量并发连接、RDP / SSH 生命周期
    // =========================================================================

    pub fn connect_server(
        &self,
        server_id: Uuid,
        width: u32,
        height: u32,
        cols: u32,
        rows: u32,
    ) -> Result<ConnectedSessionDescriptor, RuntimeError> {
        let servers = ServerRepository::new(self.factory.clone()).get_all()?;
        let srv = servers
            .into_iter()
            .find(|s| s.id == server_id)
            .ok_or_else(|| RuntimeError::InvalidRequest("服务器不存在。".into()))?;
        let settings = ServerSettings::parse(srv.settings_json.as_deref());
        let resolved_cred = self.catalog.resolve_credential(&server_id)?;
        let password = match &resolved_cred {
            Some(rc) => self.try_get_password_or_prompt(&rc.profile.id)?,
            None => None,
        };
        let gateway = match srv.gateway_profile_id {
            Some(gid) => GatewayProfileRepository::new(self.factory.clone())
                .get_all()?
                .into_iter()
                .find(|g| g.id == gid),
            None => None,
        };
        let (gw_username, gw_domain, gw_password) = match gateway.as_ref().and_then(|g| g.credential_profile_id) {
            Some(gw_cid) => {
                let gw_cred = CredentialProfileRepository::new(self.factory.clone())
                    .get_all()?
                    .into_iter()
                    .find(|c| c.id == gw_cid);
                let gw_pw = match &gw_cred {
                    Some(c) => self.try_get_password_or_prompt(&c.id)?,
                    None => None,
                };
                (
                    gw_cred.as_ref().map(|c| c.username.clone()),
                    gw_cred.as_ref().and_then(|c| c.domain.clone()),
                    gw_pw,
                )
            }
            None => (None, None, None),
        };

        let _ = VirtualGroupRepository::new(self.factory.clone()).record_connection(&server_id, Some(0));
        self.audit().record("session.connect", Some(&server_id.to_string()), "ok", None);

        match srv.effective_protocol() {
            ConnectionProtocol::Rdp | ConnectionProtocol::Auto => {
                let (eff_w, eff_h) = match settings.resolution_mode {
                    ResolutionMode::Fixed => (
                        settings.fixed_width.max(640),
                        settings.fixed_height.max(480),
                    ),
                    _ => (width.max(640), height.max(480)),
                };
                let sid = self.start_rdp_internal(
                    RdpConnectConfig {
                        session_id: Uuid::new_v4(),
                        title: srv.name.clone(),
                        host: srv.host.clone(),
                        port: srv.port,
                        username: resolved_cred.as_ref().map(|c| c.profile.username.clone()),
                        domain: resolved_cred.as_ref().and_then(|c| c.profile.domain.clone()),
                        password,
                        width: eff_w,
                        height: eff_h,
                        settings: settings.clone(),
                        gateway_hostname: gateway.as_ref().map(|g| g.hostname.clone()),
                        gateway_port: gateway.as_ref().map(|g| g.port).unwrap_or(443),
                        gateway_username: gw_username,
                        gateway_domain: gw_domain,
                        gateway_password: gw_password,
                        ignore_certificate: true,
                    },
                    Some(server_id),
                )?;
                Ok(ConnectedSessionDescriptor {
                    session_id: sid,
                    server_id: Some(server_id),
                    title: srv.name,
                    host: srv.host,
                    port: srv.port,
                    protocol: "rdp",
                    color_tag: settings.color_tag,
                })
            }
            ConnectionProtocol::Ssh => {
                let username = resolved_cred
                    .as_ref()
                    .map(|c| c.profile.username.clone())
                    .unwrap_or_else(|| "root".to_string());
                let key_path = resolved_cred
                    .as_ref()
                    .filter(|c| c.profile.auth_type == SshAuthType::PrivateKey)
                    .and_then(|c| c.profile.key_path.clone());
                let (pw_opt, passphrase_opt) = if key_path.is_some() {
                    (None, password)
                } else {
                    (password, None)
                };
                let sid = self.start_ssh_internal(
                    SshConnectRequest {
                        session_id: Uuid::new_v4(),
                        title: srv.name.clone(),
                        host: srv.host.clone(),
                        port: srv.port,
                        username,
                        password: pw_opt,
                        private_key_path: key_path,
                        passphrase: passphrase_opt,
                        cols: cols.max(40),
                        rows: rows.max(12),
                    },
                    Some(server_id),
                );
                Ok(ConnectedSessionDescriptor {
                    session_id: sid,
                    server_id: Some(server_id),
                    title: srv.name,
                    host: srv.host,
                    port: srv.port,
                    protocol: "ssh",
                    color_tag: settings.color_tag,
                })
            }
            ConnectionProtocol::Krp => Err(RuntimeError::InvalidRequest(
                "KRP 协议连接请使用专用 KRP 会话入口（krp_connect_server / krp_quick_connect）。".into(),
            )),
        }
    }

    /// 批量并发连接多台服务器（受 `concurrency` 1–20 信号量限流，不阻塞主线程）。
    pub async fn batch_connect_servers(
        self: &Arc<Self>,
        server_ids: Vec<Uuid>,
        concurrency: usize,
        width: u32,
        height: u32,
    ) -> Vec<Result<ConnectedSessionDescriptor, String>> {
        let sem = Arc::new(Semaphore::new(concurrency.clamp(1, 20)));
        let mut tasks = Vec::with_capacity(server_ids.len());
        for sid in server_ids {
            let rt = self.clone();
            let sem_c = sem.clone();
            tasks.push(tokio::spawn(async move {
                let _permit = sem_c.acquire().await.ok();
                tokio::task::spawn_blocking(move || {
                    rt.connect_server(sid, width, height, 100, 30)
                        .map_err(|e| e.to_string())
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string()))
            }));
        }
        let mut results = Vec::with_capacity(tasks.len());
        for t in tasks {
            match t.await {
                Ok(r) => results.push(r),
                Err(e) => results.push(Err(e.to_string())),
            }
        }
        results
    }

    pub fn start_rdp(&self, config: RdpConnectConfig) -> Result<Uuid, RuntimeError> {
        self.start_rdp_internal(config, None)
    }

    fn start_rdp_internal(
        &self,
        config: RdpConnectConfig,
        server_id: Option<Uuid>,
    ) -> Result<Uuid, RuntimeError> {
        let sid = config.session_id;
        if let Some(cancel) = self.reconnect_cancels.lock().remove(&sid) {
            cancel.store(true, Ordering::Relaxed);
        }
        self.cancel_pending_rdp_auth(sid);
        let next_gen = {
            let mut map = self.rdp_meta.lock();
            let prev = map.get(&sid);
            let gen_num = prev.map(|m| m.generation.saturating_add(1)).unwrap_or(1);
            let eff_server_id = server_id.or_else(|| prev.and_then(|m| m.server_id));
            map.insert(
                sid,
                RdpSessionMeta {
                    config: config.clone(),
                    server_id: eff_server_id,
                    generation: gen_num,
                    reconnect_attempt: 0,
                    reconnect_paused: false,
                    last_state: RemoteSessionState::Connecting,
                    last_disconnect_at: None,
                    last_disconnect_reason: 0,
                    last_auth_failed: false,
                    connected_once: false,
                },
            );
            gen_num
        };
        let handle = self
            .rdp_backend
            .connect(config, self.sinks_for_generation(next_gen))?;
        let old = self.rdp_sessions.lock().insert(sid, handle);
        if let Some(old) = old {
            old.disconnect();
        }
        Ok(sid)
    }

    fn cancel_pending_rdp_auth(&self, session_id: Uuid) {
        let cancelled: Vec<PendingRdpAuthContext> = {
            let mut map = self.pending_rdp_auth.lock();
            let ids: Vec<Uuid> = map
                .iter()
                .filter(|(_, ctx)| ctx.session_id == session_id)
                .map(|(id, _)| *id)
                .collect();
            ids.into_iter().filter_map(|id| map.remove(&id)).collect()
        };
        for ctx in cancelled {
            if let Some(tx) = ctx.tx.lock().take() {
                let _ = tx.send(None);
            }
        }
    }

    fn cancel_pending_ssh_auth(&self, session_id: Uuid) {
        let cancelled: Vec<PendingSshAuthContext> = {
            let mut map = self.pending_ssh_auth.lock();
            let ids: Vec<Uuid> = map
                .iter()
                .filter(|(_, ctx)| ctx.session_id == session_id)
                .map(|(id, _)| *id)
                .collect();
            ids.into_iter().filter_map(|id| map.remove(&id)).collect()
        };
        for ctx in cancelled {
            if let Some(tx) = ctx.tx.lock().take() {
                let _ = tx.send(None);
            }
        }
    }

    /// 检查给定凭据档案是否被除 `only_server_id` 外的其他服务器、网关、分组默认或全局默认引用。
    fn is_credential_shared_outside_server(&self, cred_id: Uuid, only_server_id: Uuid) -> bool {
        if let Ok(servers) = ServerRepository::new(self.factory.clone()).get_all()
            && servers
                .iter()
                .any(|s| s.id != only_server_id && s.credential_profile_id == Some(cred_id))
        {
            return true;
        }
        if let Ok(gateways) = GatewayProfileRepository::new(self.factory.clone()).get_all()
            && gateways
                .iter()
                .any(|g| g.credential_profile_id == Some(cred_id))
        {
            return true;
        }
        if let Ok(groups) = ServerGroupRepository::new(self.factory.clone()).get_all() {
            for g in groups {
                if let Some(raw) = g.settings_json.as_deref()
                    && let Ok(val) = serde_json::from_str::<serde_json::Value>(raw)
                {
                    let gid = val
                        .get("credentialProfileId")
                        .or_else(|| val.get("CredentialProfileId"))
                        .and_then(|v| v.as_str())
                        .and_then(|s| Uuid::parse_str(s.trim()).ok());
                    if gid == Some(cred_id) {
                        return true;
                    }
                }
            }
        }
        if let Ok(Some(def_raw)) =
            SettingsRepository::new(self.factory.clone()).get_app_setting("credentials.defaultProfileId")
            && Uuid::parse_str(def_raw.trim().trim_matches('"')).ok() == Some(cred_id)
        {
            return true;
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    fn persist_server_credential(
        &self,
        server_id: Uuid,
        username: &str,
        domain: Option<&str>,
        auth_type: SshAuthType,
        key_path: Option<&str>,
        password: &str,
    ) -> Result<(), RuntimeError> {
        let trimmed_user = username.trim();
        if trimmed_user.is_empty() {
            return Ok(());
        }
        let srv_repo = ServerRepository::new(self.factory.clone());
        let Some(mut srv) = srv_repo
            .get_all()?
            .into_iter()
            .find(|s| s.id == server_id)
        else {
            return Ok(());
        };
        let norm_domain = domain
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let norm_key = key_path
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let existing_cred = srv.credential_profile_id.and_then(|cid| {
            CredentialProfileRepository::new(self.factory.clone())
                .get_all()
                .ok()
                .and_then(|list| list.into_iter().find(|c| c.id == cid))
        });

        // 安全隔离：若旧凭据档案被多台服务器/分组/网关/全局默认共享，绝不原地覆写，改为该服务器新建专属档案！
        let can_update_in_place = existing_cred
            .as_ref()
            .is_some_and(|c| !self.is_credential_shared_outside_server(c.id, server_id));

        let cred_id = if can_update_in_place && let Some(existing) = existing_cred {
            self.upsert_credential(UpsertCredentialRequest {
                id: Some(existing.id),
                name: existing.name,
                username: trimmed_user.to_string(),
                domain: norm_domain,
                auth_type,
                key_path: norm_key,
                password: if password.is_empty() {
                    None
                } else {
                    Some(password.to_string())
                },
                clear_password: password.is_empty(),
            })?
        } else {
            self.upsert_credential(UpsertCredentialRequest {
                id: None,
                name: format!("{} ({})", srv.name, trimmed_user),
                username: trimmed_user.to_string(),
                domain: norm_domain,
                auth_type,
                key_path: norm_key,
                password: if password.is_empty() {
                    None
                } else {
                    Some(password.to_string())
                },
                clear_password: false,
            })?
        };
        if srv.credential_profile_id != Some(cred_id) {
            srv.credential_profile_id = Some(cred_id);
            srv_repo.update(&srv)?;
            self.notify_catalog_changed();
        }
        Ok(())
    }

    /// 响应交互式 RDP NLA / 网关凭据弹窗（支持空密码；若用户勾选保存则加密落盘并绑定服务器）。
    pub fn resolve_rdp_auth(
        &self,
        prompt_id: Uuid,
        accept: bool,
        username: Option<String>,
        domain: Option<String>,
        password: Option<String>,
        save_for_server_id: Option<Uuid>,
    ) -> Result<(), RuntimeError> {
        let Some(ctx) = self.pending_rdp_auth.lock().remove(&prompt_id) else {
            return Ok(());
        };
        if !accept {
            if let Some(tx) = ctx.tx.lock().take() {
                let _ = tx.send(None);
            }
            return Ok(());
        }
        let u = username.unwrap_or_default().trim().to_string();
        let d = domain.unwrap_or_default().trim().to_string();
        let p = password.unwrap_or_default();

        // 先唤醒阻塞中的 FreeRDP OS 线程，再按需持久化凭据（不卡连接建立）
        if let Some(tx) = ctx.tx.lock().take() {
            let _ = tx.send(Some(RdpAuthResponse {
                username: u.clone(),
                domain: d.clone(),
                password: p.clone(),
            }));
        }

        if let Some(srv_id) = save_for_server_id
            && !ctx.is_gateway
            && !u.is_empty()
        {
            self.persist_server_credential(
                srv_id,
                &u,
                Some(&d),
                SshAuthType::Password,
                None,
                &p,
            )?;
        }
        Ok(())
    }

    /// 使用新凭据原地重连既有 RDP 会话（同时支持主机凭据与 RD 网关凭据）。
    #[allow(clippy::too_many_arguments)]
    pub fn rdp_reconnect_with_credentials(
        &self,
        session_id: Uuid,
        username: String,
        domain: Option<String>,
        password: String,
        save_for_server_id: Option<Uuid>,
        is_gateway: Option<bool>,
    ) -> Result<(), RuntimeError> {
        let (mut cfg, srv_id) = self
            .rdp_meta
            .lock()
            .get(&session_id)
            .map(|m| (m.config.clone(), m.server_id))
            .ok_or(RuntimeError::SessionNotFound(session_id))?;
        let trimmed_user = username.trim().to_string();
        let norm_domain = domain
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let gateway_mode = is_gateway.unwrap_or(false);
        if gateway_mode {
            cfg.gateway_username = if trimmed_user.is_empty() {
                None
            } else {
                Some(trimmed_user.clone())
            };
            cfg.gateway_domain = norm_domain.clone();
            cfg.gateway_password = Some(password.clone());
        } else {
            cfg.username = if trimmed_user.is_empty() {
                None
            } else {
                Some(trimmed_user.clone())
            };
            cfg.domain = norm_domain.clone();
            cfg.password = Some(password.clone());
        }

        if let Some(target_srv) = save_for_server_id
            && !gateway_mode
            && !trimmed_user.is_empty()
        {
            self.persist_server_credential(
                target_srv,
                &trimmed_user,
                norm_domain.as_deref(),
                SshAuthType::Password,
                None,
                &password,
            )?;
        }

        self.start_rdp_internal(cfg, srv_id)?;
        Ok(())
    }

    /// 按既有 `session_id` 与解密配置原地发起 RDP 重连（同时支持主窗口与已拆出独立窗口）。
    pub fn rdp_reconnect_now(&self, session_id: Uuid) -> Result<(), RuntimeError> {
        let (cfg, srv_id) = self
            .rdp_meta
            .lock()
            .get(&session_id)
            .map(|m| (m.config.clone(), m.server_id))
            .ok_or(RuntimeError::SessionNotFound(session_id))?;
        self.start_rdp_internal(cfg, srv_id)?;
        Ok(())
    }

    pub fn rdp_set_reconnect_paused(&self, session_id: Uuid, paused: bool) {
        if paused {
            if let Some(meta) = self.rdp_meta.lock().get_mut(&session_id) {
                meta.reconnect_paused = true;
            }
            if let Some(cancel) = self.reconnect_cancels.lock().remove(&session_id) {
                cancel.store(true, Ordering::Relaxed);
            }
            return;
        }

        let sinks = self.sinks();
        let policy = sinks.load_reconnect_policy();
        let to_schedule = {
            let mut map = self.rdp_meta.lock();
            if let Some(meta) = map.get_mut(&session_id) {
                meta.reconnect_paused = false;
                // 红线 #10：若上次断开属主动断开/被踢出/注销或认证失败，恢复自动重连不得私自重新拉起循环
                let suppressed = meta.last_auth_failed
                    || (meta.last_disconnect_reason > 0
                        && suppress_auto_reconnect(meta.last_disconnect_reason));
                if policy.enabled
                    && !suppressed
                    && matches!(
                        meta.last_state,
                        RemoteSessionState::Disconnected | RemoteSessionState::Failed
                    )
                {
                    let attempt = meta.reconnect_attempt.max(1);
                    if attempt <= policy.max_attempts {
                        meta.reconnect_attempt = attempt;
                        let delay = Duration::from_millis(
                            policy.delay_for_attempt(attempt.saturating_sub(1)),
                        );
                        Some((
                            meta.config.clone(),
                            meta.generation,
                            attempt,
                            policy.max_attempts,
                            delay,
                        ))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };

        if let Some((cfg, scheduled_gen, attempt, max_attempts, delay)) = to_schedule {
            sinks.spawn_rdp_reconnect_timer(
                session_id,
                cfg,
                scheduled_gen,
                attempt,
                max_attempts,
                delay,
            );
        }
    }

    pub fn rdp_mouse(&self, session_id: Uuid, flags: u16, x: u16, y: u16) -> Result<(), RuntimeError> {
        let handle = self
            .rdp_sessions
            .lock()
            .get(&session_id)
            .cloned()
            .ok_or(RuntimeError::SessionNotFound(session_id))?;
        handle.send_mouse(flags, x, y)?;
        Ok(())
    }

    pub fn rdp_key(&self, session_id: Uuid, flags: u16, scancode: u16) -> Result<(), RuntimeError> {
        let handle = self
            .rdp_sessions
            .lock()
            .get(&session_id)
            .cloned()
            .ok_or(RuntimeError::SessionNotFound(session_id))?;
        handle.send_key(flags, scancode)?;
        Ok(())
    }

    pub fn rdp_unicode(&self, session_id: Uuid, flags: u16, codepoint: u16) -> Result<(), RuntimeError> {
        let handle = self
            .rdp_sessions
            .lock()
            .get(&session_id)
            .cloned()
            .ok_or(RuntimeError::SessionNotFound(session_id))?;
        handle.send_unicode(flags, codepoint)?;
        Ok(())
    }

    pub fn rdp_resize(
        &self,
        session_id: Uuid,
        width: u32,
        height: u32,
        desktop_scale: u32,
    ) -> Result<(), RuntimeError> {
        // 固定分辨率模式不响应前端画布尺寸变化（保留用户设定的固定桌面分辨率）
        if self
            .rdp_meta
            .lock()
            .get(&session_id)
            .is_some_and(|m| m.config.settings.resolution_mode == ResolutionMode::Fixed)
        {
            return Ok(());
        }
        let handle = self
            .rdp_sessions
            .lock()
            .get(&session_id)
            .cloned()
            .ok_or(RuntimeError::SessionNotFound(session_id))?;
        handle.request_resize(width, height, desktop_scale)?;
        Ok(())
    }

    /// 主动将当前 FreeRDP 3 完整桌面缓冲推送至前端二进制帧通道（消除拆出独立窗口或切换标签后的首帧黑屏）。
    pub fn rdp_request_full_frame(&self, session_id: Uuid) -> Result<(), RuntimeError> {
        let handle = self
            .rdp_sessions
            .lock()
            .get(&session_id)
            .cloned()
            .ok_or(RuntimeError::SessionNotFound(session_id))?;
        let (width, height, rgba) = handle.capture_rgba()?;
        self.bridge.emit_rdp_frame(DirtyRectFrame {
            session_id,
            x: 0,
            y: 0,
            width,
            height,
            rgba: rgba.into(),
        });
        Ok(())
    }

    pub fn rdp_sync_local_clipboard(
        &self,
        session_id: Uuid,
        only_if_changed: bool,
    ) -> Result<String, RuntimeError> {
        let handle = self
            .rdp_sessions
            .lock()
            .get(&session_id)
            .cloned()
            .ok_or(RuntimeError::SessionNotFound(session_id))?;

        #[cfg(target_os = "windows")]
        {
            // Windows 原生 CLIPRDR 引擎基于 AddClipboardFormatListener + WM_RENDERFORMAT +
            // OLE IDataObject/IStream 全自动双向同步文本、图片、富文本及文件/文件夹；
            // 内部自动检测剪贴板归属，绝不覆盖远端刚复制的内容。
            let _ = only_if_changed;
            handle.sync_local_clipboard()?;
            Ok("native".to_string())
        }

        #[cfg(not(target_os = "windows"))]
        {
            let mut cb = arboard::Clipboard::new().map_err(|e| RuntimeError::Clipboard(e.to_string()))?;

            // 1. 优先尝试同步文本剪贴板
            if let Ok(text) = cb.get_text()
                && !text.is_empty()
            {
                let digest = deskhub_krp::ClipboardLoopGuard::hash_text(&text);
                if only_if_changed
                    && self
                        .last_rdp_clipboard
                        .lock()
                        .get(&session_id)
                        .is_some_and(|prev| prev == &digest)
                {
                    return Ok("unchanged".to_string());
                }
                handle.set_clipboard_text(&text)?;
                self.last_rdp_clipboard.lock().insert(session_id, digest);
                return Ok("text".to_string());
            }

            // 2. 非文本时尝试同步图片剪贴板（CF_DIB 32bpp，无缝支持截图/微信/浏览器复制图片）
            if let Ok(img) = cb.get_image()
                && img.width > 0
                && img.height > 0
                && img.width <= 8192
                && img.height <= 8192
            {
                let w = img.width as u32;
                let h = img.height as u32;
                let expected = (w as usize)
                    .checked_mul(h as usize)
                    .and_then(|n| n.checked_mul(4))
                    .unwrap_or(usize::MAX);
                if expected <= 60 * 1024 * 1024 && img.bytes.len() == expected {
                    let digest = deskhub_krp::ClipboardLoopGuard::hash_rgba(w, h, &img.bytes);
                    if only_if_changed
                        && self
                            .last_rdp_clipboard
                            .lock()
                            .get(&session_id)
                            .is_some_and(|prev| prev == &digest)
                    {
                        return Ok("unchanged".to_string());
                    }
                    handle.set_clipboard_rgba(w, h, &img.bytes)?;
                    self.last_rdp_clipboard.lock().insert(session_id, digest);
                    return Ok("image".to_string());
                }
            }

            // 3. 剪贴板为空或为文件/自定义格式时安静跳过，绝不弹出英文 arboard 报错
            Ok("empty".to_string())
        }
    }

    /// 浏览器 Web 模式专用：将浏览器剪贴板文本直接注入远端 RDP 会话。
    pub fn rdp_push_clipboard_text(
        &self,
        session_id: Uuid,
        text: &str,
    ) -> Result<(), RuntimeError> {
        let handle = self
            .rdp_sessions
            .lock()
            .get(&session_id)
            .cloned()
            .ok_or(RuntimeError::SessionNotFound(session_id))?;
        handle.set_clipboard_text(text)?;
        let digest = deskhub_krp::ClipboardLoopGuard::hash_text(text);
        self.last_rdp_clipboard.lock().insert(session_id, digest);
        Ok(())
    }

    /// 截取 RDP 远端全帧 PNG 保存至便携目录 `screenshots/`（不再依赖脆弱的 Win32 PrintWindow）。
    pub fn rdp_save_screenshot(&self, session_id: Uuid) -> Result<PathBuf, RuntimeError> {
        let handle = self
            .rdp_sessions
            .lock()
            .get(&session_id)
            .cloned()
            .ok_or(RuntimeError::SessionNotFound(session_id))?;
        let png_bytes = handle.capture_png()?;
        let title = self
            .rdp_meta
            .lock()
            .get(&session_id)
            .map(|m| m.config.title.clone())
            .unwrap_or_else(|| "rdp".into());
        let safe_title: String = title
            .chars()
            .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .take(40)
            .collect();
        let shots_dir = self
            .data_dir()
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("screenshots");
        std::fs::create_dir_all(&shots_dir)
            .map_err(|e| RuntimeError::InvalidRequest(format!("创建截图目录失败：{e}")))?;
        let out_path = shots_dir.join(format!(
            "{safe_title}-{}.png",
            Utc::now().format("%Y%m%d-%H%M%S")
        ));
        std::fs::write(&out_path, png_bytes)
            .map_err(|e| RuntimeError::InvalidRequest(format!("保存截图失败：{e}")))?;
        Ok(out_path)
    }

    /// 红线 #14：远程快捷维护动作（安全界面 Ctrl+Alt+End / 任务管理器 / Win+R 修复剪贴板或重启资源管理器）。
    pub fn rdp_send_maintenance(
        &self,
        session_id: Uuid,
        action: RdpMaintenanceAction,
    ) -> Result<(), RuntimeError> {
        let handle = self
            .rdp_sessions
            .lock()
            .get(&session_id)
            .cloned()
            .ok_or(RuntimeError::SessionNotFound(session_id))?;

        let send_seq = |seq: &[(u16, bool, bool)]| -> Result<(), RuntimeError> {
            for &(code, ext, release) in seq {
                let mut flags: u16 = if release { 0x8000 } else { 0x0000 };
                if ext {
                    flags |= 0x0100;
                }
                handle.send_key(flags, code)?;
            }
            Ok(())
        };

        match action {
            RdpMaintenanceAction::SecurityScreen => send_seq(&security_screen_events())?,
            RdpMaintenanceAction::TaskManager => send_seq(&task_manager_events())?,
            RdpMaintenanceAction::RepairClipboard | RdpMaintenanceAction::RestartExplorer => {
                let cmd = build_compact_launch_command(action).unwrap_or_default();
                // Win+R (Left Win = 0x5B extended, R = 0x13)
                send_seq(&[(0x5B, true, false), (0x13, false, false), (0x13, false, true), (0x5B, true, true)])?;
                std::thread::sleep(Duration::from_millis(350));
                for u in cmd.encode_utf16() {
                    handle.send_unicode(0x0000, u)?;
                    handle.send_unicode(0x8000, u)?;
                }
                // Enter = 0x1C
                send_seq(&[(0x1C, false, false), (0x1C, false, true)])?;
            }
        }
        Ok(())
    }

    /// 兜底逃生舱：外部拉起系统 `mstsc.exe` 打开指定服务器。
    pub fn open_external_mstsc(&self, server_id: Uuid) -> Result<(), RuntimeError> {
        let temp_rdp = std::env::temp_dir().join(format!("deskhub-{}.rdp", server_id.simple()));
        self.export_server_rdp_file(server_id, &temp_rdp)?;
        deskhub_win32::launch_external_mstsc(&temp_rdp.to_string_lossy(), true)
            .map_err(|e| RuntimeError::InvalidRequest(format!("启动 mstsc.exe 失败：{e}")))?;
        Ok(())
    }

    pub fn disconnect_rdp(&self, session_id: Uuid) {
        if let Some(cancel) = self.reconnect_cancels.lock().remove(&session_id) {
            cancel.store(true, Ordering::Relaxed);
        }
        self.cancel_pending_rdp_auth(session_id);
        self.rdp_meta.lock().remove(&session_id);
        self.last_rdp_clipboard.lock().remove(&session_id);
        let handle = self.rdp_sessions.lock().remove(&session_id);
        if let Some(handle) = handle {
            handle.disconnect();
        }
    }

    pub fn start_ssh(&self, req: SshConnectRequest) -> Uuid {
        self.start_ssh_internal(req, None)
    }

    fn start_ssh_internal(&self, req: SshConnectRequest, server_id: Option<Uuid>) -> Uuid {
        let sid = req.session_id;
        let title = req.title.clone();
        self.cancel_pending_ssh_auth(sid);
        {
            let mut map = self.ssh_meta.lock();
            let eff_srv = server_id.or_else(|| map.get(&sid).and_then(|m| m.server_id));
            map.insert(
                sid,
                SshSessionMeta {
                    request: req.clone(),
                    server_id: eff_srv,
                    cwd: "~".into(),
                    host_info: None,
                    scrollback: String::new(),
                    connected_once: false,
                    user_disconnected: false,
                    last_disconnect_at: None,
                },
            );
        }
        self.ssh_titles.lock().insert(sid, title);
        self.ssh_line_buffers.lock().insert(sid, String::new());
        let handle = spawn_ssh_session(req, self.sinks());
        let old = self.ssh_sessions.lock().insert(sid, handle);
        if let Some(old) = old {
            old.disconnect();
        }
        sid
    }

    /// 响应交互式 SSH 凭据弹窗（支持密码或私钥，勾选保存时按防覆盖隔离策略持久化）。
    #[allow(clippy::too_many_arguments)]
    pub fn resolve_ssh_auth(
        &self,
        prompt_id: Uuid,
        accept: bool,
        username: Option<String>,
        password: Option<String>,
        private_key_path: Option<String>,
        passphrase: Option<String>,
        save_for_server_id: Option<Uuid>,
    ) -> Result<(), RuntimeError> {
        let Some(ctx) = self.pending_ssh_auth.lock().remove(&prompt_id) else {
            return Ok(());
        };
        if !accept {
            if let Some(tx) = ctx.tx.lock().take() {
                let _ = tx.send(None);
            }
            return Ok(());
        }
        let u = username
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| ctx.username.clone());
        let key_opt = private_key_path
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let (pw_opt, pass_opt) = if key_opt.is_some() {
            (None, passphrase.filter(|s| !s.is_empty()))
        } else {
            (Some(password.unwrap_or_default()), None)
        };

        if let Some(meta) = self.ssh_meta.lock().get_mut(&ctx.session_id) {
            meta.request.username = u.clone();
            meta.request.password = pw_opt.clone();
            meta.request.private_key_path = key_opt.clone();
            meta.request.passphrase = pass_opt.clone();
        }

        if let Some(tx) = ctx.tx.lock().take() {
            let _ = tx.send(Some(SshAuthResponse {
                username: u.clone(),
                password: pw_opt.clone(),
                private_key_path: key_opt.clone(),
                passphrase: pass_opt.clone(),
            }));
        }

        if let Some(srv_id) = save_for_server_id
            && !u.is_empty()
        {
            let (auth_type, secret) = if key_opt.is_some() {
                (SshAuthType::PrivateKey, pass_opt.as_deref().unwrap_or(""))
            } else {
                (SshAuthType::Password, pw_opt.as_deref().unwrap_or(""))
            };
            self.persist_server_credential(
                srv_id,
                &u,
                None,
                auth_type,
                key_opt.as_deref(),
                secret,
            )?;
        }
        Ok(())
    }

    /// 按既有 `session_id` 与凭据原地重连 SSH 会话（主窗口与独立窗口均保持标签位与凭据）。
    pub fn ssh_reconnect_now(&self, session_id: Uuid) -> Result<(), RuntimeError> {
        let (req, srv_id) = self
            .ssh_meta
            .lock()
            .get(&session_id)
            .map(|m| (m.request.clone(), m.server_id))
            .ok_or(RuntimeError::SessionNotFound(session_id))?;
        self.start_ssh_internal(req, srv_id);
        Ok(())
    }

    /// 使用新凭据原地重连 SSH 会话。
    #[allow(clippy::too_many_arguments)]
    pub fn ssh_reconnect_with_credentials(
        &self,
        session_id: Uuid,
        username: String,
        password: Option<String>,
        private_key_path: Option<String>,
        passphrase: Option<String>,
        save_for_server_id: Option<Uuid>,
    ) -> Result<(), RuntimeError> {
        let (mut req, srv_id) = self
            .ssh_meta
            .lock()
            .get(&session_id)
            .map(|m| (m.request.clone(), m.server_id))
            .ok_or(RuntimeError::SessionNotFound(session_id))?;
        let trimmed_user = username.trim().to_string();
        if !trimmed_user.is_empty() {
            req.username = trimmed_user.clone();
        }
        let key_opt = private_key_path
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if key_opt.is_some() {
            req.private_key_path = key_opt.clone();
            req.passphrase = passphrase.filter(|s| !s.is_empty());
            req.password = None;
        } else {
            req.private_key_path = None;
            req.passphrase = None;
            req.password = Some(password.unwrap_or_default());
        }

        if let Some(target_srv) = save_for_server_id
            && !req.username.is_empty()
        {
            let (auth_type, secret) = if req.private_key_path.is_some() {
                (
                    SshAuthType::PrivateKey,
                    req.passphrase.as_deref().unwrap_or(""),
                )
            } else {
                (SshAuthType::Password, req.password.as_deref().unwrap_or(""))
            };
            self.persist_server_credential(
                target_srv,
                &req.username,
                None,
                auth_type,
                req.private_key_path.as_deref(),
                secret,
            )?;
        }

        self.start_ssh_internal(req, srv_id);
        Ok(())
    }

    /// 获取 SSH 活动会话快照（含最近 32KB 终端回滚缓冲、CWD、主机静态信息），供拆出独立窗口零丢失承接。
    pub fn get_ssh_session_snapshot(&self, session_id: Uuid) -> Option<SshSessionSnapshot> {
        self.ssh_meta.lock().get(&session_id).map(|m| SshSessionSnapshot {
            cwd: m.cwd.clone(),
            host_info: m.host_info.clone(),
            scrollback: m.scrollback.clone(),
        })
    }

    /// 拉取指定会话当前挂起中的交互式弹窗（RDP NLA / SSH 主机密钥 / SSH 凭据），防止独立窗口拆出后错过早发事件而永久卡死。
    pub fn get_pending_session_prompts(&self, session_id: Uuid) -> Vec<AppEvent> {
        let mut out = Vec::new();
        for (prompt_id, ctx) in self.pending_rdp_auth.lock().iter() {
            if ctx.session_id == session_id {
                out.push(AppEvent::RdpAuthPrompt {
                    session_id: ctx.session_id,
                    prompt_id: *prompt_id,
                    server_id: ctx.server_id,
                    title: ctx.title.clone(),
                    host: ctx.host.clone(),
                    port: ctx.port,
                    username: ctx.username.clone(),
                    domain: ctx.domain.clone(),
                    is_gateway: ctx.is_gateway,
                });
            }
        }
        for (prompt_id, ctx) in self.pending_host_keys.lock().iter() {
            if ctx.session_id == session_id {
                out.push(AppEvent::SshHostKeyPrompt {
                    session_id: ctx.session_id,
                    prompt_id: *prompt_id,
                    info: ctx.info.clone(),
                    is_changed: ctx.is_changed,
                    previous_fingerprint: ctx.previous_fingerprint.clone(),
                });
            }
        }
        for (prompt_id, ctx) in self.pending_ssh_auth.lock().iter() {
            if ctx.session_id == session_id {
                out.push(AppEvent::SshAuthPrompt {
                    session_id: ctx.session_id,
                    prompt_id: *prompt_id,
                    server_id: ctx.server_id,
                    title: ctx.title.clone(),
                    host: ctx.host.clone(),
                    port: ctx.port,
                    username: ctx.username.clone(),
                });
            }
        }
        out
    }

    fn load_custom_danger_rules(&self) -> Vec<CustomDangerRule> {
        if let Some(cached) = self.custom_danger_cache.lock().as_ref() {
            return cached.clone();
        }
        let loaded: Vec<CustomDangerRule> = SettingsRepository::new(self.factory.clone())
            .get_app_setting("ssh.dangerRules")
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        *self.custom_danger_cache.lock() = Some(loaded.clone());
        loaded
    }

    /// 红线 #16：所有 SSH 输入统一收口，回车及多行粘贴前对每一行做 16+ 条内置与自定义敏感命令规则校验。
    pub fn ssh_send_input(
        &self,
        session_id: Uuid,
        text: &str,
        bypass_danger: bool,
    ) -> Result<(), RuntimeError> {
        if bypass_danger {
            if text.contains('\r') || text.contains('\n') || text.contains('\u{0015}') || text.contains('\u{0003}') {
                self.ssh_line_buffers.lock().entry(session_id).or_default().clear();
            }
        } else {
            let sanitized = strip_ansi_escape_sequences(text);
            if sanitized.contains('\r') || sanitized.contains('\n') {
                let prefix = self
                    .ssh_line_buffers
                    .lock()
                    .get(&session_id)
                    .cloned()
                    .unwrap_or_default();
                let mut candidates = Vec::new();
                let mut cur = prefix;
                for ch in sanitized.chars() {
                    match ch {
                        '\r' | '\n' => {
                            if !cur.trim().is_empty() {
                                candidates.push(std::mem::take(&mut cur));
                            } else {
                                cur.clear();
                            }
                        }
                        '\u{0003}' | '\u{0015}' => cur.clear(),
                        '\u{007f}' | '\u{0008}' => {
                            cur.pop();
                        }
                        c if !c.is_control() => cur.push(c),
                        _ => {}
                    }
                }
                let is_paste_or_multiline = !sanitized.trim_matches(['\r', '\n']).is_empty();
                let custom = self.load_custom_danger_rules();
                for cmd_line in &candidates {
                    if let Some(matched) = match_danger_command_with_custom(cmd_line, &custom) {
                        // 保留缓冲行（不清空），防止用户再次按回车绕过高危拦截；
                        // 若为整段/多行粘贴，附带完整原始输入 `full_input`，放行时原样下发绝不丢失前序 `cd` 等上下文命令！
                        self.bridge.emit_event(AppEvent::DangerCommandBlocked {
                            session_id,
                            command: cmd_line.clone(),
                            rule_name: matched.name,
                            description: matched.description,
                            critical: matched.critical,
                            is_multiline: is_paste_or_multiline,
                            full_input: text.to_string(),
                        });
                        return Ok(());
                    }
                }
                self.ssh_line_buffers.lock().insert(session_id, cur);
            } else {
                let mut map = self.ssh_line_buffers.lock();
                let buf = map.entry(session_id).or_default();
                for ch in sanitized.chars() {
                    match ch {
                        '\u{0003}' | '\u{0015}' => buf.clear(), // Ctrl+C / Ctrl+U
                        '\u{007f}' | '\u{0008}' => {
                            buf.pop();
                        }
                        c if !c.is_control() => buf.push(c),
                        _ => {}
                    }
                }
            }
        }

        let handle = self
            .ssh_sessions
            .lock()
            .get(&session_id)
            .cloned()
            .ok_or(RuntimeError::SessionNotFound(session_id))?;
        handle.send_input(text.as_bytes().to_vec())?;
        Ok(())
    }

    pub fn ssh_resize(&self, session_id: Uuid, cols: u32, rows: u32) -> Result<(), RuntimeError> {
        let handle = self
            .ssh_sessions
            .lock()
            .get(&session_id)
            .cloned()
            .ok_or(RuntimeError::SessionNotFound(session_id))?;
        handle.resize(cols, rows)?;
        Ok(())
    }

    pub fn ssh_set_monitor_enabled(&self, session_id: Uuid, enabled: bool) -> Result<(), RuntimeError> {
        let handle = self
            .ssh_sessions
            .lock()
            .get(&session_id)
            .cloned()
            .ok_or(RuntimeError::SessionNotFound(session_id))?;
        handle.set_monitor_enabled(enabled);
        Ok(())
    }

    pub fn disconnect_ssh(&self, session_id: Uuid) {
        if let Some(meta) = self.ssh_meta.lock().get_mut(&session_id) {
            meta.user_disconnected = true;
        }
        self.cancel_pending_ssh_auth(session_id);
        let cancelled_prompts: Vec<PendingHostKeyContext> = {
            let mut map = self.pending_host_keys.lock();
            let ids: Vec<Uuid> = map
                .iter()
                .filter(|(_, ctx)| ctx.session_id == session_id)
                .map(|(id, _)| *id)
                .collect();
            ids.into_iter().filter_map(|id| map.remove(&id)).collect()
        };
        for ctx in cancelled_prompts {
            if let Some(tx) = ctx.tx.lock().take() {
                let _ = tx.send(false);
            }
        }
        self.ssh_meta.lock().remove(&session_id);
        self.ssh_line_buffers.lock().remove(&session_id);
        self.ssh_titles.lock().remove(&session_id);
        let agent = self.ai_agents.lock().remove(&session_id);
        if let Some(agent) = agent {
            agent.abort();
        }
        let handle = self.ssh_sessions.lock().remove(&session_id);
        if let Some(handle) = handle {
            handle.disconnect();
        }
    }

    /// 响应主机密钥确认弹窗：同意时写入 KnownHosts 表，拒绝时立即断开（红线 #15）。
    pub fn resolve_host_key(&self, prompt_id: Uuid, accept: bool) {
        if let Some(ctx) = self.pending_host_keys.lock().remove(&prompt_id) {
            if accept {
                let _ = KnownHostRepository::new(self.factory.clone()).upsert(&SshKnownHost {
                    host: ctx.info.host,
                    port: ctx.info.port,
                    fingerprint: ctx.info.fingerprint_sha256,
                    key_type_name: ctx.info.key_type,
                    first_trusted_at: Utc::now(),
                });
                self.notify_catalog_changed();
            }
            if let Some(tx) = ctx.tx.lock().take() {
                let _ = tx.send(accept);
            }
        }
    }

    // =========================================================================
    // 6. SFTP 文件操作与双向流式传输
    // =========================================================================

    fn get_ssh_handle(&self, session_id: Uuid) -> Result<SshSessionHandle, RuntimeError> {
        self.ssh_sessions
            .lock()
            .get(&session_id)
            .cloned()
            .ok_or(RuntimeError::SessionNotFound(session_id))
    }

    pub async fn sftp_list_dir(&self, session_id: Uuid, path: &str) -> Result<SftpDirListing, RuntimeError> {
        let sftp = self.get_ssh_handle(session_id)?.open_sftp().await?;
        Ok(sftp.list_dir(path).await?)
    }

    pub fn sftp_list_local_dir(&self, path: &str) -> Result<SftpDirListing, RuntimeError> {
        Ok(list_local_dir(path)?)
    }

    pub async fn sftp_mkdir(&self, session_id: Uuid, path: &str) -> Result<(), RuntimeError> {
        let sftp = self.get_ssh_handle(session_id)?.open_sftp().await?;
        Ok(sftp.mkdir(path).await?)
    }

    pub async fn sftp_rename(&self, session_id: Uuid, old_path: &str, new_path: &str) -> Result<(), RuntimeError> {
        let sftp = self.get_ssh_handle(session_id)?.open_sftp().await?;
        Ok(sftp.rename(old_path, new_path).await?)
    }

    pub async fn sftp_remove(&self, session_id: Uuid, path: &str, is_dir: bool) -> Result<(), RuntimeError> {
        let sftp = self.get_ssh_handle(session_id)?.open_sftp().await?;
        Ok(sftp.remove(path, is_dir).await?)
    }

    pub async fn sftp_chmod(&self, session_id: Uuid, path: &str, mode: u32) -> Result<(), RuntimeError> {
        let sftp = self.get_ssh_handle(session_id)?.open_sftp().await?;
        Ok(sftp.chmod(path, mode).await?)
    }

    pub async fn sftp_upload(
        &self,
        session_id: Uuid,
        local_path: &Path,
        remote_path: &str,
    ) -> Result<String, RuntimeError> {
        let sftp = self.get_ssh_handle(session_id)?.open_sftp().await?;
        let transfer_id = Uuid::new_v4().to_string();
        let cancel = Arc::new(AtomicBool::new(false));
        self.sftp_transfers
            .lock()
            .insert(transfer_id.clone(), cancel.clone());

        let bridge = self.bridge.clone();
        let tid = transfer_id.clone();
        let lp_str = local_path.to_string_lossy().into_owned();
        let rp_str = remote_path.to_string();
        let last_sent = Arc::new(AtomicU64::new(0));
        let last_total = Arc::new(AtomicU64::new(0));
        let last_sent_cb = last_sent.clone();
        let last_total_cb = last_total.clone();
        let mut last_emit = Instant::now() - Duration::from_secs(1);
        let res = sftp
            .upload_file(local_path, remote_path, cancel.clone(), |sent, total| {
                last_sent_cb.store(sent, Ordering::Relaxed);
                last_total_cb.store(total, Ordering::Relaxed);
                let now = Instant::now();
                let is_edge = sent == 0 || (total > 0 && sent >= total);
                if !is_edge && now.duration_since(last_emit) < Duration::from_millis(80) {
                    return;
                }
                last_emit = now;
                bridge.emit_event(AppEvent::SftpTransferProgress {
                    session_id,
                    progress: SftpTransferProgress {
                        transfer_id: tid.clone(),
                        direction: "upload".into(),
                        local_path: lp_str.clone(),
                        remote_path: rp_str.clone(),
                        transferred_bytes: sent,
                        total_bytes: total,
                        done: sent >= total && total > 0,
                        cancelled: false,
                        error: None,
                    },
                });
            })
            .await;
        self.sftp_transfers.lock().remove(&transfer_id);

        match res {
            Ok(bytes) => {
                self.bridge.emit_event(AppEvent::SftpTransferProgress {
                    session_id,
                    progress: SftpTransferProgress {
                        transfer_id: transfer_id.clone(),
                        direction: "upload".into(),
                        local_path: local_path.to_string_lossy().into_owned(),
                        remote_path: remote_path.to_string(),
                        transferred_bytes: bytes,
                        total_bytes: bytes,
                        done: true,
                        cancelled: false,
                        error: None,
                    },
                });
                Ok(transfer_id)
            }
            Err(e) => {
                let cancelled = matches!(e, deskhub_ssh::SshError::Cancelled);
                self.bridge.emit_event(AppEvent::SftpTransferProgress {
                    session_id,
                    progress: SftpTransferProgress {
                        transfer_id,
                        direction: "upload".into(),
                        local_path: local_path.to_string_lossy().into_owned(),
                        remote_path: remote_path.to_string(),
                        transferred_bytes: last_sent.load(Ordering::Relaxed),
                        total_bytes: last_total.load(Ordering::Relaxed),
                        done: true,
                        cancelled,
                        error: Some(e.to_string()),
                    },
                });
                Err(RuntimeError::Ssh(e))
            }
        }
    }

    pub async fn sftp_download(
        &self,
        session_id: Uuid,
        remote_path: &str,
        local_path: &Path,
    ) -> Result<String, RuntimeError> {
        let sftp = self.get_ssh_handle(session_id)?.open_sftp().await?;
        let transfer_id = Uuid::new_v4().to_string();
        let cancel = Arc::new(AtomicBool::new(false));
        self.sftp_transfers
            .lock()
            .insert(transfer_id.clone(), cancel.clone());

        let bridge = self.bridge.clone();
        let tid = transfer_id.clone();
        let lp_str = local_path.to_string_lossy().into_owned();
        let rp_str = remote_path.to_string();
        let last_got = Arc::new(AtomicU64::new(0));
        let last_total = Arc::new(AtomicU64::new(0));
        let last_got_cb = last_got.clone();
        let last_total_cb = last_total.clone();
        let mut last_emit = Instant::now() - Duration::from_secs(1);
        let res = sftp
            .download_file(remote_path, local_path, cancel.clone(), |got, total| {
                last_got_cb.store(got, Ordering::Relaxed);
                last_total_cb.store(total, Ordering::Relaxed);
                let now = Instant::now();
                let is_edge = got == 0 || (total > 0 && got >= total);
                if !is_edge && now.duration_since(last_emit) < Duration::from_millis(80) {
                    return;
                }
                last_emit = now;
                bridge.emit_event(AppEvent::SftpTransferProgress {
                    session_id,
                    progress: SftpTransferProgress {
                        transfer_id: tid.clone(),
                        direction: "download".into(),
                        local_path: lp_str.clone(),
                        remote_path: rp_str.clone(),
                        transferred_bytes: got,
                        total_bytes: total,
                        done: total > 0 && got >= total,
                        cancelled: false,
                        error: None,
                    },
                });
            })
            .await;
        self.sftp_transfers.lock().remove(&transfer_id);

        match res {
            Ok(bytes) => {
                self.bridge.emit_event(AppEvent::SftpTransferProgress {
                    session_id,
                    progress: SftpTransferProgress {
                        transfer_id: transfer_id.clone(),
                        direction: "download".into(),
                        local_path: local_path.to_string_lossy().into_owned(),
                        remote_path: remote_path.to_string(),
                        transferred_bytes: bytes,
                        total_bytes: bytes,
                        done: true,
                        cancelled: false,
                        error: None,
                    },
                });
                Ok(transfer_id)
            }
            Err(e) => {
                let cancelled = matches!(e, deskhub_ssh::SshError::Cancelled);
                self.bridge.emit_event(AppEvent::SftpTransferProgress {
                    session_id,
                    progress: SftpTransferProgress {
                        transfer_id,
                        direction: "download".into(),
                        local_path: local_path.to_string_lossy().into_owned(),
                        remote_path: remote_path.to_string(),
                        transferred_bytes: last_got.load(Ordering::Relaxed),
                        total_bytes: last_total.load(Ordering::Relaxed),
                        done: true,
                        cancelled,
                        error: Some(e.to_string()),
                    },
                });
                Err(RuntimeError::Ssh(e))
            }
        }
    }

    pub fn sftp_cancel_transfer(&self, transfer_id: &str) {
        if let Some(flag) = self.sftp_transfers.lock().get(transfer_id) {
            flag.store(true, Ordering::Relaxed);
        }
    }

    /// 浏览器 Web 模式专用：从远端 SFTP 拉取文件字节用于浏览器直下（上限 256 MiB，自动清理临时中转文件）。
    pub async fn sftp_download_bytes(
        &self,
        session_id: Uuid,
        remote_path: &str,
    ) -> Result<Vec<u8>, RuntimeError> {
        let sftp = self.get_ssh_handle(session_id)?.open_sftp().await?;
        let tmp_path = std::env::temp_dir().join(format!("deskhub-web-dl-{}.tmp", Uuid::new_v4()));
        let cancel = Arc::new(AtomicBool::new(false));
        let res = sftp
            .download_file(remote_path, &tmp_path, cancel, |_, _| {})
            .await;
        let bytes = match res {
            Ok(_) => tokio::fs::read(&tmp_path)
                .await
                .map_err(|e| RuntimeError::InvalidRequest(format!("读取下载中转文件失败：{e}"))),
            Err(e) => Err(RuntimeError::Ssh(e)),
        };
        let _ = tokio::fs::remove_file(&tmp_path).await;
        bytes
    }

    /// 浏览器 Web 模式专用：将浏览器上传的文件字节写入远端 SFTP 路径（自动清理临时中转文件）。
    pub async fn sftp_upload_bytes(
        &self,
        session_id: Uuid,
        remote_path: &str,
        data: &[u8],
    ) -> Result<u64, RuntimeError> {
        let sftp = self.get_ssh_handle(session_id)?.open_sftp().await?;
        let tmp_path = std::env::temp_dir().join(format!("deskhub-web-ul-{}.tmp", Uuid::new_v4()));
        tokio::fs::write(&tmp_path, data)
            .await
            .map_err(|e| RuntimeError::InvalidRequest(format!("写入上传中转文件失败：{e}")))?;
        let cancel = Arc::new(AtomicBool::new(false));
        let res = sftp
            .upload_file(&tmp_path, remote_path, cancel, |_, _| {})
            .await;
        let _ = tokio::fs::remove_file(&tmp_path).await;
        res.map_err(RuntimeError::Ssh)
    }

    // =========================================================================
    // 7. Pi 架构 AI 运维 Agent 编排（绑定到活动 SSH 会话）
    // =========================================================================

    fn get_or_create_ai_agent(&self, session_id: Uuid) -> Result<Arc<OpsAgentRuntime>, RuntimeError> {
        if let Some(existing) = self.ai_agents.lock().get(&session_id).cloned() {
            return Ok(existing);
        }
        let handle = self.get_ssh_handle(session_id)?;
        let title = self
            .ssh_titles
            .lock()
            .get(&session_id)
            .cloned()
            .unwrap_or_else(|| "Linux".into());
        let ctx_tokens = self
            .get_ai_settings()?
            .map(|s| s.effective_context_window())
            .unwrap_or(128_000);
        let skills_dir = self.data_dir().join("skills");
        let skills = load_ops_skills(&skills_dir);
        let session_path = self
            .data_dir()
            .join("ai-sessions")
            .join(format!("{}.json", session_id.simple()));

        let safety_mode = SettingsRepository::new(self.factory.clone())
            .get_app_setting("ui.aiSafetyMode")
            .ok()
            .flatten()
            .map(|s| SafetyMode::from_str_lossy(&s))
            .unwrap_or(SafetyMode::Copilot);

        let agent = Arc::new(OpsAgentRuntime::new(
            title,
            "/".into(),
            ctx_tokens,
            Some(session_path),
            skills,
            Arc::new(OpenAiLlmProvider),
            Arc::new(SshRemoteExecutor::new(handle)),
            Arc::new(RuntimeAgentSink::new(session_id, self.bridge.clone())),
        ));
        agent.set_safety_mode(safety_mode);
        agent.set_custom_danger_rules(self.load_custom_danger_rules());
        self.ai_agents.lock().insert(session_id, agent.clone());
        Ok(agent)
    }

    pub async fn ai_send_prompt(
        &self,
        session_id: Uuid,
        prompt: String,
    ) -> Result<String, RuntimeError> {
        let ai_cfg = self
            .get_ai_settings()?
            .filter(|s| !s.base_url.trim().is_empty() && !s.model.trim().is_empty())
            .ok_or_else(|| {
                RuntimeError::Ai("请先在「设置 → AI 运维」中配置 API Base URL、Key 与模型名称。".into())
            })?;
        let agent = self.get_or_create_ai_agent(session_id)?;
        agent.set_custom_danger_rules(self.load_custom_danger_rules());
        let cfg = ChatCompletionConfig {
            base_url: ai_cfg.base_url,
            api_key: ai_cfg.api_key,
            model: ai_cfg.model,
            reasoning_effort: if ai_cfg.reasoning.trim().is_empty() {
                None
            } else {
                Some(ai_cfg.reasoning)
            },
        };
        agent
            .run_turn(&cfg, prompt, None)
            .await
            .map_err(|e| RuntimeError::Ai(e.to_string()))
    }

    pub fn ai_set_safety_mode(&self, session_id: Uuid, mode: SafetyMode) -> Result<(), RuntimeError> {
        let agent = self.get_or_create_ai_agent(session_id)?;
        agent.set_safety_mode(mode);
        Ok(())
    }

    pub fn ai_resolve_approval(&self, session_id: Uuid, approval_id: Uuid, approved: bool) -> bool {
        let agent = self.ai_agents.lock().get(&session_id).cloned();
        agent
            .map(|a| a.resolve_approval(approval_id, approved))
            .unwrap_or(false)
    }

    pub fn ai_steer(&self, session_id: Uuid, message: String) {
        let agent = self.ai_agents.lock().get(&session_id).cloned();
        if let Some(a) = agent {
            a.steer(message);
        }
    }

    pub fn ai_abort(&self, session_id: Uuid) {
        let agent = self.ai_agents.lock().get(&session_id).cloned();
        if let Some(a) = agent {
            a.abort();
        }
    }

    pub async fn ai_rollback(&self, session_id: Uuid, rollback_id: Uuid) -> Result<String, RuntimeError> {
        let agent = self
            .ai_agents
            .lock()
            .get(&session_id)
            .cloned()
            .ok_or(RuntimeError::SessionNotFound(session_id))?;
        agent
            .rollback_edit(rollback_id)
            .await
            .map_err(RuntimeError::Ai)
    }

    pub fn ai_clear_session(&self, session_id: Uuid) {
        let agent = self.ai_agents.lock().get(&session_id).cloned();
        if let Some(a) = agent {
            a.clear_session();
        }
    }

    pub fn ai_get_snapshot(
        &self,
        session_id: Uuid,
    ) -> Result<(PersistedOpsSession, Vec<FileRollbackRecord>, SafetyMode), RuntimeError> {
        let agent = self.get_or_create_ai_agent(session_id)?;
        Ok((agent.snapshot(), agent.rollbacks(), agent.safety_mode()))
    }

    pub fn ai_export_markdown(&self, session_id: Uuid) -> Result<String, RuntimeError> {
        let agent = self.get_or_create_ai_agent(session_id)?;
        Ok(agent.export_markdown_report())
    }

    /// 快速单次 AI 补全（不依赖活动 SSH 会话）。
    pub async fn ai_quick_complete(&self, prompt: String) -> Result<String, RuntimeError> {
        let ai_cfg = self
            .get_ai_settings()?
            .filter(|s| !s.base_url.trim().is_empty() && !s.model.trim().is_empty())
            .ok_or_else(|| RuntimeError::Ai("请先配置 AI 模型服务。".into()))?;
        let cfg = ChatCompletionConfig {
            base_url: ai_cfg.base_url,
            api_key: ai_cfg.api_key,
            model: ai_cfg.model,
            reasoning_effort: None,
        };
        complete_chat(
            &cfg,
            &[deskhub_ai::ChatMessage {
                role: "user".into(),
                content: Some(prompt),
                tool_calls: None,
                tool_call_id: None,
            }],
        )
        .await
        .map_err(|e| RuntimeError::Ai(e.to_string()))
    }

    // =========================================================================
    // 8. 原生剪贴板（红线 #17）与全局资源清理
    // =========================================================================

    pub fn read_clipboard_text(&self) -> Result<String, RuntimeError> {
        let mut cb = arboard::Clipboard::new().map_err(|e| RuntimeError::Clipboard(e.to_string()))?;
        cb.get_text().map_err(|e| RuntimeError::Clipboard(e.to_string()))
    }

    pub fn write_clipboard_text(&self, text: String) -> Result<(), RuntimeError> {
        let mut cb = arboard::Clipboard::new().map_err(|e| RuntimeError::Clipboard(e.to_string()))?;
        cb.set_text(text).map_err(|e| RuntimeError::Clipboard(e.to_string()))
    }

    pub fn disconnect_all(&self) {
        for (_, cancel) in self.reconnect_cancels.lock().drain() {
            cancel.store(true, Ordering::Relaxed);
        }
        let pending_prompts: Vec<_> = self.pending_host_keys.lock().drain().collect();
        for (_, ctx) in pending_prompts {
            if let Some(tx) = ctx.tx.lock().take() {
                let _ = tx.send(false);
            }
        }
        let pending_rdp: Vec<_> = self.pending_rdp_auth.lock().drain().collect();
        for (_, ctx) in pending_rdp {
            if let Some(tx) = ctx.tx.lock().take() {
                let _ = tx.send(None);
            }
        }
        let pending_ssh: Vec<_> = self.pending_ssh_auth.lock().drain().collect();
        for (_, ctx) in pending_ssh {
            if let Some(tx) = ctx.tx.lock().take() {
                let _ = tx.send(None);
            }
        }
        self.rdp_meta.lock().clear();
        self.last_rdp_clipboard.lock().clear();
        let rdp: Vec<_> = self.rdp_sessions.lock().drain().collect();
        for (_, h) in rdp {
            h.disconnect();
        }
        for (_, a) in self.ai_agents.lock().drain() {
            a.abort();
        }
        self.ssh_meta.lock().clear();
        let ssh: Vec<_> = self.ssh_sessions.lock().drain().collect();
        for (_, h) in ssh {
            h.disconnect();
        }
        self.krp.disconnect_all();
        self.ssh_titles.lock().clear();
        self.ssh_line_buffers.lock().clear();
    }
}

/// 剥离终端输入中的 ANSI CSI (`ESC[...`) / OSC (`ESC]...BEL|ST`) 与括号粘贴控制序列，防止方向键或粘贴序列污染高危命令检测缓冲。
fn strip_ansi_escape_sequences(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\u{001b}' {
            out.push(ch);
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                chars.next();
                // CSI 序列以 0x40..=0x7E 结束（如 `~` / `A` / `D`）
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                // OSC 序列以 BEL (\x07) 或 ST (ESC \) 结束
                while let Some(c) = chars.next() {
                    if c == '\u{0007}' {
                        break;
                    }
                    if c == '\u{001b}' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            Some('O') => {
                // SS3 功能键序列（ESC O P 等）
                chars.next();
                let _ = chars.next();
            }
            _ => {}
        }
    }
    out
}
