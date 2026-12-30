//! Pi 架构 Linux AI 运维 Agent（严守红线 #21-#26）。

pub mod agent;
pub mod client;
pub mod diff;
pub mod sanitize;
pub mod session_store;
pub mod skills;

pub use agent::*;
pub use client::*;
pub use diff::*;
pub use sanitize::*;
pub use session_store::*;
pub use skills::*;

use std::time::Duration;

/// 红线 #21：流式 SSE 严禁设总超时，使用 60 秒空闲超时（收到任意 chunk 即续期）。
pub const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// 非流式请求（模型列表/连接测试/摘要压缩）总超时。
pub const COMPLETE_TOTAL_TIMEOUT: Duration = Duration::from_secs(60);
/// 自动上下文压缩触发阈值（80%）。
pub const AUTO_COMPACTION_RATIO: f64 = 0.80;

/// 构建不设全局总超时的 Reqwest 客户端（红线 #21：防止长流式回复被腰斩，自动注册 ring TLS provider）。
pub fn build_streaming_http_client() -> Result<reqwest::Client, reqwest::Error> {
    static INIT_TLS: std::sync::Once = std::sync::Once::new();
    INIT_TLS.call_once(|| {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .build()
}
