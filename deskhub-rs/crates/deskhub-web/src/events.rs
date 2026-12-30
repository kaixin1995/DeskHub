//! WebSocket 多路复用事件与 RDP 压缩帧广播中心 (`WebEventHub`)。
//! - 实现 `deskhub_runtime::UiEventBridge`，可与桌面端 `TauriBridge` 通过 `CompositeEventBridge` 并行挂载；
//! - JSON `AppEvent` 通过 `tokio::sync::broadcast` 扇出；
//! - RDP 脏矩形二进制帧对 `>= 4 KiB` 负载启用快速 Zlib 压缩（魔数 `"DHZR"` + `raw_len(u32 LE)` + zlib），
//!   在公网/弱网下将 8MB 帧压缩至 ~150–400KB，并采用每客户端有界非阻塞队列（慢浏览器丢旧帧绝不拖垮 FreeRDP 或桌面端）。

use std::collections::HashMap;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use deskhub_rdp::DirtyRectFrame;
use deskhub_runtime::{AppEvent, UiEventBridge};
use flate2::Compression;
use flate2::write::ZlibEncoder;
use parking_lot::Mutex;
use tokio::sync::{broadcast, mpsc};

/// 浏览器端可识别的 Zlib 压缩 RDP 帧魔数 `"DHZR"`（4B 魔数 + 4B 原始长度 LE + Zlib 负载）。
pub const RDP_ZLIB_MAGIC: [u8; 4] = *b"DHZR";
const RDP_COMPRESS_MIN_BYTES: usize = 4096;
const PER_CLIENT_RDP_QUEUE: usize = 48;

pub struct WebEventHub {
    event_tx: broadcast::Sender<Arc<str>>,
    next_rdp_sub_id: AtomicU64,
    rdp_subscribers: Mutex<HashMap<u64, mpsc::Sender<Bytes>>>,
}

impl Default for WebEventHub {
    fn default() -> Self {
        Self::new()
    }
}

impl WebEventHub {
    pub fn new() -> Self {
        let (event_tx, _) = broadcast::channel(1024);
        Self {
            event_tx,
            next_rdp_sub_id: AtomicU64::new(1),
            rdp_subscribers: Mutex::new(HashMap::new()),
        }
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<Arc<str>> {
        self.event_tx.subscribe()
    }

    pub fn subscribe_rdp_frames(&self) -> (u64, mpsc::Receiver<Bytes>) {
        let id = self.next_rdp_sub_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(PER_CLIENT_RDP_QUEUE);
        self.rdp_subscribers.lock().insert(id, tx);
        (id, rx)
    }

    pub fn unsubscribe_rdp_frames(&self, id: u64) {
        self.rdp_subscribers.lock().remove(&id);
    }

    pub fn has_rdp_subscribers(&self) -> bool {
        !self.rdp_subscribers.lock().is_empty()
    }
}

/// 编码 RDP 脏矩形二进制帧：体积达到阈值且压缩收益明显时封包为 `"DHZR"` + `raw_len(u32 LE)` + zlib，否则直传原始 36B+RGBA。
pub fn encode_web_rdp_frame(frame: &DirtyRectFrame) -> Bytes {
    let raw = frame.encode_binary();
    if raw.len() < RDP_COMPRESS_MIN_BYTES {
        return Bytes::from(raw);
    }
    let mut out = Vec::with_capacity(8 + raw.len() / 4);
    out.extend_from_slice(&RDP_ZLIB_MAGIC);
    out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    let mut enc = ZlibEncoder::new(out, Compression::fast());
    if enc.write_all(&raw).is_ok()
        && let Ok(compressed) = enc.finish()
        && compressed.len() + 64 < raw.len()
    {
        return Bytes::from(compressed);
    }
    Bytes::from(raw)
}

impl UiEventBridge for WebEventHub {
    fn emit_event(&self, event: AppEvent) {
        if self.event_tx.receiver_count() == 0 {
            return;
        }
        if let Ok(json) = serde_json::to_string(&event) {
            let _ = self.event_tx.send(Arc::from(json));
        }
    }

    fn emit_rdp_frame(&self, frame: DirtyRectFrame) {
        let subs: Vec<(u64, mpsc::Sender<Bytes>)> = {
            let guard = self.rdp_subscribers.lock();
            if guard.is_empty() {
                return;
            }
            guard.iter().map(|(&id, tx)| (id, tx.clone())).collect()
        };
        let payload = encode_web_rdp_frame(&frame);
        let mut closed_ids = Vec::new();
        for (id, tx) in subs {
            match tx.try_send(payload.clone()) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    // 慢速公网客户端背压丢帧，严禁阻塞 FreeRDP 工作线程或桌面端画面
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    closed_ids.push(id);
                }
            }
        }
        if !closed_ids.is_empty() {
            let mut guard = self.rdp_subscribers.lock();
            for id in closed_ids {
                guard.remove(&id);
            }
        }
    }
}
