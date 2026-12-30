//! 桌面端本地回环高速 RDP 二进制 WebSocket 通道（`ws://127.0.0.1:<port>/rdp-ws?token=...`）。
//!
//! 解决痛点：
//! - Tauri v2 `Channel::send(Raw)` 超过 1KB 会走 `webview.eval()` + `fetch("http://ipc.localhost/...")` 往返，
//!   高频 RDP 脏矩形（10–30 MB/s）会直接拖慢 WebView2 UI 与 FreeRDP 解码线程；
//! - 本通道通过纯本地回环二进制 WebSocket 直送 36B 头 + RGBA 帧到 JS `ArrayBuffer`（与 KuKu `frame_ws` 同架构），
//!   并支持上行 23B 二进制键鼠/Unicode 极速直传（零 JSON、零 HTTP IPC 往返）；
//! - 严格仅监听 `127.0.0.1:0` + 32 字节 CSPRNG 令牌 + 受信任 `Origin` 校验，零局域网暴露。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use axum::Router;
use axum::extract::ws::{Message as AxumMsg, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use bytes::Bytes;
use deskhub_rdp::DirtyRectFrame;
use deskhub_runtime::{AppEvent, DeskHubRuntime, UiEventBridge};
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use uuid::Uuid;

pub const RDP_WS_OP_MOUSE: u8 = 1;
pub const RDP_WS_OP_KEY: u8 = 2;
pub const RDP_WS_OP_UNICODE: u8 = 3;
pub const RDP_WS_INPUT_PACKET_LEN: usize = 23;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RdpStreamEndpoint {
    pub ws_url: String,
}

struct RdpLocalWsInner {
    runtime: parking_lot::RwLock<Option<Arc<DeskHubRuntime>>>,
    token: String,
    port: AtomicU64,
    next_sub_id: AtomicU64,
    sub_count: AtomicUsize,
    subs: Mutex<HashMap<u64, mpsc::Sender<Bytes>>>,
}

/// 桌面端本地回环高速 RDP 帧与键鼠双工 WebSocket 服务（实现 `UiEventBridge` 可直接接入 `CompositeEventBridge`）。
pub struct RdpLocalStreamServer {
    inner: Arc<RdpLocalWsInner>,
}

impl Default for RdpLocalStreamServer {
    fn default() -> Self {
        Self::new()
    }
}

impl RdpLocalStreamServer {
    pub fn new() -> Self {
        let mut raw = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut raw);
        let token = hex_encode_32(&raw);
        Self {
            inner: Arc::new(RdpLocalWsInner {
                runtime: parking_lot::RwLock::new(None),
                token,
                port: AtomicU64::new(0),
                next_sub_id: AtomicU64::new(1),
                sub_count: AtomicUsize::new(0),
                subs: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub fn bind_runtime(&self, runtime: Arc<DeskHubRuntime>) {
        *self.inner.runtime.write() = Some(runtime);
    }

    /// 在 Tokio 运行时上异步绑定 `127.0.0.1:0` 并启动本地回环 WebSocket 监听。
    pub async fn start(&self) -> Result<RdpStreamEndpoint, String> {
        let existing_port = self.inner.port.load(Ordering::Acquire);
        if existing_port > 0 {
            return Ok(RdpStreamEndpoint {
                ws_url: format!(
                    "ws://127.0.0.1:{existing_port}/rdp-ws?token={}",
                    self.inner.token
                ),
            });
        }
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| format!("绑定本地 RDP 高速流端口失败：{e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| e.to_string())?
            .port();
        self.inner.port.store(port as u64, Ordering::Release);

        let state = self.inner.clone();
        let router = Router::new()
            .route("/rdp-ws", get(handle_rdp_ws_upgrade))
            .with_state(state);

        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        Ok(RdpStreamEndpoint {
            ws_url: format!("ws://127.0.0.1:{port}/rdp-ws?token={}", self.inner.token),
        })
    }

    pub fn endpoint(&self) -> Option<RdpStreamEndpoint> {
        let port = self.inner.port.load(Ordering::Acquire);
        if port == 0 {
            return None;
        }
        Some(RdpStreamEndpoint {
            ws_url: format!("ws://127.0.0.1:{port}/rdp-ws?token={}", self.inner.token),
        })
    }

    pub fn has_subscribers(&self) -> bool {
        self.inner.sub_count.load(Ordering::Acquire) > 0
    }
}

impl UiEventBridge for RdpLocalStreamServer {
    fn emit_event(&self, _event: AppEvent) {}

    fn emit_rdp_frame(&self, frame: DirtyRectFrame) {
        if self.inner.sub_count.load(Ordering::Acquire) == 0 {
            return;
        }
        let bytes = Bytes::from(frame.encode_binary());
        let mut guard = self.inner.subs.lock();
        if guard.is_empty() {
            return;
        }
        let mut closed = Vec::new();
        for (&id, tx) in guard.iter() {
            match tx.try_send(bytes.clone()) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    // 单客户端短暂背压时直接跳过旧块，防止累积排队延迟
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    closed.push(id);
                }
            }
        }
        for id in closed {
            guard.remove(&id);
        }
        self.inner.sub_count.store(guard.len(), Ordering::Release);
    }
}

#[derive(Debug, Deserialize)]
struct RdpWsQuery {
    token: Option<String>,
}

fn is_trusted_local_origin(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get("origin").and_then(|v| v.to_str().ok()) else {
        return true;
    };
    let low = origin.trim().to_ascii_lowercase();
    low.starts_with("http://tauri.localhost")
        || low.starts_with("https://tauri.localhost")
        || low.starts_with("tauri://localhost")
        || low.starts_with("http://localhost:")
        || low.starts_with("http://127.0.0.1:")
}

async fn handle_rdp_ws_upgrade(
    ws: WebSocketUpgrade,
    State(inner): State<Arc<RdpLocalWsInner>>,
    headers: HeaderMap,
    Query(q): Query<RdpWsQuery>,
) -> Response {
    if !is_trusted_local_origin(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(tok) = q.token.as_deref() else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if !constant_time_eq(tok.as_bytes(), inner.token.as_bytes()) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    ws.on_upgrade(move |socket| run_rdp_local_ws(socket, inner))
}

async fn run_rdp_local_ws(socket: WebSocket, inner: Arc<RdpLocalWsInner>) {
    let (tx, mut rx) = mpsc::channel::<Bytes>(48);
    let sub_id = inner.next_sub_id.fetch_add(1, Ordering::Relaxed);
    {
        let mut guard = inner.subs.lock();
        guard.insert(sub_id, tx);
        inner.sub_count.store(guard.len(), Ordering::Release);
    }

    let (mut ws_tx, mut ws_rx) = socket.split();

    let send_task = async {
        while let Some(frame) = rx.recv().await {
            if ws_tx.send(AxumMsg::Binary(frame)).await.is_err() {
                break;
            }
        }
    };

    let recv_inner = inner.clone();
    let recv_task = async {
        while let Some(Ok(msg)) = ws_rx.next().await {
            match msg {
                AxumMsg::Binary(payload) => {
                    if let Some((op, sid, flags, a1, a2)) = decode_rdp_ws_input_packet(&payload)
                        && let Some(rt) = recv_inner.runtime.read().clone()
                    {
                        match op {
                            RDP_WS_OP_MOUSE => {
                                let _ = rt.rdp_mouse(sid, flags, a1, a2);
                            }
                            RDP_WS_OP_KEY => {
                                let _ = rt.rdp_key(sid, flags, a1);
                            }
                            RDP_WS_OP_UNICODE => {
                                let _ = rt.rdp_unicode(sid, flags, a1);
                            }
                            _ => {}
                        }
                    }
                }
                AxumMsg::Close(_) => break,
                _ => {}
            }
        }
    };

    tokio::select! {
        _ = send_task => {}
        _ = recv_task => {}
    }

    let mut guard = inner.subs.lock();
    guard.remove(&sub_id);
    inner.sub_count.store(guard.len(), Ordering::Release);
}

/// 解码 23 字节极速二进制 RDP 输入包：`[op(1B)][uuid(16B)][flags(u16 LE)][a1(u16 LE)][a2(u16 LE)]`。
pub fn decode_rdp_ws_input_packet(buf: &[u8]) -> Option<(u8, Uuid, u16, u16, u16)> {
    if buf.len() < RDP_WS_INPUT_PACKET_LEN {
        return None;
    }
    let op = buf[0];
    let uuid_bytes: [u8; 16] = buf[1..17].try_into().ok()?;
    let sid = Uuid::from_bytes(uuid_bytes);
    let flags = u16::from_le_bytes([buf[17], buf[18]]);
    let a1 = u16::from_le_bytes([buf[19], buf[20]]);
    let a2 = u16::from_le_bytes([buf[21], buf[22]]);
    Some((op, sid, flags, a1, a2))
}

fn hex_encode_32(bytes: &[u8; 32]) -> String {
    const LUT: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(64);
    for &b in bytes {
        s.push(LUT[(b >> 4) as usize] as char);
        s.push(LUT[(b & 0x0f) as usize] as char);
    }
    s
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_23_byte_binary_rdp_input_packet() {
        let sid = Uuid::new_v4();
        let mut pkt = Vec::with_capacity(23);
        pkt.push(RDP_WS_OP_MOUSE);
        pkt.extend_from_slice(sid.as_bytes());
        pkt.extend_from_slice(&0x0800u16.to_le_bytes());
        pkt.extend_from_slice(&1234u16.to_le_bytes());
        pkt.extend_from_slice(&567u16.to_le_bytes());
        let (op, parsed_sid, flags, x, y) = decode_rdp_ws_input_packet(&pkt).expect("decode");
        assert_eq!(op, RDP_WS_OP_MOUSE);
        assert_eq!(parsed_sid, sid);
        assert_eq!(flags, 0x0800);
        assert_eq!(x, 1234);
        assert_eq!(y, 567);
    }
}
