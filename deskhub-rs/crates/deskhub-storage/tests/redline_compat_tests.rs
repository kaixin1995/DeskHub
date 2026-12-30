use chrono::Utc;
use deskhub_domain::{
    ConnectionProtocol, CredentialProfile, OsType, Server, ServerGroup, ServerSettings,
    SmartRuleSet, SshAuthType, format_db_uuid,
};
use deskhub_storage::{
    AiSettings, AiSettingsStore, ALL_MIGRATIONS, CredentialProfileRepository, CredentialVault,
    DatabaseOptions, SchemaMigrationStatus, SchemaMigrator, ServerGroupRepository,
    ServerRepository, SettingsRepository, SqliteAuditLog, SqliteConnectionFactory,
    VirtualGroupRepository,
};
use uuid::Uuid;

fn temp_db(name: &str) -> (std::path::PathBuf, SqliteConnectionFactory) {
    let dir = std::env::temp_dir().join(format!("deskhub-test-{name}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("deskhub.db");
    let factory = SqliteConnectionFactory::new(DatabaseOptions::resolve(Some(&db))).unwrap();
    (dir, factory)
}

#[test]
fn redline_1_and_2_migration_idempotent_across_v2_rustdesk_variant() {
    let (dir, factory) = temp_db("mig-v2");
    let migrator = SchemaMigrator::new(factory.clone());
    assert_eq!(SchemaMigrator::latest_version(), ALL_MIGRATIONS.last().unwrap().version);

    // 首次建库到 v5
    let r1 = migrator.migrate().unwrap();
    assert_eq!(r1.status, SchemaMigrationStatus::FreshDatabaseCreated);
    assert_eq!(r1.to_version, 5);

    // 模拟历史 v2 RustDesk 变体（版本号回退到 2，且已有 OsType 列）后再次升级必须幂等成功
    {
        let conn = factory.open().unwrap();
        conn.execute("DELETE FROM SchemaVersions WHERE Version >= 3;", []).unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO SchemaVersions(Version, AppliedAt) VALUES(2, ?1);",
            [Utc::now().to_rfc3339()],
        )
        .unwrap();
    }
    let r2 = migrator.migrate().unwrap();
    assert_eq!(r2.status, SchemaMigrationStatus::Upgraded);
    assert_eq!(r2.from_version, 2);
    assert_eq!(r2.to_version, 5);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn redline_3_and_5_group_delete_fallback_and_credential_ref_guard() {
    let (dir, factory) = temp_db("group-cred");
    SchemaMigrator::new(factory.clone()).migrate().unwrap();

    let groups = ServerGroupRepository::new(factory.clone());
    let servers = ServerRepository::new(factory.clone());
    let creds = CredentialProfileRepository::new(factory.clone());
    let now = Utc::now();

    let root_gid = Uuid::new_v4();
    groups
        .add(&ServerGroup {
            id: root_gid,
            parent_id: None,
            name: "生产机房".into(),
            sort_order: 0,
            settings_json: None,
            created_at: now,
            updated_at: now,
        })
        .unwrap();

    let cred_id = Uuid::new_v4();
    creds
        .add(&CredentialProfile {
            id: cred_id,
            name: "ops-root".into(),
            username: "root".into(),
            domain: None,
            auth_type: SshAuthType::Password,
            key_path: None,
            has_password: false,
            created_at: now,
            updated_at: now,
        })
        .unwrap();

    let srv_id = Uuid::new_v4();
    servers
        .add(&Server {
            id: srv_id,
            group_id: root_gid,
            name: "WEB-01".into(),
            host: "10.0.0.10".into(),
            port: 22,
            os_type: OsType::Linux,
            protocol: ConnectionProtocol::Auto,
            notes: None,
            tags_json: Some(r#"["prod","web"]"#.into()),
            credential_profile_id: Some(cred_id),
            gateway_profile_id: None,
            settings_json: Some(ServerSettings::default().serialize()),
            sort_order: 0,
            created_at: now,
            updated_at: now,
        })
        .unwrap();

    // 红线 #5：被引用的凭据不可删除
    assert!(creds.delete(&cred_id).is_err());

    // 红线 #3：删除根级分组，子服务器自动迁移至「未分组」，不触发 FK 崩溃
    groups.delete(&root_gid).unwrap();
    let all_servers = servers.get_all().unwrap();
    assert_eq!(all_servers.len(), 1);
    assert_ne!(all_servers[0].group_id, root_gid);
    assert_eq!(all_servers[0].effective_protocol(), ConnectionProtocol::Ssh);

    // 解除服务器引用但仍被全局默认凭据引用时依然不可删除
    servers.delete(&srv_id).unwrap();
    let settings = SettingsRepository::new(factory.clone());
    settings
        .set_app_setting("credentials.defaultProfileId", &format_db_uuid(&cred_id))
        .unwrap();
    assert!(creds.delete(&cred_id).is_err());

    // 清除全局默认引用后可正常删除凭据
    settings.set_app_setting("credentials.defaultProfileId", "").unwrap();
    creds.delete(&cred_id).unwrap();

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn redline_6_and_7_audit_redaction_and_uppercase_guid_compat() {
    let (dir, factory) = temp_db("compat-audit");
    SchemaMigrator::new(factory.clone()).migrate().unwrap();

    // 红线 #6：审计日志拦截含敏感关键字的详情
    let audit = SqliteAuditLog::new(factory.clone());
    audit.record("test.safe", None, "ok", Some("host=10.0.0.1"));
    audit.record("test.leak", None, "ok", Some("password=SuperSecret123"));
    {
        let conn = factory.open().unwrap();
        let safe: Option<String> = conn
            .query_row(
                "SELECT DetailsJson FROM AuditEvents WHERE Action='test.safe';",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let leak: Option<String> = conn
            .query_row(
                "SELECT DetailsJson FROM AuditEvents WHERE Action='test.leak';",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(safe.as_deref(), Some("host=10.0.0.1"));
        assert!(leak.is_none());
    }

    // 红线 #7：验证大写 GUID 存储格式 + AI Settings DPAPI 往返 + 虚拟分组与智能分组
    let id = Uuid::new_v4();
    let upper = format_db_uuid(&id);
    assert_eq!(upper, id.hyphenated().to_string().to_ascii_uppercase());

    let settings_repo = SettingsRepository::new(factory.clone());
    let ai_store = AiSettingsStore::new(&settings_repo);
    ai_store
        .save(&AiSettings {
            base_url: "https://api.deepseek.com/v1".into(),
            api_key: "sk-test-secret-key".into(),
            model: "deepseek-chat".into(),
            reasoning: "medium".into(),
            context_window_tokens: 131072,
        })
        .unwrap();
    let loaded = ai_store.load().unwrap().unwrap();
    assert_eq!(loaded.api_key, "sk-test-secret-key");
    assert_eq!(loaded.context_window_tokens, 131072);

    let rules = SmartRuleSet::parse(Some(
        r#"{"v":1,"match":"all","rules":[{"kind":"host","op":"prefix","value":"10.0."},{"kind":"tag","op":"equals","value":"prod"}]}"#,
    ));
    assert!(rules.matches("WEB-01", "10.0.0.10", &["PROD".into()]));
    assert!(!rules.matches("WEB-01", "192.168.1.10", &["PROD".into()]));

    let _vg = VirtualGroupRepository::new(factory.clone());
    let _vault = CredentialVault::new(factory).unwrap();

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn golden_dotnet_master_and_recovery_db_byte_compat() {
    use deskhub_domain::{AudioRedirection, KeyboardHookMode, ResolutionMode, VaultStatus};
    let workspace_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let fixture_db = workspace_root.join("tests").join("fixtures").join("dotnet_master_v4.db");
    let recovery_file = workspace_root.join("tests").join("fixtures").join("dotnet_master_recovery.txt");
    assert!(fixture_db.exists(), "golden fixture missing: {}", fixture_db.display());

    let dir = std::env::temp_dir().join(format!("deskhub-golden-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let work_db = dir.join("deskhub.db");
    std::fs::copy(&fixture_db, &work_db).unwrap();

    let factory = SqliteConnectionFactory::new(DatabaseOptions::resolve(Some(&work_db))).unwrap();
    let mig = SchemaMigrator::new(factory.clone()).migrate().unwrap();
    // 老 .NET v4 真实库应自动备份并无损升级至 v5（P4.5 验收标准）
    assert_eq!(mig.status, SchemaMigrationStatus::Upgraded);
    assert_eq!(mig.from_version, 4);
    assert_eq!(mig.to_version, 5);
    assert!(mig.backup_path.as_ref().is_some_and(|p| p.exists()));

    // 1. 读取 .NET 写入的大写 GUID 分组/服务器/设置
    let groups = ServerGroupRepository::new(factory.clone()).get_all().unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].name, "生产环境");

    let servers = ServerRepository::new(factory.clone()).get_all().unwrap();
    assert_eq!(servers.len(), 2);
    let win = servers.iter().find(|s| s.name == "WIN-APP-01").unwrap();
    let lin = servers.iter().find(|s| s.name == "WEB-LINUX-01").unwrap();
    assert_eq!(win.effective_protocol(), ConnectionProtocol::Rdp);
    assert_eq!(lin.effective_protocol(), ConnectionProtocol::Ssh);
    assert_eq!(lin.port, 2222);

    let parsed = ServerSettings::parse(win.settings_json.as_deref());
    assert_eq!(parsed.resolution_mode, ResolutionMode::Fixed);
    assert_eq!(parsed.fixed_width, 1920);
    assert_eq!(parsed.fixed_height, 1080);
    assert_eq!(parsed.color_tag.as_deref(), Some("red"));
    assert!(parsed.redirect_drives);
    assert_eq!(parsed.audio, AudioRedirection::PlayOnRemoteComputer);
    assert_eq!(parsed.keyboard, KeyboardHookMode::OnRemote);

    // 2. 用主密码解开 .NET 加密的 DEK 与密码密文（红线 #7 跨语言字节级验证）
    let cred_id = Uuid::parse_str("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee").unwrap();
    let vault = CredentialVault::new(factory.clone()).unwrap();
    assert_eq!(vault.status(), VaultStatus::Locked);
    vault.unlock("DeskHubMaster#2026").unwrap();
    let pw = vault.try_get_password(&cred_id).unwrap().unwrap();
    assert_eq!(pw.as_str(), "DotNetP@ssword!2026");

    // 3. 用 .NET 生成的恢复密钥解锁
    let recovery = std::fs::read_to_string(&recovery_file).unwrap();
    vault.lock().unwrap();
    vault.unlock_with_recovery_key(recovery.trim()).unwrap();
    let pw2 = vault.try_get_password(&cred_id).unwrap().unwrap();
    assert_eq!(pw2.as_str(), "DotNetP@ssword!2026");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn golden_dotnet_dpapi_and_ai_settings_live_compat() {
    let temp_dpapi = std::env::temp_dir().join("deskhub_dotnet_dpapi_v4.db");
    if !temp_dpapi.exists() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("deskhub-dpapi-live-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let work_db = dir.join("deskhub.db");
    std::fs::copy(&temp_dpapi, &work_db).unwrap();

    let factory = SqliteConnectionFactory::new(DatabaseOptions::resolve(Some(&work_db))).unwrap();
    let vault = CredentialVault::new(factory.clone()).unwrap();
    let cred_id = Uuid::parse_str("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee").unwrap();
    let pw = vault.try_get_password(&cred_id).unwrap().unwrap();
    assert_eq!(pw.as_str(), "DpapiSecret#Win11");

    let settings = SettingsRepository::new(factory);
    let ai = AiSettingsStore::new(&settings).load().unwrap().unwrap();
    assert_eq!(ai.base_url, "https://api.deepseek.com/v1");
    assert_eq!(ai.api_key, "sk-dotnet-dpapi-ai-key");
    assert_eq!(ai.model, "deepseek-reasoner");
    assert_eq!(ai.reasoning, "high");
    assert_eq!(ai.context_window_tokens, 131072);

    let _ = std::fs::remove_dir_all(&dir);
}
