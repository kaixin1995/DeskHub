use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use deskhub_domain::RemoteSessionState;
use russh::client;
use russh::keys::ssh_key::PublicKey;
use russh::{ChannelMsg, Disconnect};
use russh_sftp::client::SftpSession;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use uuid::Uuid;

use crate::monitor::{
    HostSystemInfo, POSIX_HOST_INFO_SCRIPT, POSIX_MONITOR_SCRIPT, ResourceFrameParser,
    SshResourceFrame, parse_host_system_info,
};
use crate::osc7::Osc7Tracker;
use crate::sftp::SftpClient;

#[derive(Debug, Error)]
pub enum SshError {
    #[error("SSH 协议错误：{0}")]
    Protocol(String),
    #[error("主机密钥校验被拒绝：{0}")]
    HostKeyRejected(String),
    #[error("认证失败：{0}")]
    AuthFailed(String),
    #[error("SFTP 错误：{0}")]
    Sftp(String),
    #[error("命令执行超时")]
    Timeout,
    #[error("操作已取消")]
    Cancelled,
    #[error("会话未连接")]
    NotConnected,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshConnectRequest {
    pub session_id: Uuid,
    pub title: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: Option<String>,
    pub private_key_path: Option<String>,
    pub passphrase: Option<String>,
    pub cols: u32,
    pub rows: u32,
}

/// 主机密钥确认请求（红线 #15：未知或变更指纹必须人工确认，无回调一律拒绝）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostKeyVerifyInfo {
    pub host: String,
    pub port: u16,
    pub key_type: String,
    pub fingerprint_sha256: String,
}

/// 交互式 SSH 凭据请求（当快速连接或服务器未绑定凭据/密码时触发应用内弹窗，绝不直接失败）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SshAuthRequest {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct SshAuthResponse {
    pub username: String,
    pub password: Option<String>,
    pub private_key_path: Option<String>,
    pub passphrase: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

/// 抽象终端输出槽（铁律 #3：零 UI 依赖，阶段一接 Tauri xterm.js，阶段二接 libghostty-vt）。
pub trait TerminalSink: Send + Sync + 'static {
    fn on_state(&self, session_id: Uuid, state: RemoteSessionState, error: Option<String>);
    fn on_stdout(&self, session_id: Uuid, data: Bytes);
    fn verify_host_key(&self, session_id: Uuid, info: HostKeyVerifyInfo) -> oneshot::Receiver<bool>;

    fn on_authenticate(
        &self,
        _session_id: Uuid,
        _req: SshAuthRequest,
    ) -> oneshot::Receiver<Option<SshAuthResponse>> {
        let (tx, rx) = oneshot::channel();
        let _ = tx.send(None);
        rx
    }

    fn on_cwd_changed(&self, _session_id: Uuid, _cwd: String) {}
    fn on_host_info(&self, _session_id: Uuid, _info: HostSystemInfo) {}
    fn on_resource_frame(&self, _session_id: Uuid, _frame: SshResourceFrame) {}
}

enum SshControlMsg {
    Input(Vec<u8>),
    Resize { cols: u32, rows: u32 },
    Exec {
        command: String,
        timeout: Duration,
        reply: oneshot::Sender<Result<ExecOutput, SshError>>,
    },
    OpenSftp {
        reply: oneshot::Sender<Result<Arc<SftpClient>, SshError>>,
    },
    SetMonitorEnabled(bool),
    Disconnect,
}

#[derive(Clone)]
pub struct SshSessionHandle {
    pub session_id: Uuid,
    tx: mpsc::UnboundedSender<SshControlMsg>,
}

impl SshSessionHandle {
    pub fn send_input(&self, data: Vec<u8>) -> Result<(), SshError> {
        self.tx
            .send(SshControlMsg::Input(data))
            .map_err(|_| SshError::NotConnected)
    }

    pub fn resize(&self, cols: u32, rows: u32) -> Result<(), SshError> {
        self.tx
            .send(SshControlMsg::Resize { cols, rows })
            .map_err(|_| SshError::NotConnected)
    }

    /// 在独立 exec 通道执行命令（不干扰交互式 PTY，供 AI Agent 与诊断使用）。
    pub async fn exec(&self, command: String, timeout: Duration) -> Result<ExecOutput, SshError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(SshControlMsg::Exec {
                command,
                timeout,
                reply,
            })
            .map_err(|_| SshError::NotConnected)?;
        rx.await.map_err(|_| SshError::NotConnected)?
    }

    /// 懒加载并复用同一 SSH 连接上的 SFTP 客户端。
    pub async fn open_sftp(&self) -> Result<Arc<SftpClient>, SshError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(SshControlMsg::OpenSftp { reply })
            .map_err(|_| SshError::NotConnected)?;
        rx.await.map_err(|_| SshError::NotConnected)?
    }

    pub fn set_monitor_enabled(&self, enabled: bool) {
        let _ = self.tx.send(SshControlMsg::SetMonitorEnabled(enabled));
    }

    pub fn disconnect(&self) {
        let _ = self.tx.send(SshControlMsg::Disconnect);
    }
}

struct ClientHandler {
    session_id: Uuid,
    host: String,
    port: u16,
    sink: Arc<dyn TerminalSink>,
}

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKey,
    ) -> Result<bool, Self::Error> {
        let fp = server_public_key
            .fingerprint(russh::keys::HashAlg::Sha256)
            .to_string();
        let key_type = server_public_key.algorithm().to_string();
        let rx = self.sink.verify_host_key(
            self.session_id,
            HostKeyVerifyInfo {
                host: self.host.clone(),
                port: self.port,
                key_type,
                fingerprint_sha256: fp,
            },
        );
        // 红线 #15：弹窗关闭/发送端丢弃一律视为拒绝
        Ok(rx.await.unwrap_or(false))
    }
}

async fn run_exec_on_handle(
    handle: &client::Handle<ClientHandler>,
    command: &str,
    timeout: Duration,
) -> Result<ExecOutput, SshError> {
    let mut ch = handle
        .channel_open_session()
        .await
        .map_err(|e| SshError::Protocol(format!("打开 exec 通道失败：{e}")))?;
    ch.exec(true, command)
        .await
        .map_err(|e| SshError::Protocol(format!("启动远端命令失败：{e}")))?;

    let mut stdout = Vec::<u8>::new();
    let mut stderr = Vec::<u8>::new();
    let mut exit_code: i32 = 0;
    const MAX_CAPTURE: usize = 512 * 1024;

    let read_fut = async {
        while let Some(msg) = ch.wait().await {
            match msg {
                ChannelMsg::Data { data } => {
                    if stdout.len() < MAX_CAPTURE {
                        let keep = (MAX_CAPTURE - stdout.len()).min(data.len());
                        stdout.extend_from_slice(&data[..keep]);
                    }
                }
                ChannelMsg::ExtendedData { data, .. } => {
                    if stderr.len() < MAX_CAPTURE {
                        let keep = (MAX_CAPTURE - stderr.len()).min(data.len());
                        stderr.extend_from_slice(&data[..keep]);
                    }
                }
                ChannelMsg::ExitStatus { exit_status } => {
                    exit_code = exit_status as i32;
                }
                ChannelMsg::Eof | ChannelMsg::Close => break,
                _ => {}
            }
        }
    };

    let timed_out = tokio::time::timeout(timeout, read_fut).await.is_err();
    if timed_out {
        let _ = ch.close().await;
    }

    Ok(ExecOutput {
        exit_code: if timed_out { -1 } else { exit_code },
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
        timed_out,
    })
}

fn spawn_monitor_task(
    session_id: Uuid,
    handle: Arc<client::Handle<ClientHandler>>,
    sink: Arc<dyn TerminalSink>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // 先采一次静态主机信息
        if let Ok(info_out) =
            run_exec_on_handle(&handle, POSIX_HOST_INFO_SCRIPT, Duration::from_secs(8)).await
            && !info_out.stdout.is_empty() {
                sink.on_host_info(session_id, parse_host_system_info(&info_out.stdout));
            }

        // 启动独立 POSIX 资源流通道（红线 #19：显式 PATH + 2s/帧）
        let Ok(mut ch) = handle.channel_open_session().await else {
            return;
        };
        if ch.exec(true, POSIX_MONITOR_SCRIPT).await.is_err() {
            return;
        }

        let mut parser = ResourceFrameParser::default();
        let mut buf = String::new();
        while let Some(msg) = ch.wait().await {
            match msg {
                ChannelMsg::Data { data } => {
                    buf.push_str(&String::from_utf8_lossy(&data));
                    while let Some(end_idx) = buf.find("__DH_FRAME_END__") {
                        let block = buf[..end_idx + "__DH_FRAME_END__".len()].to_string();
                        buf.drain(..end_idx + "__DH_FRAME_END__".len());
                        if let Some(frame) = parser.parse_frame(&block, 2.0) {
                            sink.on_resource_frame(session_id, frame);
                        }
                    }
                    if buf.len() > 64 * 1024 {
                        buf.clear();
                    }
                }
                ChannelMsg::Eof | ChannelMsg::Close => break,
                _ => {}
            }
        }
    })
}

/// 启动异步 SSH 会话（独立 Tokio 任务，严禁阻塞 UI 线程，红线 #18）。
/// 防御式设计：若调用方线程未进入 Tokio 运行时（如同步回调线程），自动回退到独立后台 Tokio 线程，杜绝 panic 闪退。
pub fn spawn_ssh_session(
    req: SshConnectRequest,
    sink: Arc<dyn TerminalSink>,
) -> SshSessionHandle {
    let (tx, mut rx) = mpsc::unbounded_channel::<SshControlMsg>();
    let session_id = req.session_id;

    let task_fut = async move {
        sink.on_state(session_id, RemoteSessionState::Connecting, None);

        let config = Arc::new(client::Config {
            inactivity_timeout: Some(Duration::from_secs(300)),
            keepalive_interval: Some(Duration::from_secs(15)),
            keepalive_max: 3,
            ..Default::default()
        });

        let handler = ClientHandler {
            session_id,
            host: req.host.clone(),
            port: req.port,
            sink: sink.clone(),
        };

        // 阶段 1：TCP 建连受 20s 超时与主动取消控制；
        // 阶段 2：SSH 握手含主机密钥人工确认弹窗（红线 #15），不受 20s 强杀，且关闭标签页可立即中断。
        let tcp_stream = {
            let connect_fut = tokio::time::timeout(
                Duration::from_secs(20),
                tokio::net::TcpStream::connect((req.host.as_str(), req.port)),
            );
            tokio::pin!(connect_fut);
            loop {
                tokio::select! {
                    res = &mut connect_fut => match res {
                        Ok(Ok(stream)) => break stream,
                        Ok(Err(e)) => {
                            sink.on_state(
                                session_id,
                                RemoteSessionState::Failed,
                                Some(format!("连接失败：{e}")),
                            );
                            return;
                        }
                        Err(_) => {
                            sink.on_state(
                                session_id,
                                RemoteSessionState::Failed,
                                Some("SSH 连接超时（20秒）".into()),
                            );
                            return;
                        }
                    },
                    ctrl = rx.recv() => {
                        if matches!(ctrl, None | Some(SshControlMsg::Disconnect)) {
                            sink.on_state(session_id, RemoteSessionState::Disconnected, None);
                            return;
                        }
                    }
                }
            }
        };

        let mut session = {
            let handshake_fut = client::connect_stream(config, tcp_stream, handler);
            tokio::pin!(handshake_fut);
            loop {
                tokio::select! {
                    res = &mut handshake_fut => match res {
                        Ok(s) => break s,
                        Err(e) => {
                            sink.on_state(
                                session_id,
                                RemoteSessionState::Failed,
                                Some(format!("SSH 握手失败：{e}")),
                            );
                            return;
                        }
                    },
                    ctrl = rx.recv() => {
                        if matches!(ctrl, None | Some(SshControlMsg::Disconnect)) {
                            sink.on_state(session_id, RemoteSessionState::Disconnected, None);
                            return;
                        }
                    }
                }
            }
        };

        // 若未预先提供私钥或密码（如快速连接或服务器未绑定密码），在已建立的 SSH 通道上弹出交互式认证窗口
        let mut eff_username = req.username.clone();
        let mut eff_password = req.password.clone();
        let mut eff_key_path = req.private_key_path.clone();
        let mut eff_passphrase = req.passphrase.clone();

        let has_initial_key = eff_key_path
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        if !has_initial_key && eff_password.is_none() {
            let auth_rx = sink.on_authenticate(
                session_id,
                SshAuthRequest {
                    host: req.host.clone(),
                    port: req.port,
                    username: eff_username.clone(),
                    reason: "请提供 SSH 登录凭据".into(),
                },
            );
            tokio::pin!(auth_rx);
            loop {
                tokio::select! {
                    res = &mut auth_rx => match res {
                        Ok(Some(resp)) => {
                            if !resp.username.trim().is_empty() {
                                eff_username = resp.username.trim().to_string();
                            }
                            eff_password = resp.password;
                            eff_key_path = resp.private_key_path;
                            eff_passphrase = resp.passphrase;
                            break;
                        }
                        Ok(None) | Err(_) => {
                            let _ = session.disconnect(Disconnect::ByApplication, "Auth cancelled", "en").await;
                            sink.on_state(
                                session_id,
                                RemoteSessionState::Failed,
                                Some("已取消 SSH 身份验证".into()),
                            );
                            return;
                        }
                    },
                    ctrl = rx.recv() => {
                        if matches!(ctrl, None | Some(SshControlMsg::Disconnect)) {
                            let _ = session.disconnect(Disconnect::ByApplication, "User disconnected", "en").await;
                            sink.on_state(session_id, RemoteSessionState::Disconnected, None);
                            return;
                        }
                    }
                }
            }
        }

        // 认证：优先私钥（若有，兼容 OpenSSH 8.8+ rsa-sha2-256/512 协商），回落密码与 keyboard-interactive（PAM）
        let mut authed = false;
        let mut auth_error_msg: Option<String> = None;
        if let Some(key_path) = eff_key_path.as_deref().filter(|s| !s.trim().is_empty()) {
            match russh::keys::load_secret_key(key_path, eff_passphrase.as_deref()) {
                Ok(key) => {
                    let hash_alg = if key.algorithm().is_rsa() {
                        session.best_supported_rsa_hash().await.ok().flatten().flatten()
                    } else {
                        None
                    };
                    let key_with_alg =
                        russh::keys::PrivateKeyWithHashAlg::new(Arc::new(key), hash_alg);
                    match session.authenticate_publickey(&eff_username, key_with_alg).await {
                        Ok(res) if res.success() => authed = true,
                        Ok(_) => {
                            auth_error_msg = Some("SSH 私钥认证被远端主机拒绝".into());
                        }
                        Err(e) => {
                            auth_error_msg = Some(format!("SSH 私钥认证异常：{e}"));
                        }
                    }
                }
                Err(e) => {
                    sink.on_state(
                        session_id,
                        RemoteSessionState::Failed,
                        Some(format!("读取私钥失败：{e}")),
                    );
                    return;
                }
            }
        }

        if !authed
            && let Some(pw) = eff_password.as_deref()
        {
            match session.authenticate_password(&eff_username, pw).await {
                Ok(res) if res.success() => authed = true,
                Ok(_) => {
                    // 部分 Linux/PAM 主机禁用纯 password 而要求 keyboard-interactive，自动回退尝试
                    match session
                        .authenticate_keyboard_interactive_start(&eff_username, None)
                        .await
                    {
                        Ok(mut ki_resp) => {
                            for _ in 0..4 {
                                match ki_resp {
                                    client::KeyboardInteractiveAuthResponse::Success => {
                                        authed = true;
                                        break;
                                    }
                                    client::KeyboardInteractiveAuthResponse::InfoRequest {
                                        prompts,
                                        ..
                                    } => {
                                        let answers: Vec<String> = prompts
                                            .iter()
                                            .map(|p| {
                                                if p.prompt.is_empty() {
                                                    String::new()
                                                } else {
                                                    pw.to_string()
                                                }
                                            })
                                            .collect();
                                        match session
                                            .authenticate_keyboard_interactive_respond(answers)
                                            .await
                                        {
                                            Ok(next) => ki_resp = next,
                                            Err(e) => {
                                                auth_error_msg =
                                                    Some(format!("SSH 交互式认证异常：{e}"));
                                                break;
                                            }
                                        }
                                    }
                                    client::KeyboardInteractiveAuthResponse::Failure { .. } => {
                                        auth_error_msg = Some("SSH 用户名或密码不正确".into());
                                        break;
                                    }
                                }
                            }
                        }
                        Err(_) => {
                            auth_error_msg = Some("SSH 用户名或密码不正确".into());
                        }
                    }
                    if !authed {
                        sink.on_state(
                            session_id,
                            RemoteSessionState::Failed,
                            Some(auth_error_msg.unwrap_or_else(|| "SSH 用户名或密码不正确".into())),
                        );
                        return;
                    }
                }
                Err(e) => {
                    sink.on_state(
                        session_id,
                        RemoteSessionState::Failed,
                        Some(format!("认证异常：{e}")),
                    );
                    return;
                }
            }
        }

        if !authed {
            sink.on_state(
                session_id,
                RemoteSessionState::Failed,
                Some(auth_error_msg.unwrap_or_else(|| "未提供有效的 SSH 凭据".into())),
            );
            return;
        }

        let session = Arc::new(session);
        let mut channel = match session.channel_open_session().await {
            Ok(c) => c,
            Err(e) => {
                sink.on_state(
                    session_id,
                    RemoteSessionState::Failed,
                    Some(format!("打开 Shell 通道失败：{e}")),
                );
                return;
            }
        };

        let cols = req.cols.max(20);
        let rows = req.rows.max(5);
        if let Err(e) = channel
            .request_pty(false, "xterm-256color", cols, rows, 0, 0, &[])
            .await
        {
            sink.on_state(
                session_id,
                RemoteSessionState::Failed,
                Some(format!("分配 PTY 失败：{e}")),
            );
            return;
        }
        if let Err(e) = channel.request_shell(false).await {
            sink.on_state(
                session_id,
                RemoteSessionState::Failed,
                Some(format!("启动远端 Shell 失败：{e}")),
            );
            return;
        }

        sink.on_state(session_id, RemoteSessionState::Connected, None);

        let sftp_slot: Arc<AsyncMutex<Option<Arc<SftpClient>>>> = Arc::new(AsyncMutex::new(None));
        let mut monitor_task: Option<tokio::task::JoinHandle<()>> =
            Some(spawn_monitor_task(session_id, session.clone(), sink.clone()));
        let mut osc7 = Osc7Tracker::default();
        let mut utf8_carry = Vec::<u8>::with_capacity(4);

        loop {
            tokio::select! {
                maybe_ctrl = rx.recv() => {
                    let Some(msg) = maybe_ctrl else {
                        let _ = channel.eof().await;
                        let _ = session.disconnect(Disconnect::ByApplication, "Handle dropped", "en").await;
                        break;
                    };
                    match msg {
                        SshControlMsg::Input(data) => {
                            if let Err(e) = channel.data(&data[..]).await {
                                tracing::warn!(?e, "SSH write failed");
                                break;
                            }
                        }
                        SshControlMsg::Resize { cols, rows } => {
                            let _ = channel.window_change(cols.max(10), rows.max(4), 0, 0).await;
                        }
                        SshControlMsg::Exec { command, timeout, reply } => {
                            let h = session.clone();
                            tokio::spawn(async move {
                                let res = run_exec_on_handle(&h, &command, timeout).await;
                                let _ = reply.send(res);
                            });
                        }
                        SshControlMsg::OpenSftp { reply } => {
                            let h = session.clone();
                            let slot = sftp_slot.clone();
                            tokio::spawn(async move {
                                let mut guard = slot.lock().await;
                                if let Some(existing) = guard.as_ref() {
                                    let _ = reply.send(Ok(existing.clone()));
                                    return;
                                }
                                let res = async {
                                    let sftp_ch = h
                                        .channel_open_session()
                                        .await
                                        .map_err(|e| SshError::Sftp(format!("打开 SFTP 通道失败：{e}")))?;
                                    sftp_ch
                                        .request_subsystem(true, "sftp")
                                        .await
                                        .map_err(|e| SshError::Sftp(format!("启动 SFTP 子系统失败：{e}")))?;
                                    let sftp = SftpSession::new(sftp_ch.into_stream())
                                        .await
                                        .map_err(|e| SshError::Sftp(format!("SFTP 握手失败：{e}")))?;
                                    Ok::<_, SshError>(Arc::new(SftpClient::from_session(sftp)))
                                }.await;
                                if let Ok(client) = &res {
                                    *guard = Some(client.clone());
                                }
                                let _ = reply.send(res);
                            });
                        }
                        SshControlMsg::SetMonitorEnabled(enabled) => {
                            if enabled && monitor_task.as_ref().is_none_or(|t| t.is_finished()) {
                                monitor_task = Some(spawn_monitor_task(session_id, session.clone(), sink.clone()));
                            } else if !enabled
                                && let Some(t) = monitor_task.take() {
                                    t.abort();
                                }
                        }
                        SshControlMsg::Disconnect => {
                            if let Some(t) = monitor_task.take() {
                                t.abort();
                            }
                            let _ = channel.eof().await;
                            let _ = session.disconnect(Disconnect::ByApplication, "User disconnected", "en").await;
                            sink.on_state(session_id, RemoteSessionState::Disconnected, None);
                            return;
                        }
                    }
                }
                maybe_msg = channel.wait() => {
                    match maybe_msg {
                        Some(ChannelMsg::Data { data }) => {
                            let valid_bytes = decode_utf8_stream_chunk(&mut utf8_carry, &data);
                            if !valid_bytes.is_empty() {
                                if let Ok(text) = std::str::from_utf8(&valid_bytes)
                                    && let Some(cwd) = osc7.feed(text) {
                                        sink.on_cwd_changed(session_id, cwd);
                                    }
                                sink.on_stdout(session_id, Bytes::from(valid_bytes));
                            }
                        }
                        Some(ChannelMsg::ExtendedData { data, .. }) => {
                            let valid_bytes = decode_utf8_stream_chunk(&mut utf8_carry, &data);
                            if !valid_bytes.is_empty() {
                                sink.on_stdout(session_id, Bytes::from(valid_bytes));
                            }
                        }
                        Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => {
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }

        if let Some(t) = monitor_task.take() {
            t.abort();
        }
        sink.on_state(session_id, RemoteSessionState::Disconnected, None);
    };

    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn(task_fut);
        }
        Err(_) => {
            let spawn_res = std::thread::Builder::new()
                .name(format!("deskhub-ssh-{}", &session_id.simple().to_string()[..8]))
                .spawn(move || match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => {
                        rt.block_on(task_fut);
                    }
                    Err(e) => {
                        tracing::error!(error = %e, "Failed to build fallback Tokio runtime for SSH session");
                    }
                });
            if let Err(e) = spawn_res {
                tracing::error!(error = %e, "Failed to spawn fallback SSH runtime thread");
            }
        }
    }

    SshSessionHandle { session_id, tx }
}

/// 跨 TCP 分片 UTF-8 字节流拼接器：若尾部出现未完整的多字节 UTF-8 字符（如中文 3 字节被劈成 2+1），
/// 暂存 1–3 字节至下个数据包合并输出，彻底杜绝终端乱码 ``。
fn decode_utf8_stream_chunk(carry: &mut Vec<u8>, chunk: &[u8]) -> Vec<u8> {
    if chunk.is_empty() {
        return Vec::new();
    }
    let combined: Vec<u8> = if carry.is_empty() {
        chunk.to_vec()
    } else {
        let mut buf = Vec::with_capacity(carry.len() + chunk.len());
        buf.extend_from_slice(carry);
        buf.extend_from_slice(chunk);
        carry.clear();
        buf
    };

    match std::str::from_utf8(&combined) {
        Ok(_) => combined,
        Err(err) => {
            let valid_up_to = err.valid_up_to();
            if err.error_len().is_none() && combined.len() - valid_up_to <= 3 {
                // 尾部是不完整的多字节 UTF-8 序列：先吐出前面完整部分，剩余 1–3 字节留给下一个 chunk
                carry.extend_from_slice(&combined[valid_up_to..]);
                combined[..valid_up_to].to_vec()
            } else {
                // 中间确实存在非 UTF-8 字节：从末尾回溯最多 3 字节查找不完整的多字节 UTF-8 引导字节
                let max_back = combined.len().min(3);
                for back in 1..=max_back {
                    let idx = combined.len() - back;
                    let b = combined[idx];
                    // 跳过续字节 10xxxxxx，仅检查多字节引导字节 (11xxxxxx)
                    if (b & 0xC0) == 0x80 {
                        continue;
                    }
                    if let Err(tail_err) = std::str::from_utf8(&combined[idx..])
                        && tail_err.valid_up_to() == 0
                        && tail_err.error_len().is_none()
                    {
                        carry.extend_from_slice(&combined[idx..]);
                        return String::from_utf8_lossy(&combined[..idx]).into_owned().into_bytes();
                    }
                    break;
                }
                String::from_utf8_lossy(&combined).into_owned().into_bytes()
            }
        }
    }
}

#[cfg(test)]
mod utf8_stream_tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn reassembles_split_multibyte_chinese_utf8_across_packets() {
        let original = "你好世界DeskHub🚀";
        let raw = original.as_bytes();
        let mut carry = Vec::new();
        let mut out = Vec::new();
        // 极端分片：每 2 字节劈一刀，强制劈断 3 字节中文和 4 字节 emoji
        for part in raw.chunks(2) {
            out.extend_from_slice(&decode_utf8_stream_chunk(&mut carry, part));
        }
        assert!(carry.is_empty());
        assert_eq!(String::from_utf8(out).unwrap(), original);
    }

    struct RecordingSink {
        states: Mutex<Vec<(RemoteSessionState, Option<String>)>>,
    }

    impl TerminalSink for RecordingSink {
        fn on_state(&self, _session_id: Uuid, state: RemoteSessionState, error: Option<String>) {
            self.states.lock().unwrap().push((state, error));
        }
        fn on_stdout(&self, _session_id: Uuid, _data: Bytes) {}
        fn verify_host_key(&self, _session_id: Uuid, _info: HostKeyVerifyInfo) -> oneshot::Receiver<bool> {
            let (tx, rx) = oneshot::channel();
            let _ = tx.send(false);
            rx
        }
    }

    #[test]
    fn spawn_ssh_session_does_not_panic_outside_tokio_runtime() {
        // 回归测试：在无 Tokio 运行时的普通 OS 线程（模拟同步 Tauri 命令）调用 spawn_ssh_session 绝不可 panic 闪退
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let unused_port = listener.local_addr().unwrap().port();
        drop(listener);

        let sink = Arc::new(RecordingSink {
            states: Mutex::new(Vec::new()),
        });
        let sink_clone = sink.clone();
        let handle = std::thread::spawn(move || {
            spawn_ssh_session(
                SshConnectRequest {
                    session_id: Uuid::new_v4(),
                    title: "sync-thread-check".into(),
                    host: "127.0.0.1".into(),
                    port: unused_port,
                    username: "root".into(),
                    password: Some("dummy".into()),
                    private_key_path: None,
                    passphrase: None,
                    cols: 80,
                    rows: 24,
                },
                sink_clone,
            )
        })
        .join()
        .expect("spawn_ssh_session must not panic outside Tokio runtime");

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let states = sink.states.lock().unwrap().clone();
            if states.iter().any(|(s, _)| *s == RemoteSessionState::Failed) {
                assert!(
                    states.iter().any(|(s, _)| *s == RemoteSessionState::Connecting),
                    "should emit Connecting before Failed: {states:?}"
                );
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for Failed state: {states:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        handle.disconnect();
    }
}
