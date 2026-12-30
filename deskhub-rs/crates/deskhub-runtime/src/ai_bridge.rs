//! 将 `deskhub-ssh` 会话（独立 exec 通道 + SFTP）桥接为 `deskhub-ai::RemoteExecutor`，
//! 并将 `AgentEvent` 转发到 `UiEventBridge`（铁律 #1/#3：零 Tauri 依赖）。

use std::sync::Arc;
use std::time::Duration;

use deskhub_ai::{AgentEvent, AgentEventSink, BoxFuture, RemoteExecResult, RemoteExecutor};
use deskhub_ssh::SshSessionHandle;
use uuid::Uuid;

use crate::{AppEvent, UiEventBridge};

pub struct SshRemoteExecutor {
    handle: SshSessionHandle,
}

impl SshRemoteExecutor {
    pub fn new(handle: SshSessionHandle) -> Self {
        Self { handle }
    }
}

impl RemoteExecutor for SshRemoteExecutor {
    fn exec<'a>(
        &'a self,
        command: &'a str,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<RemoteExecResult, String>> {
        let cmd = command.to_string();
        Box::pin(async move {
            let out = self
                .handle
                .exec(cmd, timeout)
                .await
                .map_err(|e| e.to_string())?;
            Ok(RemoteExecResult {
                exit_code: out.exit_code,
                stdout: out.stdout,
                stderr: out.stderr,
                timed_out: out.timed_out,
            })
        })
    }

    fn read_file<'a>(&'a self, path: &'a str, max_bytes: usize) -> BoxFuture<'a, Result<String, String>> {
        let p = path.to_string();
        Box::pin(async move {
            let sftp = self.handle.open_sftp().await.map_err(|e| e.to_string())?;
            sftp.read_text(&p, max_bytes).await.map_err(|e| e.to_string())
        })
    }

    fn read_file_strict<'a>(&'a self, path: &'a str, max_bytes: usize) -> BoxFuture<'a, Result<String, String>> {
        let p = path.to_string();
        Box::pin(async move {
            let sftp = self.handle.open_sftp().await.map_err(|e| e.to_string())?;
            sftp.read_text_strict(&p, max_bytes)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn write_file<'a>(&'a self, path: &'a str, content: &'a str) -> BoxFuture<'a, Result<(), String>> {
        let p = path.to_string();
        let c = content.to_string();
        Box::pin(async move {
            let sftp = self.handle.open_sftp().await.map_err(|e| e.to_string())?;
            sftp.write_text(&p, &c).await.map_err(|e| e.to_string())
        })
    }
}

pub struct RuntimeAgentSink {
    session_id: Uuid,
    bridge: Arc<dyn UiEventBridge>,
}

impl RuntimeAgentSink {
    pub fn new(session_id: Uuid, bridge: Arc<dyn UiEventBridge>) -> Self {
        Self { session_id, bridge }
    }
}

impl AgentEventSink for RuntimeAgentSink {
    fn on_event(&self, event: AgentEvent) {
        self.bridge.emit_event(AppEvent::AiAgentEvent {
            session_id: self.session_id,
            event,
        });
    }
}
