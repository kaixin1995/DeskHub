pub mod backend;
pub mod freerdp;
pub mod maintenance;

pub use backend::*;
pub use freerdp::*;
pub use maintenance::*;

#[cfg(test)]
mod stress_tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use deskhub_domain::{RemoteSessionState, ServerSettings};
    use uuid::Uuid;

    use crate::{
        DirtyRectFrame, RdpConnectConfig, RdpFrameSink, decode_dib_to_rgba, default_rdp_backend,
        encode_rgba_to_dib, encode_rgba_to_png, force_opaque_rgba_alpha,
    };

    /// 红线 #8 / #9 / #11 压测：对真实 FreeRDP 3 引擎连续执行 20 次建连/立即断开，
    /// 验证 C shim 生命周期创建/销毁零崩溃、零阻塞，同时验证二进制脏矩形与 PNG 截图编解码无损。
    #[test]
    fn redline_8_9_11_repeated_20_connect_disconnect_cycles_clean_shutdown() {
        struct Sink {
            states: AtomicUsize,
        }
        impl RdpFrameSink for Sink {
            fn on_state(
                &self,
                _session_id: Uuid,
                _state: RemoteSessionState,
                _disconnect_reason: u32,
                _message: Option<String>,
            ) {
                self.states.fetch_add(1, Ordering::SeqCst);
            }
            fn on_desktop_resize(&self, _session_id: Uuid, _width: u32, _height: u32) {}
            fn on_dirty_rect(&self, _frame: DirtyRectFrame) {}
            fn on_clipboard_text(&self, _session_id: Uuid, _text: String) {}
        }

        // 1. 验证二进制脏矩形帧编码契约（36B 头 + RGBA 负载）与 PNG 编码
        let sid = Uuid::new_v4();
        let rgba = vec![0x22u8; 16 * 16 * 4];
        let frame = DirtyRectFrame {
            session_id: sid,
            x: 10,
            y: 20,
            width: 16,
            height: 16,
            rgba: rgba.clone().into(),
        };
        let encoded = frame.encode_binary();
        assert_eq!(encoded.len(), 36 + rgba.len());
        assert_eq!(&encoded[0..16], sid.as_bytes());
        assert_eq!(u32::from_le_bytes(encoded[16..20].try_into().unwrap()), 10);
        assert_eq!(u32::from_le_bytes(encoded[20..24].try_into().unwrap()), 20);
        let png_bytes = encode_rgba_to_png(16, 16, &rgba).unwrap();
        assert_eq!(&png_bytes[0..8], b"\x89PNG\r\n\x1a\n");

        // 1.5 验证 CF_DIB 图片剪贴板编解码无损往返（含 64-bit 高速 Alpha 填充）
        let mut img_rgba = vec![
            10, 20, 30, 0,   40, 50, 60, 0,
            70, 80, 90, 0,   100, 110, 120, 0,
        ];
        force_opaque_rgba_alpha(&mut img_rgba);
        assert_eq!(img_rgba[3], 0xFF);
        assert_eq!(img_rgba[15], 0xFF);
        let dib = encode_rgba_to_dib(2, 2, &img_rgba).expect("encode dib");
        assert_eq!(dib.len(), 40 + 16);
        let (dw, dh, decoded) = decode_dib_to_rgba(&dib).expect("decode dib");
        assert_eq!((dw, dh), (2, 2));
        assert_eq!(decoded, img_rgba);

        // 2. 连续 20 次真实 FreeRDP 3 会话创建与快速断开，验证零死锁零崩溃
        let backend = default_rdp_backend();
        let sink = Arc::new(Sink {
            states: AtomicUsize::new(0),
        });
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let unused_port = listener.local_addr().unwrap().port();
        drop(listener);

        for i in 0..20 {
            let cfg = RdpConnectConfig {
                session_id: Uuid::new_v4(),
                title: format!("stress-{i}"),
                host: "127.0.0.1".into(),
                port: unused_port,
                username: None,
                domain: None,
                password: None,
                width: 640,
                height: 360,
                settings: ServerSettings::default(),
                gateway_hostname: None,
                gateway_port: 443,
                gateway_username: None,
                gateway_domain: None,
                gateway_password: None,
                ignore_certificate: true,
            };
            let handle = backend.connect(cfg, sink.clone()).unwrap();
            let _ = handle.request_resize(800, 600, 100);
            handle.disconnect();
        }
        // 异步 FreeRDP 工作线程在独立 OS 线程汇报状态（红线 #9：绝不阻塞调用线程），等待短暂回调落盘
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while sink.states.load(Ordering::SeqCst) < 20 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(sink.states.load(Ordering::SeqCst) >= 20);
    }
}
