//! `deskhub-agent`: Standalone, lightweight, zero-WebView Windows remote host agent
//! speaking the KRP direct-LAN + self-hosted-relay protocol subset directly to DeskHub.

pub mod audio;
pub mod backend;
pub mod capture;
pub mod clipboard;
pub mod config;
pub mod display;
pub mod input;
pub mod service;
pub mod tray_ui;

#[cfg(test)]
mod e2e_tests {
    use std::time::Duration;

    use crate::backend::AgentRuntime;
    use crate::config::{load_or_init_config, save_config};
    use deskhub_relay::{RelayConfig, start_relay};
    use kuku_proto::KrpInputPacket;
    use kuku_remote::{
        KrpRemoteClient, RemoteHostBackend, register_trusted_self_hosted_ws_urls,
        smart_connect_self_hosted_peer_with_mode,
    };

    #[tokio::test]
    async fn e2e_agent_lan_direct_handshake_targets_and_display_modes() {
        let dir = std::env::temp_dir().join(format!("deskhub-agent-lan-{}", uuid::Uuid::new_v4()));
        let rt = AgentRuntime::start_on(
            tokio::runtime::Handle::current(),
            dir.clone(),
            "127.0.0.1",
            Some(0),
            false,
        )
        .expect("start agent on loopback");

        let cfg = rt.config_snapshot();
        let addr = format!("127.0.0.1:{}", rt.bound_port());

        // Wrong PIN must be rejected
        let bad = KrpRemoteClient::connect(
            &addr,
            "DeskHub-Test",
            "windows",
            Some("WRONG-PIN-999".to_owned()),
            None,
        )
        .await;
        assert!(bad.is_err(), "wrong PIN must be rejected");

        // Valid PIN connects over E2EE directly
        let client = KrpRemoteClient::connect(
            &addr,
            "DeskHub-Test",
            "windows",
            Some(cfg.security_pin.clone()),
            None,
        )
        .await
        .expect("connect with valid PIN");

        assert_eq!(client.host_id, cfg.device_id);
        assert_eq!(client.host_platform, "windows");

        let targets = client.refresh_targets().await.expect("list targets");
        assert!(!targets.is_empty(), "must expose at least one display target");
        let first = &targets[0];
        assert!(first.capabilities.desktop.is_some());
        assert!(first.capabilities.media.supports_yuv444);
        assert!(
            first
                .capabilities
                .media
                .codecs
                .contains(&kuku_proto::VideoFrameCodec::H264Yuv444Dual)
        );
        assert!(first.capabilities.terminal.is_none());
        assert!(first.capabilities.port_mapping.is_none());

        // Verify cursor-in-video toggle updates cursor shape sync to EmbeddedInVideo cleanly
        client
            .set_cursor_capture(&first.id, true)
            .await
            .expect("enable remote embedded cursor");
        assert_eq!(
            rt.backend()
                .latest_cursor_shape(&first.id)
                .map(|c| c.shape),
            Some(kuku_proto::CursorShapeKind::EmbeddedInVideo)
        );
        client
            .set_cursor_capture(&first.id, false)
            .await
            .expect("restore controller local cursor");
        assert_ne!(
            rt.backend()
                .latest_cursor_shape(&first.id)
                .map(|c| c.shape),
            Some(kuku_proto::CursorShapeKind::EmbeddedInVideo)
        );

        let has_monitors = !crate::capture::list_monitors().is_empty();
        if has_monitors {
            // Query display modes over KRP RPC
            let modes = client
                .list_display_modes(&first.id)
                .await
                .expect("list display modes");
            assert!(modes.current.0 >= 640 && modes.current.1 >= 480);
            assert!(!modes.modes.is_empty());

            // Subscribe with exact LAN preset used by DeskHub KrpManager (Original 60fps + H264AnnexB)
            client
                .subscribe_stream_with_codecs(
                    &first.id,
                    60,
                    vec![
                        kuku_proto::VideoFrameCodec::H264AnnexB,
                        kuku_proto::VideoFrameCodec::ZlibRgb565,
                        kuku_proto::VideoFrameCodec::ZlibRgba,
                        kuku_proto::VideoFrameCodec::RawRgba,
                    ],
                )
                .await
                .expect("subscribe stream");
            let _ = client
                .set_stream_quality_full(
                    &first.id,
                    kuku_proto::StreamQualityPreset::Original,
                    Some(60),
                    None,
                    None,
                    None,
                    Some(false),
                )
                .await;

            let frame_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            let mut got_seq = None;
            while tokio::time::Instant::now() < frame_deadline {
                if let Some(seq) = client.frames.latest_seq() {
                    got_seq = Some(seq);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(60)).await;
            }
            assert!(
                got_seq.is_some(),
                "expected live video frame from Windows DXGI/GDI capture pipeline within 5s"
            );
            // Verify wire packet delivered to frame_ws is a valid H.264 Annex-B IDR OR full RGBA frame
            if client.frames.has_h264_frames() {
                let (parts, hseq, _) = client.frames.next_magic_h264_parts(0);
                let (hdr, payload) = parts.expect("H264 ring must produce header+payload");
                assert_eq!(hdr.len(), 20);
                assert_eq!(
                    u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]),
                    kuku_remote::LIVE_H264_PACKET_MAGIC
                );
                assert!(hseq > 0 && payload.len() >= 16, "H264 payload must be non-empty");
            } else {
                let raw_pkt = client.frames.encode_live_packet(0);
                assert!(raw_pkt.len() > 12, "RGBA fallback packet must contain pixel data");
            }
            // Verify captured RGBA frame is valid (non-zero dimensions, opaque alpha, non-empty buffer)
            let cap = rt
                .backend()
                .latest_rgba_frame(&first.id)
                .expect("capture hub must hold a seeded RGBA frame after stream delivery");
            assert!(cap.0 >= 16 && cap.1 >= 16);
            assert_eq!(cap.4.len(), (cap.0 as usize) * (cap.1 as usize) * 4);
            assert_eq!(cap.4[3], 255, "captured RGBA alpha must be opaque 0xFF");
            // On interactive Windows desktops (outside headless CI VMs), verify the seeded frame
            // is genuinely captured from the live desktop (not DXGI's blank zero surface!).
            if std::env::var_os("CI").is_none() {
                let non_black_samples = cap
                    .4
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .step_by(64)
                    .filter(|px| px[0] > 4 || px[1] > 4 || px[2] > 4)
                    .count();
                assert!(
                    non_black_samples > 0,
                    "captured Windows frame is 100% solid black — DXGI LastPresentTime==0 blank-surface guard failed!"
                );
            }
        }

        // Dispatch benign ReleaseAll input packet
        client
            .send_input_now(&KrpInputPacket::ReleaseAll)
            .expect("send ReleaseAll");

        // Verify controller tracking
        assert!(rt.backend().active_controller_count() >= 1);

        client.disconnect();
        tokio::time::sleep(Duration::from_millis(120)).await;
        rt.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn e2e_agent_via_deskhub_relay_self_hosted_e2ee() {
        let relay_dir =
            std::env::temp_dir().join(format!("deskhub-relay-int-{}", uuid::Uuid::new_v4()));
        let agent_dir =
            std::env::temp_dir().join(format!("deskhub-agent-rel-{}", uuid::Uuid::new_v4()));
        let access_key = "DeskHub_Relay_Test_Key_2026";

        let relay = start_relay(RelayConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            access_key: access_key.into(),
            data_dir: relay_dir.clone(),
            public_ws_url: None,
            enable_stun: false,
        })
        .await
        .expect("start deskhub-relay");

        let ws_url = format!("ws://127.0.0.1:{}", relay.local_addr.port());
        register_trusted_self_hosted_ws_urls([ws_url.as_str()]);

        // Pre-configure agent with self-hosted relay + Ed25519 node pubkey pinning
        let mut cfg = load_or_init_config(&agent_dir).expect("init agent cfg");
        cfg.relay_enabled = true;
        cfg.relay_ws_url = ws_url.clone();
        cfg.relay_access_key = access_key.into();
        cfg.relay_pubkey_hex = relay.server_pubkey_hex.clone();
        save_config(&agent_dir, &cfg).expect("save relay cfg");

        let rt = AgentRuntime::start_on(
            tokio::runtime::Handle::current(),
            agent_dir.clone(),
            "127.0.0.1",
            Some(0),
            false,
        )
        .expect("start agent with self-hosted relay");

        // Wait up to 6s for agent's standby worker to register online on deskhub-relay
        let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        let mut online = false;
        while tokio::time::Instant::now() < deadline {
            let st = rt.relay_state();
            if st.signal_online && st.announce_ok {
                online = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        assert!(
            online,
            "agent standby failed to come online on deskhub-relay: {:?}",
            rt.relay_state()
        );

        // Connect controller via deskhub-relay using the 9-digit Peer ID!
        let (client, transport_path) = smart_connect_self_hosted_peer_with_mode(
            &ws_url,
            &cfg.peer_code(),
            Some(access_key),
            Some(&relay.server_pubkey_hex),
            Some("relay_only"),
            "deskhub-test-ctrl",
            "DeskHub-Relay-Controller",
            "windows",
            Some(cfg.security_pin.clone()),
        )
        .await
        .expect("connect to deskhub-agent through deskhub-relay");

        assert_eq!(client.host_id, cfg.device_id);
        let targets = client.refresh_targets().await.expect("targets via relay");
        assert!(!targets.is_empty());
        assert_eq!(format!("{transport_path:?}"), "SelfHostedRelay");

        client.disconnect();
        rt.stop();
        let _ = relay.shutdown_tx.send(true);
        let _ = std::fs::remove_dir_all(&relay_dir);
        let _ = std::fs::remove_dir_all(&agent_dir);
    }
}
