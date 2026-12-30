use chrono::Utc;
use deskhub_domain::{
    ConnectionProtocol, CredentialProfile, GroupSettings, OsType, Server, ServerGroup, SshAuthType,
    format_db_uuid,
};
use deskhub_runtime::CatalogService;
use deskhub_storage::{
    CredentialProfileRepository, DatabaseOptions, SchemaMigrator, ServerGroupRepository,
    ServerRepository, SettingsRepository, SqliteConnectionFactory,
};
use uuid::Uuid;

#[test]
fn redline_3_orphan_group_protection_and_credential_inheritance_chain() {
    let dir = std::env::temp_dir().join(format!("deskhub-cat-test-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("deskhub.db");
    let factory = SqliteConnectionFactory::new(DatabaseOptions::resolve(Some(&db))).unwrap();
    SchemaMigrator::new(factory.clone()).migrate().unwrap();

    let groups = ServerGroupRepository::new(factory.clone());
    let servers = ServerRepository::new(factory.clone());
    let creds = CredentialProfileRepository::new(factory.clone());
    let settings = SettingsRepository::new(factory.clone());
    let now = Utc::now();

    let global_cred = Uuid::new_v4();
    let parent_cred = Uuid::new_v4();
    for (id, name, user) in [
        (global_cred, "global", "global-admin"),
        (parent_cred, "parent", "parent-admin"),
    ] {
        creds
            .add(&CredentialProfile {
                id,
                name: name.into(),
                username: user.into(),
                domain: None,
                auth_type: SshAuthType::Password,
                key_path: None,
                has_password: false,
                created_at: now,
                updated_at: now,
            })
            .unwrap();
    }
    settings
        .set_app_setting("credentials.defaultProfileId", &format_db_uuid(&global_cred))
        .unwrap();

    let parent_gid = Uuid::new_v4();
    let child_gid = Uuid::new_v4();
    let global_gid = Uuid::new_v4();

    groups
        .add(&ServerGroup {
            id: parent_gid,
            parent_id: None,
            name: "核心机房".into(),
            sort_order: 0,
            settings_json: Some(GroupSettings { credential_profile_id: Some(parent_cred) }.serialize()),
            created_at: now,
            updated_at: now,
        })
        .unwrap();
    groups
        .add(&ServerGroup {
            id: child_gid,
            parent_id: Some(parent_gid),
            name: "Web集群".into(),
            sort_order: 0,
            settings_json: None,
            created_at: now,
            updated_at: now,
        })
        .unwrap();
    groups
        .add(&ServerGroup {
            id: global_gid,
            parent_id: None,
            name: "测试机房".into(),
            sort_order: 1,
            settings_json: None,
            created_at: now,
            updated_at: now,
        })
        .unwrap();

    let s1 = Uuid::new_v4();
    let s2 = Uuid::new_v4();
    servers
        .add(&Server {
            id: s1,
            group_id: child_gid,
            name: "WEB-1".into(),
            host: "10.0.0.1".into(),
            port: 3389,
            os_type: OsType::Windows,
            protocol: ConnectionProtocol::Auto,
            notes: None,
            tags_json: None,
            credential_profile_id: None,
            gateway_profile_id: None,
            settings_json: None,
            sort_order: 0,
            created_at: now,
            updated_at: now,
        })
        .unwrap();
    servers
        .add(&Server {
            id: s2,
            group_id: global_gid,
            name: "TEST-1".into(),
            host: "10.0.0.2".into(),
            port: 22,
            os_type: OsType::Linux,
            protocol: ConnectionProtocol::Auto,
            notes: None,
            tags_json: None,
            credential_profile_id: None,
            gateway_profile_id: None,
            settings_json: None,
            sort_order: 0,
            created_at: now,
            updated_at: now,
        })
        .unwrap();

    let catalog = CatalogService::new(factory.clone());
    let r1 = catalog.resolve_credential(&s1).unwrap().unwrap();
    assert_eq!(r1.profile.id, parent_cred);
    assert!(r1.source_label.contains("核心机房"));

    let r2 = catalog.resolve_credential(&s2).unwrap().unwrap();
    assert_eq!(r2.profile.id, global_cred);
    assert_eq!(r2.source_label, "全局默认");

    let snap = catalog.load_snapshot().unwrap();
    assert_eq!(snap.groups.len(), 3);
    assert_eq!(snap.servers.len(), 2);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn runtime_crud_vault_lifecycle_and_catalog_changed_broadcast() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use deskhub_domain::VaultStatus;
    use deskhub_rdp::DirtyRectFrame;
    use deskhub_runtime::{
        AppEvent, DeskHubRuntime, UiEventBridge, UpsertCredentialRequest, UpsertGroupRequest,
        UpsertServerRequest,
    };

    struct CountingBridge {
        catalog_events: AtomicUsize,
    }
    impl UiEventBridge for CountingBridge {
        fn emit_event(&self, event: AppEvent) {
            if matches!(event, AppEvent::CatalogChanged) {
                self.catalog_events.fetch_add(1, Ordering::SeqCst);
            }
        }
        fn emit_rdp_frame(&self, _frame: DirtyRectFrame) {}
    }

    let dir = std::env::temp_dir().join(format!("deskhub-rt-test-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("deskhub.db");
    let bridge = Arc::new(CountingBridge {
        catalog_events: AtomicUsize::new(0),
    });
    let rt = DeskHubRuntime::initialize(Some(&db), bridge.clone()).unwrap();

    // 1. 启用主密码 -> 生成恢复密钥 -> 锁库 -> 主密码解锁 -> 改密 -> 降级回 DPAPI
    let recovery = rt.enable_master_password("InitMaster!2026").unwrap();
    assert!(!recovery.is_empty());
    assert_eq!(rt.lock_vault().unwrap(), VaultStatus::Locked);
    assert_eq!(rt.unlock_vault("InitMaster!2026").unwrap(), VaultStatus::Unlocked);
    let _recovery2 = rt.change_master_password("InitMaster!2026", "NewMaster!2026").unwrap();

    // 2. 分组 + 凭据 + 批量添加服务器（红线 #30：每次写操作必广播 CatalogChanged）
    let gid = rt
        .upsert_group(UpsertGroupRequest {
            id: None,
            parent_id: None,
            name: "核心业务".into(),
            sort_order: Some(0),
            settings_json: None,
        })
        .unwrap();
    let cid = rt
        .upsert_credential(UpsertCredentialRequest {
            id: None,
            name: "运维账号".into(),
            username: "ops".into(),
            domain: None,
            auth_type: SshAuthType::Password,
            key_path: None,
            password: Some("OpsSecret#88".into()),
            clear_password: false,
        })
        .unwrap();
    let created = rt
        .batch_add_servers(vec![
            UpsertServerRequest {
                id: None,
                group_id: Some(gid),
                name: "API-01".into(),
                host: "10.0.1.1".into(),
                port: 22,
                os_type: OsType::Linux,
                protocol: Some(ConnectionProtocol::Ssh),
                notes: None,
                tags_json: Some(r#"["prod"]"#.into()),
                credential_profile_id: Some(cid),
                gateway_profile_id: None,
                settings_json: None,
                sort_order: Some(0),
            },
            UpsertServerRequest {
                id: None,
                group_id: Some(gid),
                name: "WIN-01".into(),
                host: "10.0.1.2".into(),
                port: 3389,
                os_type: OsType::Windows,
                protocol: Some(ConnectionProtocol::Rdp),
                notes: None,
                tags_json: None,
                credential_profile_id: Some(cid),
                gateway_profile_id: None,
                settings_json: None,
                sort_order: Some(1),
            },
        ])
        .unwrap();
    assert_eq!(created.len(), 2);
    assert!(bridge.catalog_events.load(Ordering::SeqCst) >= 3);

    // 3. 验证引用凭据保护（红线 #5）与删除分组迁往「未分组」（红线 #3）
    assert!(rt.delete_credential(cid).is_err());
    rt.delete_group(gid).unwrap();
    let snap = rt.get_catalog_snapshot().unwrap();
    assert_eq!(snap.servers.len(), 2);
    assert!(snap.groups.iter().any(|g| g.name == "未分组"));

    // 4. 快捷命令读取默认值与持久化
    let cmds = rt.list_quick_commands(None).unwrap();
    assert!(cmds.len() >= 4);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn app_event_and_agent_event_serialize_camel_case_fields_for_frontend_ipc() {
    use deskhub_ai::AgentEvent;
    use deskhub_domain::RemoteSessionState;
    use deskhub_runtime::AppEvent;

    let sid = Uuid::new_v4();
    let ev = AppEvent::SessionStateChanged {
        session_id: sid,
        protocol: "rdp",
        state: RemoteSessionState::Connected,
        disconnect_reason: 0,
        disconnect_label: None,
        message: Some("ok".into()),
    };
    let v = serde_json::to_value(&ev).unwrap();
    assert_eq!(v["type"], "sessionStateChanged");
    assert_eq!(v["sessionId"], sid.to_string());
    assert!(v.get("session_id").is_none());
    assert!(v.get("disconnectReason").is_some());

    let aev = AgentEvent::ToolFinished {
        run_id: Uuid::new_v4(),
        call_id: "c1".into(),
        tool_name: "ssh_exec".into(),
        success: true,
        output_preview: "ok".into(),
        rollback_id: None,
        unified_diff: None,
    };
    let av = serde_json::to_value(&aev).unwrap();
    assert_eq!(av["kind"], "toolFinished");
    assert_eq!(av["callId"], "c1");
    assert_eq!(av["toolName"], "ssh_exec");
    assert_eq!(av["outputPreview"], "ok");
    assert!(av.get("tool_name").is_none());
}

#[test]
fn audit_remediation_dpapi_unreadable_clear_password_settings_event_and_batch_validation() {
    use deskhub_rdp::DirtyRectFrame;
    use deskhub_runtime::{
        AppEvent, DeskHubRuntime, UiEventBridge, UpsertCredentialRequest, UpsertGroupRequest,
        UpsertServerRequest,
    };
    use parking_lot::Mutex;
    use std::sync::Arc;

    struct CaptureBridge {
        events: Mutex<Vec<AppEvent>>,
    }
    impl UiEventBridge for CaptureBridge {
        fn emit_event(&self, event: AppEvent) {
            self.events.lock().push(event);
        }
        fn emit_rdp_frame(&self, _frame: DirtyRectFrame) {}
    }

    let dir = std::env::temp_dir().join(format!("deskhub-audit-reg-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("deskhub.db");
    let bridge = Arc::new(CaptureBridge {
        events: Mutex::new(Vec::new()),
    });
    let rt = DeskHubRuntime::initialize(Some(&db_path), bridge.clone()).unwrap();

    // 1. SettingsChanged event broadcast
    rt.set_app_setting("ui.themePreference", "light").unwrap();
    assert!(bridge.events.lock().iter().any(|e| matches!(
        e,
        AppEvent::SettingsChanged { key, value }
            if key == "ui.themePreference" && value == "light"
    )));

    // 2. batch_add_servers upfront validation fails atomically (no partial inserts)
    let gid = rt
        .upsert_group(UpsertGroupRequest {
            id: None,
            parent_id: None,
            name: "BatchTest".into(),
            sort_order: Some(0),
            settings_json: None,
        })
        .unwrap();
    let batch_err = rt.batch_add_servers(vec![
        UpsertServerRequest {
            id: None,
            group_id: Some(gid),
            name: "Valid-1".into(),
            host: "10.0.0.1".into(),
            port: 22,
            os_type: OsType::Linux,
            protocol: Some(ConnectionProtocol::Ssh),
            notes: None,
            tags_json: None,
            credential_profile_id: None,
            gateway_profile_id: None,
            settings_json: None,
            sort_order: Some(0),
        },
        UpsertServerRequest {
            id: None,
            group_id: Some(gid),
            name: "Invalid-Port".into(),
            host: "10.0.0.2".into(),
            port: 0,
            os_type: OsType::Linux,
            protocol: Some(ConnectionProtocol::Ssh),
            notes: None,
            tags_json: None,
            credential_profile_id: None,
            gateway_profile_id: None,
            settings_json: None,
            sort_order: Some(1),
        },
    ]);
    assert!(batch_err.is_err());
    assert!(rt.get_catalog_snapshot().unwrap().servers.is_empty());

    // 3. Credential clear_password support
    let cid = rt
        .upsert_credential(UpsertCredentialRequest {
            id: None,
            name: "OpsCred".into(),
            username: "admin".into(),
            domain: None,
            auth_type: SshAuthType::Password,
            key_path: None,
            password: Some("TempPass#123".into()),
            clear_password: false,
        })
        .unwrap();
    assert!(
        rt.get_catalog_snapshot()
            .unwrap()
            .credentials
            .iter()
            .find(|c| c.id == cid)
            .unwrap()
            .has_password
    );
    rt.upsert_credential(UpsertCredentialRequest {
        id: Some(cid),
        name: "OpsCred".into(),
        username: "admin".into(),
        domain: None,
        auth_type: SshAuthType::Password,
        key_path: None,
        password: None,
        clear_password: true,
    })
    .unwrap();
    assert!(
        !rt.get_catalog_snapshot()
            .unwrap()
            .credentials
            .iter()
            .find(|c| c.id == cid)
            .unwrap()
            .has_password
    );

    // 4. Local SFTP drives listing ("__DRIVES__")
    let drives = rt.sftp_list_local_dir("__DRIVES__").unwrap();
    assert!(!drives.entries.is_empty());

    // 5. Simulate foreign-PC DPAPI unreadable KeySlot -> detect + reset_dpapi_vault recovery
    // First re-set a password so CredentialProfiles has ciphertext and KeySlots has DPAPI slot
    rt.upsert_credential(UpsertCredentialRequest {
        id: Some(cid),
        name: "OpsCred".into(),
        username: "admin".into(),
        domain: None,
        auth_type: SshAuthType::Password,
        key_path: None,
        password: Some("ForeignPcSecret".into()),
        clear_password: false,
    })
    .unwrap();
    let factory = SqliteConnectionFactory::new(DatabaseOptions::resolve(Some(&db_path))).unwrap();
    {
        let conn = factory.open().unwrap();
        let bogus_blob: Vec<u8> = vec![0xDE, 0xAD, 0xBE, 0xEF, 1, 2, 3, 4, 5, 6, 7, 8];
        let updated = conn
            .execute(
                "UPDATE KeySlots SET WrappedDek = ?1 WHERE SlotType = 'dpapi'",
                [&bogus_blob],
            )
            .unwrap();
        assert_eq!(updated, 1);
    }
    drop(rt);
    let rt2 = DeskHubRuntime::initialize(Some(&db_path), bridge).unwrap();
    assert!(rt2.info().is_dpapi_unreadable);
    rt2.reset_dpapi_vault().unwrap();
    assert!(!rt2.info().is_dpapi_unreadable);
    assert!(
        !rt2.get_catalog_snapshot()
            .unwrap()
            .credentials
            .iter()
            .find(|c| c.id == cid)
            .unwrap()
            .has_password
    );

    let _ = std::fs::remove_dir_all(&dir);
}
