//! DeskHub 内嵌 Web 远程工作台服务（铁律 #1：零 `tauri` 依赖）。
//!
//! 能力一览：
//! - 同时支持「桌面端设置页一键启停」与「`DeskHub.exe --web` 无头纯服务端常驻」；
//! - 单文件内嵌 Gzip 静态前端资源，零外部依赖；
//! - PBKDF2-HMAC-SHA256 访问密码认证 + HttpOnly Cookie + CSRF 防护 + IP 指数冷却防爆破；
//! - 多路复用 `/api/ws/events`（实时推送 `AppEvent` 与 Zlib 压缩 RDP 脏矩形二进制帧，公网带宽节省 10–30x）；
//! - 零 SSRF 同源 `/api/krp/frame-ws` 双向代理（浏览器内网 HTTP 与公网 HTTPS `wss://` 均可直接 60–144FPS 远控 KuKu）；
//! - 原生可选 HTTPS TLS（PEM 证书/私钥）或无缝挂载 Nginx / Caddy / Lucky / Cloudflare Tunnel 反向代理。

pub mod assets;
pub mod auth;
pub mod events;
pub mod krp_proxy;
pub mod rdp_local_ws;
pub mod rpc;

use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::path::Path;
use std::sync::Arc;

use axum::extract::ws::{Message as AxumMsg, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use deskhub_runtime::DeskHubRuntime;
use futures_util::{SinkExt, StreamExt};
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder as AutoConnBuilder;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_rustls::TlsAcceptor;
use tower::Service;

pub use assets::{EmbeddedAsset, EmbeddedWebAssets};
pub use auth::{
    LoginError, SESSION_COOKIE_NAME, WebAuthStore, extract_cookie_token, generate_random_password,
    hash_password, verify_password_hash,
};
pub use events::{RDP_ZLIB_MAGIC, WebEventHub, encode_web_rdp_frame};

pub const DEFAULT_WEB_PORT: u16 = 17888;
pub const SETTING_WEB_ENABLED: &str = "web.autoStart";
pub const SETTING_WEB_BIND: &str = "web.bindHost";
pub const SETTING_WEB_PORT: &str = "web.port";
pub const SETTING_WEB_PASSWORD_HASH: &str = "web.passwordHash";
pub const SETTING_WEB_TLS_CERT: &str = "web.tlsCertPath";
pub const SETTING_WEB_TLS_KEY: &str = "web.tlsKeyPath";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebServerConfig {
    pub bind_host: String,
    pub port: u16,
    pub auto_start: bool,
    pub tls_cert_path: Option<String>,
    pub tls_key_path: Option<String>,
}

impl Default for WebServerConfig {
    fn default() -> Self {
        Self {
            bind_host: "0.0.0.0".to_string(),
            port: DEFAULT_WEB_PORT,
            auto_start: false,
            tls_cert_path: None,
            tls_key_path: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebServerConfigPatch {
    pub bind_host: Option<String>,
    pub port: Option<u16>,
    pub auto_start: Option<bool>,
    pub tls_cert_path: Option<String>,
    pub tls_key_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebServerStatus {
    pub running: bool,
    pub bind_host: String,
    pub port: u16,
    pub bound_addr: Option<String>,
    pub tls_enabled: bool,
    pub auto_start: bool,
    pub has_password: bool,
    pub active_sessions: usize,
    pub access_urls: Vec<String>,
    pub tls_cert_path: Option<String>,
    pub tls_key_path: Option<String>,
    pub last_error: Option<String>,
}

pub struct WebAppState {
    pub runtime: Arc<DeskHubRuntime>,
    pub hub: Arc<WebEventHub>,
    pub auth: Arc<WebAuthStore>,
    pub assets: EmbeddedWebAssets,
    pub config: Mutex<WebServerConfig>,
    pub running_bound: Mutex<Option<(SocketAddr, bool)>>,
    pub last_error: Mutex<Option<String>>,
}

impl WebAppState {
    pub fn manager_status(&self) -> WebServerStatus {
        let cfg = self.config.lock().clone();
        let bound = *self.running_bound.lock();
        let (running, bound_addr, tls_enabled, eff_port) = match bound {
            Some((addr, tls)) => (true, Some(addr.to_string()), tls, addr.port()),
            None => (false, None, has_tls_pair(&cfg), cfg.port),
        };
        let access_urls = if running {
            build_access_urls(&cfg.bind_host, eff_port, tls_enabled)
        } else {
            Vec::new()
        };
        WebServerStatus {
            running,
            bind_host: cfg.bind_host,
            port: cfg.port,
            bound_addr,
            tls_enabled,
            auto_start: cfg.auto_start,
            has_password: self.auth.has_password(),
            active_sessions: self.auth.active_session_count(),
            access_urls,
            tls_cert_path: cfg.tls_cert_path,
            tls_key_path: cfg.tls_key_path,
            last_error: self.last_error.lock().clone(),
        }
    }

    pub fn set_password_from_rpc(&self, plain_password: &str, kick_existing: bool) -> Result<(), String> {
        let hashed = hash_password(plain_password)?;
        self.runtime
            .set_app_setting(SETTING_WEB_PASSWORD_HASH, &hashed)
            .map_err(|e| e.to_string())?;
        self.auth.set_password_hash(hashed);
        if kick_existing {
            self.auth.revoke_all_sessions();
        }
        Ok(())
    }

    pub fn save_config_from_rpc(&self, patch: WebServerConfigPatch) -> Result<(), String> {
        let mut cfg = self.config.lock();
        if let Some(host) = patch.bind_host {
            let trimmed = host.trim();
            if trimmed.is_empty() {
                return Err("监听地址不能为空（推荐 0.0.0.0 或 127.0.0.1）。".into());
            }
            cfg.bind_host = trimmed.to_string();
        }
        if let Some(port) = patch.port {
            if port == 0 {
                return Err("端口号必须在 1–65535 之间。".into());
            }
            cfg.port = port;
        }
        if let Some(auto) = patch.auto_start {
            cfg.auto_start = auto;
        }
        if let Some(cert) = patch.tls_cert_path {
            let t = cert.trim();
            cfg.tls_cert_path = if t.is_empty() { None } else { Some(t.to_string()) };
        }
        if let Some(key) = patch.tls_key_path {
            let t = key.trim();
            cfg.tls_key_path = if t.is_empty() { None } else { Some(t.to_string()) };
        }
        let snap = cfg.clone();
        drop(cfg);
        persist_web_config(&self.runtime, &snap)
    }
}

struct RunningServerHandle {
    shutdown_tx: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

/// 供桌面端（Tauri）和无头服务端共享的 Web 服务生命周期管理器。
pub struct WebServerManager {
    state: Arc<WebAppState>,
    handle: Mutex<Option<RunningServerHandle>>,
}

impl WebServerManager {
    pub fn new(
        runtime: Arc<DeskHubRuntime>,
        hub: Arc<WebEventHub>,
        assets: EmbeddedWebAssets,
    ) -> Self {
        let (cfg, pwd_hash) = load_web_config_from_runtime(&runtime);
        let state = Arc::new(WebAppState {
            runtime,
            hub,
            auth: Arc::new(WebAuthStore::new(pwd_hash)),
            assets,
            config: Mutex::new(cfg),
            running_bound: Mutex::new(None),
            last_error: Mutex::new(None),
        });
        Self {
            state,
            handle: Mutex::new(None),
        }
    }

    pub fn state(&self) -> Arc<WebAppState> {
        self.state.clone()
    }

    pub fn status(&self) -> WebServerStatus {
        self.state.manager_status()
    }

    pub fn set_password(&self, plain_password: &str, kick_existing: bool) -> Result<WebServerStatus, String> {
        self.state.set_password_from_rpc(plain_password, kick_existing)?;
        Ok(self.status())
    }

    pub fn save_config(&self, patch: WebServerConfigPatch) -> Result<WebServerStatus, String> {
        self.state.save_config_from_rpc(patch)?;
        Ok(self.status())
    }

    pub fn kick_all_sessions(&self) -> usize {
        self.state.auth.revoke_all_sessions()
    }

    pub async fn start(&self) -> Result<WebServerStatus, String> {
        if !self.state.auth.has_password() {
            return Err("安全拦截：启动 Web 远程工作台前请先设置访问密码（至少 6 位），禁止无密码开放访问。".into());
        }
        // 若已在运行则先平滑重启以应用最新监听/TLS配置
        self.stop().await;

        let cfg = self.state.config.lock().clone();
        let bind_str = format!("{}:{}", cfg.bind_host, cfg.port);
        let listener = TcpListener::bind(&bind_str).await.map_err(|e| {
            let msg = format!("无法绑定 Web 服务端口 {bind_str}：{e}");
            *self.state.last_error.lock() = Some(msg.clone());
            msg
        })?;
        let local_addr = listener.local_addr().map_err(|e| e.to_string())?;

        let tls_acceptor = if let (Some(cert_p), Some(key_p)) =
            (cfg.tls_cert_path.as_deref(), cfg.tls_key_path.as_deref())
        {
            Some(load_tls_acceptor(Path::new(cert_p), Path::new(key_p)).inspect_err(|e| {
                *self.state.last_error.lock() = Some(e.clone());
            })?)
        } else {
            None
        };
        let tls_enabled = tls_acceptor.is_some();

        let (shut_tx, shut_rx) = watch::channel(false);
        let router = build_router(self.state.clone());
        let state_ref = self.state.clone();
        *self.state.running_bound.lock() = Some((local_addr, tls_enabled));
        *self.state.last_error.lock() = None;

        let task = tokio::spawn(async move {
            let res = if let Some(acceptor) = tls_acceptor {
                serve_tls(listener, acceptor, router, shut_rx).await
            } else {
                serve_http(listener, router, shut_rx).await
            };
            if let Err(e) = res {
                tracing::warn!(error = %e, "DeskHub Web server exited with error");
                *state_ref.last_error.lock() = Some(e);
            }
            *state_ref.running_bound.lock() = None;
        });

        *self.handle.lock() = Some(RunningServerHandle {
            shutdown_tx: shut_tx,
            task,
        });
        tracing::info!(addr = %local_addr, tls = tls_enabled, "DeskHub Web workbench started");
        Ok(self.status())
    }

    pub async fn stop(&self) -> WebServerStatus {
        let existing = self.handle.lock().take();
        if let Some(h) = existing {
            let _ = h.shutdown_tx.send(true);
            let _ = tokio::time::timeout(std::time::Duration::from_secs(3), h.task).await;
        }
        *self.state.running_bound.lock() = None;
        self.status()
    }
}

/// 独立无头模式入口（供 `DeskHub.exe --web` 启动并常驻阻塞直到 Ctrl+C）。
pub async fn run_headless_web_server(
    runtime: Arc<DeskHubRuntime>,
    hub: Arc<WebEventHub>,
    assets: EmbeddedWebAssets,
    bind_override: Option<(String, u16)>,
    password_override: Option<String>,
    tls_override: Option<(String, String)>,
) -> Result<(), String> {
    let mgr = WebServerManager::new(runtime, hub, assets);
    if let Some((host, port)) = bind_override {
        mgr.save_config(WebServerConfigPatch {
            bind_host: Some(host),
            port: Some(port),
            auto_start: None,
            tls_cert_path: None,
            tls_key_path: None,
        })?;
    }
    if let Some((cert, key)) = tls_override {
        mgr.save_config(WebServerConfigPatch {
            bind_host: None,
            port: None,
            auto_start: None,
            tls_cert_path: Some(cert),
            tls_key_path: Some(key),
        })?;
    }

    let mut generated_pwd: Option<String> = None;
    if let Some(pwd) = password_override.filter(|s| !s.trim().is_empty()) {
        mgr.set_password(&pwd, true)?;
    } else if !mgr.status().has_password {
        let random_pwd = generate_random_password();
        mgr.set_password(&random_pwd, true)?;
        generated_pwd = Some(random_pwd);
    }

    let status = mgr.start().await?;
    println!("============================================================");
    println!(
        " DeskHub v{} Web 远程工作台已启动 ({})",
        env!("CARGO_PKG_VERSION"),
        if status.tls_enabled { "HTTPS" } else { "HTTP" }
    );
    println!(
        " 监听地址: {}",
        status.bound_addr.as_deref().unwrap_or("-")
    );
    for url in &status.access_urls {
        println!(" 访问入口: {url}");
    }
    if let Some(pwd) = generated_pwd {
        println!(" 首次自动生成访问密码: {pwd}");
        println!(" （已以 PBKDF2 哈希落库，可在网页「系统设置 → Web 工作台」中修改）");
    } else {
        println!(" 访问密码: 使用已保存的 Web 访问密码");
    }
    println!(" 公网部署建议: 前置 Nginx / Caddy / Cloudflare Tunnel 启用 HTTPS");
    println!(" 按 Ctrl+C 停止服务");
    println!("============================================================");

    let _ = tokio::signal::ctrl_c().await;
    println!("\n正在平滑关闭 DeskHub Web 远程工作台...");
    mgr.stop().await;
    Ok(())
}

pub fn build_router(state: Arc<WebAppState>) -> Router {
    use axum::extract::DefaultBodyLimit;
    Router::new()
        .route("/api/health", get(handle_health))
        .route("/api/auth/status", get(handle_auth_status))
        .route("/api/auth/login", post(handle_auth_login))
        .route("/api/auth/logout", post(handle_auth_logout))
        .route(
            "/api/rpc/{cmd}",
            post(rpc::handle_rpc).layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        .route("/api/ws/events", get(handle_ws_events))
        .route("/api/krp/frame-ws", get(handle_krp_frame_ws_upgrade))
        .route("/api/sftp/download", get(rpc::handle_sftp_browser_download))
        .route(
            "/api/sftp/upload",
            post(rpc::handle_sftp_browser_upload).layer(DefaultBodyLimit::max(512 * 1024 * 1024)),
        )
        .fallback(handle_static_asset)
        .with_state(state)
}

async fn handle_health() -> impl IntoResponse {
    Json(json!({
        "ok": true,
        "product": "DeskHub",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

async fn handle_auth_status(
    State(state): State<Arc<WebAppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let authed = extract_request_token(&headers, None)
        .is_some_and(|tok| state.auth.validate_session(&tok));
    Json(json!({
        "authenticated": authed,
        "hasPassword": state.auth.has_password(),
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoginRequest {
    password: String,
}

async fn handle_auth_login(
    State(state): State<Arc<WebAppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<LoginRequest>,
) -> Response {
    let client_ip = extract_client_ip(&headers, peer);
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-");

    match state.auth.login(&req.password, &client_ip, ua) {
        Ok(token) => {
            let is_https = is_request_https(&headers, &state);
            let mut cookie = format!(
                "{SESSION_COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}",
                7 * 24 * 3600
            );
            if is_https {
                cookie.push_str("; Secure");
            }
            let mut resp = (
                StatusCode::OK,
                Json(json!({
                    "authenticated": true,
                    "version": env!("CARGO_PKG_VERSION"),
                })),
            )
                .into_response();
            if let Ok(hv) = HeaderValue::from_str(&cookie) {
                resp.headers_mut().insert(header::SET_COOKIE, hv);
            }
            resp
        }
        Err(LoginError::PasswordNotConfigured) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "服务端尚未配置 Web 访问密码，请先在 DeskHub 设置中配置。" })),
        )
            .into_response(),
        Err(LoginError::RateLimited(secs)) => (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "error": format!("密码错误次数过多，请 {secs} 秒后重试。"),
                "retryAfterSecs": secs,
            })),
        )
            .into_response(),
        Err(LoginError::InvalidPassword { lockout_secs }) => {
            let msg = match lockout_secs {
                Some(secs) => format!("访问密码错误，已触发安全锁定，请 {secs} 秒后重试。"),
                None => "访问密码错误，请重新输入。".to_string(),
            };
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "error": msg,
                    "retryAfterSecs": lockout_secs,
                })),
            )
                .into_response()
        }
    }
}

async fn handle_auth_logout(
    State(state): State<Arc<WebAppState>>,
    headers: HeaderMap,
) -> Response {
    if let Some(tok) = extract_request_token(&headers, None) {
        state.auth.revoke_session(&tok);
    }
    let mut resp = (StatusCode::OK, Json(json!({ "ok": true }))).into_response();
    if let Ok(hv) = HeaderValue::from_str(&format!(
        "{SESSION_COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0"
    )) {
        resp.headers_mut().insert(header::SET_COOKIE, hv);
    }
    resp
}

#[derive(Debug, Deserialize)]
struct WsAuthQuery {
    token: Option<String>,
}

async fn handle_ws_events(
    ws: WebSocketUpgrade,
    State(state): State<Arc<WebAppState>>,
    headers: HeaderMap,
    Query(q): Query<WsAuthQuery>,
) -> Response {
    let Some(token) = extract_request_token(&headers, q.token.as_deref()) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if !state.auth.validate_session(&token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    ws.on_upgrade(move |socket| run_events_ws(socket, state))
}

async fn run_events_ws(socket: WebSocket, state: Arc<WebAppState>) {
    let mut ev_rx = state.hub.subscribe_events();
    let (rdp_sub_id, mut rdp_rx) = state.hub.subscribe_rdp_frames();
    let (mut ws_tx, mut ws_rx) = socket.split();

    let send_task = async {
        let mut ping_interval = tokio::time::interval(std::time::Duration::from_secs(20));
        loop {
            tokio::select! {
                biased;
                Some(rdp_bytes) = rdp_rx.recv() => {
                    if ws_tx.send(AxumMsg::Binary(rdp_bytes)).await.is_err() {
                        break;
                    }
                }
                ev = ev_rx.recv() => {
                    match ev {
                        Ok(json_str) => {
                            if ws_tx.send(AxumMsg::Text(json_str.to_string().into())).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = ping_interval.tick() => {
                    if ws_tx.send(AxumMsg::Ping(Vec::new().into())).await.is_err() {
                        break;
                    }
                }
            }
        }
    };

    let recv_task = async {
        while let Some(Ok(msg)) = ws_rx.next().await {
            if matches!(msg, AxumMsg::Close(_)) {
                break;
            }
        }
    };

    tokio::select! {
        _ = send_task => {}
        _ = recv_task => {}
    }
    state.hub.unsubscribe_rdp_frames(rdp_sub_id);
}

async fn handle_krp_frame_ws_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<Arc<WebAppState>>,
    headers: HeaderMap,
    Query(q): Query<WsAuthQuery>,
) -> Response {
    let Some(token) = extract_request_token(&headers, q.token.as_deref()) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if !state.auth.validate_session(&token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if state.runtime.krp_frame_ws_port().is_none() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "当前无活跃的 KRP 媒体通道" })),
        )
            .into_response();
    }
    ws.on_upgrade(move |socket| krp_proxy::handle_krp_frame_ws_proxy(socket, state))
}

async fn handle_static_asset(
    State(state): State<Arc<WebAppState>>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    state.assets.serve(uri.path(), &headers)
}

pub fn extract_request_token(headers: &HeaderMap, query_token: Option<&str>) -> Option<String> {
    if let Some(auth_hdr) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        && let Some(bearer) = auth_hdr.strip_prefix("Bearer ")
    {
        let t = bearer.trim();
        if !t.is_empty() {
            return Some(t.to_owned());
        }
    }
    if let Some(cookie) = extract_cookie_token(
        headers
            .get(header::COOKIE)
            .and_then(|v| v.to_str().ok()),
    ) {
        return Some(cookie);
    }
    query_token
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn extract_client_ip(headers: &HeaderMap, peer: SocketAddr) -> String {
    if peer.ip().is_loopback()
        && let Some(xff) = headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
        && let Some(first) = xff.split(',').next().map(str::trim).filter(|s| !s.is_empty())
    {
        return first.to_string();
    }
    peer.ip().to_string()
}

fn is_request_https(headers: &HeaderMap, state: &WebAppState) -> bool {
    if state.running_bound.lock().is_some_and(|(_, tls)| tls) {
        return true;
    }
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|p| p.trim().eq_ignore_ascii_case("https"))
}

fn has_tls_pair(cfg: &WebServerConfig) -> bool {
    cfg.tls_cert_path.as_deref().is_some_and(|s| !s.trim().is_empty())
        && cfg.tls_key_path.as_deref().is_some_and(|s| !s.trim().is_empty())
}

fn load_web_config_from_runtime(runtime: &DeskHubRuntime) -> (WebServerConfig, Option<String>) {
    let settings = runtime.get_all_app_settings().unwrap_or_default();
    let bind_host = settings
        .get(SETTING_WEB_BIND)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "0.0.0.0".to_string());
    let port = settings
        .get(SETTING_WEB_PORT)
        .and_then(|s| s.trim().parse::<u16>().ok())
        .filter(|&p| p > 0)
        .unwrap_or(DEFAULT_WEB_PORT);
    let auto_start = settings
        .get(SETTING_WEB_ENABLED)
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let tls_cert_path = settings
        .get(SETTING_WEB_TLS_CERT)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let tls_key_path = settings
        .get(SETTING_WEB_TLS_KEY)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let password_hash = settings
        .get(SETTING_WEB_PASSWORD_HASH)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    (
        WebServerConfig {
            bind_host,
            port,
            auto_start,
            tls_cert_path,
            tls_key_path,
        },
        password_hash,
    )
}

fn persist_web_config(runtime: &DeskHubRuntime, cfg: &WebServerConfig) -> Result<(), String> {
    runtime
        .set_app_setting(SETTING_WEB_BIND, &cfg.bind_host)
        .map_err(|e| e.to_string())?;
    runtime
        .set_app_setting(SETTING_WEB_PORT, &cfg.port.to_string())
        .map_err(|e| e.to_string())?;
    runtime
        .set_app_setting(SETTING_WEB_ENABLED, if cfg.auto_start { "1" } else { "0" })
        .map_err(|e| e.to_string())?;
    runtime
        .set_app_setting(
            SETTING_WEB_TLS_CERT,
            cfg.tls_cert_path.as_deref().unwrap_or(""),
        )
        .map_err(|e| e.to_string())?;
    runtime
        .set_app_setting(
            SETTING_WEB_TLS_KEY,
            cfg.tls_key_path.as_deref().unwrap_or(""),
        )
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn build_access_urls(bind_host: &str, port: u16, tls: bool) -> Vec<String> {
    let scheme = if tls { "https" } else { "http" };
    let mut urls = Vec::new();
    let trimmed = bind_host.trim();
    if trimmed == "0.0.0.0" || trimmed == "::" {
        urls.push(format!("{scheme}://127.0.0.1:{port}"));
        for ip in discover_local_ipv4_addrs() {
            urls.push(format!("{scheme}://{ip}:{port}"));
        }
    } else {
        urls.push(format!("{scheme}://{trimmed}:{port}"));
    }
    urls
}

fn discover_local_ipv4_addrs() -> Vec<String> {
    let mut set = BTreeSet::new();
    // 探测默认出口局域网 IPv4（无需真正发包）
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0")
        && sock.connect("192.0.2.1:80").is_ok()
        && let Ok(local) = sock.local_addr()
        && let IpAddr::V4(v4) = local.ip()
        && !v4.is_loopback()
        && !v4.is_unspecified()
    {
        set.insert(v4.to_string());
    }
    set.into_iter().collect()
}

fn load_tls_acceptor(cert_path: &Path, key_path: &Path) -> Result<TlsAcceptor, String> {
    let cert_file = std::fs::File::open(cert_path)
        .map_err(|e| format!("读取 TLS 证书文件失败（{}）：{e}", cert_path.display()))?;
    let mut cert_reader = std::io::BufReader::new(cert_file);
    let certs: Vec<_> = rustls_pemfile::certs(&mut cert_reader)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("解析 TLS 证书 PEM 失败：{e}"))?;
    if certs.is_empty() {
        return Err("TLS 证书文件中未找到有效证书链。".into());
    }

    let key_file = std::fs::File::open(key_path)
        .map_err(|e| format!("读取 TLS 私钥文件失败（{}）：{e}", key_path.display()))?;
    let mut key_reader = std::io::BufReader::new(key_file);
    let key = rustls_pemfile::private_key(&mut key_reader)
        .map_err(|e| format!("解析 TLS 私钥 PEM 失败：{e}"))?
        .ok_or_else(|| "TLS 私钥文件中未找到有效私钥。".to_string())?;

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls_cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("初始化 TLS 协议版本失败：{e}"))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("构建 TLS 配置失败：{e}"))?;
    Ok(TlsAcceptor::from(Arc::new(tls_cfg)))
}

async fn serve_http(
    listener: TcpListener,
    router: Router,
    mut shut_rx: watch::Receiver<bool>,
) -> Result<(), String> {
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        while !*shut_rx.borrow() {
            if shut_rx.changed().await.is_err() {
                break;
            }
        }
    })
    .await
    .map_err(|e| e.to_string())
}

async fn serve_tls(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    router: Router,
    mut shut_rx: watch::Receiver<bool>,
) -> Result<(), String> {
    loop {
        tokio::select! {
            _ = shut_rx.changed() => {
                if *shut_rx.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let Ok((tcp, peer_addr)) = accepted else {
                    continue;
                };
                let acceptor_c = acceptor.clone();
                let svc = router.clone();
                tokio::spawn(async move {
                    let Ok(tls_stream) = acceptor_c.accept(tcp).await else {
                        return;
                    };
                    let io = TokioIo::new(tls_stream);
                    let hyper_svc = hyper::service::service_fn(move |mut req: hyper::Request<Incoming>| {
                        req.extensions_mut().insert(ConnectInfo(peer_addr));
                        let req = req.map(axum::body::Body::new);
                        let mut s = svc.clone();
                        async move { s.call(req).await }
                    });
                    let _ = AutoConnBuilder::new(TokioExecutor::new())
                        .serve_connection_with_upgrades(io, hyper_svc)
                        .await;
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use deskhub_rdp::DirtyRectFrame;
    use flate2::read::ZlibDecoder;
    use serde_json::Value;
    use std::io::Read;
    use uuid::Uuid;

    #[test]
    fn password_hash_and_rate_limiter_work() {
        assert!(hash_password("12345").is_err(), "short password must be rejected");
        let h = hash_password("DeskHub#2026").expect("hash");
        assert!(h.starts_with("pbkdf2$100000$"));
        assert!(verify_password_hash("DeskHub#2026", &h));
        assert!(!verify_password_hash("wrong-pass", &h));

        let store = WebAuthStore::new(Some(h));
        for _ in 0..4 {
            assert!(matches!(
                store.login("wrong", "1.2.3.4", "ua"),
                Err(LoginError::InvalidPassword { lockout_secs: None })
            ));
        }
        assert!(matches!(
            store.login("wrong", "1.2.3.4", "ua"),
            Err(LoginError::InvalidPassword {
                lockout_secs: Some(30)
            })
        ));
        assert!(matches!(
            store.login("DeskHub#2026", "1.2.3.4", "ua"),
            Err(LoginError::RateLimited(_))
        ));

        let tok = store
            .login("DeskHub#2026", "5.6.7.8", "ua")
            .expect("other IP login succeeds");
        assert!(store.validate_session(&tok));
        assert_eq!(store.active_session_count(), 1);
        assert_eq!(store.revoke_all_sessions(), 1);
        assert!(!store.validate_session(&tok));
    }

    #[test]
    fn rdp_web_frame_compresses_large_frames_and_roundtrips() {
        let sid = Uuid::new_v4();
        let frame = DirtyRectFrame {
            session_id: sid,
            x: 10,
            y: 20,
            width: 128,
            height: 64,
            rgba: bytes::Bytes::from(vec![0x42u8; 128 * 64 * 4]),
        };
        let encoded = encode_web_rdp_frame(&frame);
        assert_eq!(&encoded[..4], &RDP_ZLIB_MAGIC);
        assert!(encoded.len() < 1024, "expected >30x compression, got {}", encoded.len());

        let raw_len = u32::from_le_bytes([encoded[4], encoded[5], encoded[6], encoded[7]]) as usize;
        let mut dec = ZlibDecoder::new(&encoded[8..]);
        let mut out = Vec::new();
        dec.read_to_end(&mut out).expect("inflate");
        assert_eq!(out.len(), raw_len);
        assert_eq!(out, frame.encode_binary());
    }

    #[tokio::test]
    async fn web_server_enforces_auth_csrf_and_serves_rpc() {
        let dir = std::env::temp_dir().join(format!("deskhub-web-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let db_path = dir.join("deskhub.db");
        let hub = Arc::new(WebEventHub::new());
        let rt = Arc::new(DeskHubRuntime::initialize(Some(db_path.as_path()), hub.clone()).expect("init"));

        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, b"<html>DeskHub Web Test</html>").unwrap();
        let gz_bytes: &'static [u8] = Box::leak(gz.finish().unwrap().into_boxed_slice());
        let assets_slice: &'static [EmbeddedAsset] = Box::leak(
            vec![EmbeddedAsset {
                path: "/index.html",
                content_type: "text/html; charset=utf-8",
                gzip_bytes: gz_bytes,
            }]
            .into_boxed_slice(),
        );

        let mgr = WebServerManager::new(rt, hub, EmbeddedWebAssets::from_slice(assets_slice));
        assert!(
            mgr.start().await.is_err(),
            "must refuse starting without password"
        );
        mgr.save_config(WebServerConfigPatch {
            bind_host: Some("127.0.0.1".into()),
            port: Some(18923),
            auto_start: Some(false),
            tls_cert_path: None,
            tls_key_path: None,
        })
        .expect("save config");
        mgr.set_password("SuperSecret#99", true).expect("set pwd");
        let st = mgr.start().await.expect("start web server");
        assert!(st.running);
        let base = format!("http://{}", st.bound_addr.unwrap());

        let client = reqwest::Client::builder()
            .build()
            .expect("http client");

        // 1. 静态页面正常返回
        let html = client.get(&base).send().await.unwrap().text().await.unwrap();
        assert!(html.contains("DeskHub Web Test"));

        // 2. 未登录调 RPC 返回 401
        let unauth = client
            .post(format!("{base}/api/rpc/get_runtime_info"))
            .header("X-DeskHub-Rpc", "1")
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // 3. 登录拿 HttpOnly Cookie
        let login_resp = client
            .post(format!("{base}/api/auth/login"))
            .json(&json!({ "password": "SuperSecret#99" }))
            .send()
            .await
            .unwrap();
        assert_eq!(login_resp.status(), StatusCode::OK);
        let set_cookie = login_resp
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let cookie_kv = set_cookie.split(';').next().unwrap().to_string();
        assert!(set_cookie.contains("HttpOnly"));

        // 4. 缺少 X-DeskHub-Rpc 头被 CSRF 拦截返回 403
        let no_csrf = client
            .post(format!("{base}/api/rpc/get_runtime_info"))
            .header(header::COOKIE, &cookie_kv)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(no_csrf.status(), StatusCode::FORBIDDEN);

        // 5. 携带 Cookie + CSRF 头成功调用 RPC 并拿到当前编译版本号
        let rpc_ok = client
            .post(format!("{base}/api/rpc/get_runtime_info"))
            .header(header::COOKIE, &cookie_kv)
            .header("X-DeskHub-Rpc", "1")
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(rpc_ok.status(), StatusCode::OK);
        let info: Value = rpc_ok.json().await.unwrap();
        assert_eq!(info["appVersion"], env!("CARGO_PKG_VERSION"));

        // 6. KRP proxy 无活跃 KRP 端口时返回 503（零 SSRF）
        let krp_unavail = client
            .get(format!("{base}/api/krp/frame-ws"))
            .header(header::COOKIE, &cookie_kv)
            .send()
            .await
            .unwrap();
        assert!(
            krp_unavail.status() == StatusCode::SERVICE_UNAVAILABLE
                || krp_unavail.status() == StatusCode::BAD_REQUEST
        );

        mgr.stop().await;
        assert!(!mgr.status().running);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
