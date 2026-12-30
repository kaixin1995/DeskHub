use deskhub_domain::{
    ConnectionProtocol, OsType, ReconnectPolicy, RemoteSessionState, ServerSettings, SmartRuleSet,
    VaultStatus, describe_rdp_disconnect_reason, format_aad_uuid, format_db_uuid,
    suppress_auto_reconnect,
};
use uuid::Uuid;

#[test]
fn protocol_decouples_from_os_type_with_legacy_defaults() {
    assert_eq!(ConnectionProtocol::Auto.resolve(OsType::Windows), ConnectionProtocol::Rdp);
    assert_eq!(ConnectionProtocol::Auto.resolve(OsType::Linux), ConnectionProtocol::Ssh);
    assert_eq!(ConnectionProtocol::Krp.resolve(OsType::Windows), ConnectionProtocol::Krp);
    assert_eq!(ConnectionProtocol::Krp.resolve(OsType::Linux), ConnectionProtocol::Krp);
}

#[test]
fn redline_10_and_12_disconnect_reason_5_never_auto_reconnects() {
    assert!(suppress_auto_reconnect(1));
    assert!(suppress_auto_reconnect(2));
    assert!(suppress_auto_reconnect(5));
    assert!(suppress_auto_reconnect(7));
    assert!(suppress_auto_reconnect(12));
    assert!(!suppress_auto_reconnect(0));
    assert!(!suppress_auto_reconnect(3));
    assert!(describe_rdp_disconnect_reason(5).contains("被另一处连接取代"));
    assert!(describe_rdp_disconnect_reason(999).contains("未知码"));

    let policy = ReconnectPolicy::default();
    assert_eq!(policy.delay_for_attempt(0), 5_000);
    assert_eq!(policy.delay_for_attempt(1), 15_000);
    assert_eq!(policy.delay_for_attempt(2), 60_000);
    assert_eq!(policy.delay_for_attempt(9), 60_000);
}

#[test]
fn redline_7_and_8_uuid_format_and_bitmap_cache_default_off() {
    let id = Uuid::parse_str("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee").unwrap();
    assert_eq!(format_db_uuid(&id), "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE");
    assert_eq!(format_aad_uuid(&id), "aaaaaaaabbbbccccddddeeeeeeeeeeee");

    let mut s = ServerSettings::default();
    assert!(!s.bitmap_persistence);
    assert!(s.redirect_clipboard);
    // 默认未禁用字体平滑与桌面合成，正向启用位 0x80 | 0x100 应置位
    assert_eq!(s.compute_performance_flags(), 0x01 | 0x02 | 0x04 | 0x80 | 0x100);
    s.disable_font_smoothing = true;
    s.disable_desktop_composition = true;
    assert_eq!(s.compute_performance_flags(), 0x01 | 0x02 | 0x04);
}

#[test]
fn pascal_case_enums_krp_settings_and_smart_group_rules() {
    assert_eq!(serde_json::to_string(&VaultStatus::NotInitialized).unwrap(), "\"NotInitialized\"");
    assert_eq!(serde_json::to_string(&VaultStatus::Locked).unwrap(), "\"Locked\"");
    assert_eq!(serde_json::to_string(&VaultStatus::Unlocked).unwrap(), "\"Unlocked\"");

    assert_eq!(serde_json::to_string(&RemoteSessionState::Connected).unwrap(), "\"Connected\"");
    assert_eq!(
        serde_json::to_string(&RemoteSessionState::ReconnectWaiting).unwrap(),
        "\"Reconnecting\""
    );
    assert_eq!(
        serde_json::from_str::<RemoteSessionState>("\"Reconnecting\"").unwrap(),
        RemoteSessionState::ReconnectWaiting
    );
    assert_eq!(
        serde_json::from_str::<RemoteSessionState>("\"ReconnectWaiting\"").unwrap(),
        RemoteSessionState::ReconnectWaiting
    );

    // ServerSettings 往返必须保留 krp 扩展字段
    let raw = r#"{"colorDepth":32,"krp":{"mode":"relay","peerCode":"123456789","preferYuv444":true}}"#;
    let parsed = ServerSettings::parse(Some(raw));
    let reserialized = parsed.serialize();
    let reparsed = ServerSettings::parse(Some(&reserialized));
    assert_eq!(
        reparsed.krp.as_ref().and_then(|v| v.get("peerCode")).and_then(|v| v.as_str()),
        Some("123456789")
    );

    // SmartRuleSet 支持规范 v1 格式 (nameOrHost/os/protocol) 及旧版扁平 JSON 兼容
    let v1 = SmartRuleSet::parse(Some(
        r#"{"v":1,"match":"all","rules":[{"kind":"nameOrHost","op":"contains","value":"192.168."},{"kind":"os","op":"equals","value":"windows"},{"kind":"protocol","op":"equals","value":"krp"}]}"#,
    ));
    assert!(v1.matches_extended("办公室主机", "192.168.1.50", &[], "windows", "krp"));
    assert!(!v1.matches_extended("办公室主机", "192.168.1.50", &[], "windows", "rdp"));

    let legacy = SmartRuleSet::parse(Some(
        r#"{"nameOrHostContains":"prod","tagsAny":["web"],"osType":"linux"}"#,
    ));
    assert!(legacy.matches_extended("prod-api", "10.0.0.1", &["web".into()], "linux", "ssh"));
    assert!(!legacy.matches_extended("prod-api", "10.0.0.1", &["db".into()], "linux", "ssh"));
}
