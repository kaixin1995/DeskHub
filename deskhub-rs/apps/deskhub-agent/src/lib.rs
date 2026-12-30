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
        KrpRemoteClient, register_trusted_self_hosted_ws_urls,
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
        assert!(first.capabilities.terminal.is_none());
        assert!(first.capabilities.port_mapping.is_none());

        let has_monitors = !crate::capture::list_monitors().is_empty();
        if has_monitors {
            // Query display modes over KRP RPC
            let modes = client
                .list_display_modes(&first.id)
                .await
                .expect("list display modes");
            assert!(modes.current.0 >= 640 && modes.current.1 >= 480);
            assert!(!modes.modes.is_empty());

            // Subscribe to real Windows screen capture stream and verify live video frame delivery!
            client
                .subscribe_stream_with_codecs(
                    &first.id,
                    30,
                    vec![
                        kuku_proto::VideoFrameCodec::H264AnnexB,
                        kuku_proto::VideoFrameCodec::ZlibRgb565,
                        kuku_proto::VideoFrameCodec::ZlibRgba,
                        kuku_proto::VideoFrameCodec::RawRgba,
                    ],
                )
                .await
                .expect("subscribe stream");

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
