use std::sync::Arc;

use bytes::{BufMut, Bytes, BytesMut};
use deskhub_domain::{RemoteSessionState, ServerSettings};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum RdpError {
    #[error("RDP 后端不可用：{0}")]
    BackendUnavailable(String),
    #[error("RDP 连接失败：{0}")]
    ConnectFailed(String),
    #[error("RDP 会话未连接")]
    NotConnected,
    #[error("截图失败：{0}")]
    ScreenshotFailed(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdpConnectConfig {
    pub session_id: Uuid,
    pub title: String,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub domain: Option<String>,
    pub password: Option<String>,
    pub width: u32,
    pub height: u32,
    pub settings: ServerSettings,
    pub gateway_hostname: Option<String>,
    pub gateway_port: u16,
    #[serde(default)]
    pub gateway_username: Option<String>,
    #[serde(default)]
    pub gateway_domain: Option<String>,
    #[serde(default)]
    pub gateway_password: Option<String>,
    pub ignore_certificate: bool,
}

#[derive(Debug, Clone)]
pub struct DirtyRectFrame {
    pub session_id: Uuid,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    /// 紧凑排列的 RGBA8888 像素（长度 = width * height * 4）。
    pub rgba: Bytes,
}

/// 二进制帧包格式（铁律 #3 + P0 高速推流，禁止 JSON/Base64）：
/// - Header 36 字节（Little Endian）：
///   [0..16]  session_id (UUID 16 bytes)
///   [16..20] x (u32)
///   [20..24] y (u32)
///   [24..28] width (u32)
///   [28..32] height (u32)
///   [32..36] flags (u32: bit 0 = 0 表示原始 RGBA，bit 0 = 1 表示 LZ4 压缩)
/// - Body: RGBA 像素字节流（length = width * height * 4）
pub const FRAME_FLAG_RAW_RGBA: u32 = 0;

impl DirtyRectFrame {
    pub fn encode_binary(&self) -> Vec<u8> {
        let mut buf = BytesMut::with_capacity(36 + self.rgba.len());
        buf.put_slice(self.session_id.as_bytes());
        buf.put_u32_le(self.x);
        buf.put_u32_le(self.y);
        buf.put_u32_le(self.width);
        buf.put_u32_le(self.height);
        buf.put_u32_le(FRAME_FLAG_RAW_RGBA);
        buf.put_slice(&self.rgba);
        buf.to_vec()
    }
}

/// 交互式 RDP NLA / RD 网关凭据请求（当服务端要求 NLA 且未预存密码时由 FreeRDP 3 触发）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdpAuthRequest {
    pub is_gateway: bool,
    pub current_username: String,
    pub current_domain: String,
}

#[derive(Debug, Clone)]
pub struct RdpAuthResponse {
    pub username: String,
    pub domain: String,
    pub password: String,
}

/// 抽象 RDP 帧与状态回调槽（铁律 #1/#3：零 UI/Tauri 依赖，阶段一接 Tauri Binary Channel，阶段二接 GPUI Texture）。
pub trait RdpFrameSink: Send + Sync + 'static {
    fn on_state(
        &self,
        session_id: Uuid,
        state: RemoteSessionState,
        disconnect_reason: u32,
        message: Option<String>,
    );
    fn on_desktop_resize(&self, session_id: Uuid, width: u32, height: u32);
    fn on_dirty_rect(&self, frame: DirtyRectFrame);
    fn on_clipboard_text(&self, session_id: Uuid, text: String);
    /// 远端 Windows 复制图片（CF_DIB / CF_DIBV5）解码后的 RGBA8888 回调。
    fn on_clipboard_image(&self, _session_id: Uuid, _width: u32, _height: u32, _rgba: Vec<u8>) {}
    /// 阻塞等待用户在 UI 弹窗中输入 NLA / RD 网关凭据（仅在独立 FreeRDP OS 线程调用，绝不阻塞 UI 线程）。
    fn on_authenticate(&self, _session_id: Uuid, _req: RdpAuthRequest) -> Option<RdpAuthResponse> {
        None
    }
}

/// RDP 后端统一 Trait（主力 FreeRDP 3，未来可插拔 IronRDP）。
pub trait RdpSessionHandle: Send + Sync {
    fn session_id(&self) -> Uuid;
    fn send_mouse(&self, flags: u16, x: u16, y: u16) -> Result<(), RdpError>;
    fn send_key(&self, flags: u16, scancode: u16) -> Result<(), RdpError>;
    fn send_unicode(&self, flags: u16, codepoint: u16) -> Result<(), RdpError>;
    fn set_clipboard_text(&self, text: &str) -> Result<(), RdpError>;
    fn set_clipboard_rgba(&self, _width: u32, _height: u32, _rgba: &[u8]) -> Result<(), RdpError> {
        Ok(())
    }
    /// 触发原生 OS 剪贴板向远端通告（若当前本机剪贴板由本 RDP 会话持有则安全跳过，支持文本/图片/富文本/文件）。
    fn sync_local_clipboard(&self) -> Result<(), RdpError> {
        Ok(())
    }
    fn request_resize(&self, width: u32, height: u32, desktop_scale: u32) -> Result<(), RdpError>;
    /// 抓取当前完整桌面 RGBA8888 缓冲（供独立拆分窗口零黑屏首帧重绘与截图共用）。
    fn capture_rgba(&self) -> Result<(u32, u32, Vec<u8>), RdpError>;
    fn capture_png(&self) -> Result<Vec<u8>, RdpError>;
    fn disconnect(&self);
}

pub trait RdpBackend: Send + Sync {
    fn name(&self) -> &'static str;
    fn is_real_engine(&self) -> bool;
    fn connect(
        &self,
        config: RdpConnectConfig,
        sink: Arc<dyn RdpFrameSink>,
    ) -> Result<Arc<dyn RdpSessionHandle>, RdpError>;
}
