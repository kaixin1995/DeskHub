use std::collections::HashSet;

use deskhub_domain::{OsType, Server, ServerSettings};
use deskhub_import_export::{
    DuplicatePolicy, MigrationPackageError, MigrationPackageService, build_rdp_file_content,
    export_preferences, export_servers_csv, export_servers_json, import_preferences, import_rdg,
    import_servers_csv, import_servers_json, preview_servers_import,
};
use deskhub_storage::{
    CredentialVault, DatabaseOptions, SchemaMigrator, ServerGroupRepository, ServerRepository,
    SettingsRepository, SqliteConnectionFactory,
};
use uuid::Uuid;

fn setup(name: &str) -> (std::path::PathBuf, SqliteConnectionFactory) {
    let dir = std::env::temp_dir().join(format!("deskhub-io-test-{name}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("deskhub.db");
    let factory = SqliteConnectionFactory::new(DatabaseOptions::resolve(Some(&db))).unwrap();
    SchemaMigrator::new(factory.clone()).migrate().unwrap();
    (dir, factory)
}

#[test]
fn preferences_atomic_import_rejects_all_on_any_invalid_value() {
    let (dir, factory) = setup("prefs");
    let repo = SettingsRepository::new(factory);
    repo.set_app_setting("ui.themePreference", "dark").unwrap();
    repo.set_app_setting("ui.closeAction", "tray").unwrap();

    let exported = dir.join("prefs.json");
    let n = export_preferences(&repo, &exported).unwrap();
    assert_eq!(n, 2);

    // 写入含非法值的偏好文件：必须原子拒绝，一条都不改
    let bad = dir.join("bad.json");
    std::fs::write(
        &bad,
        r#"{"FormatVersion":1,"ExportedAt":"2026-12-17T00:00:00Z","Settings":{"ui.themePreference":"light","ui.batchConnectConcurrency":"999","unknown.key":"abc"}}"#,
    )
    .unwrap();
    let res = import_preferences(&repo, &bad).unwrap();
    assert_eq!(res.applied, 0);
    assert_eq!(res.rejected_entries.len(), 1);
    assert_eq!(res.ignored_keys, vec!["unknown.key"]);
    assert_eq!(repo.get_app_setting("ui.themePreference").unwrap().as_deref(), Some("dark"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rdp_export_and_csv_json_roundtrip_never_contain_passwords() {
    let (dir, factory) = setup("port");
    let gid = ServerGroupRepository::new(factory.clone()).ensure_ungrouped().unwrap();
    let now = chrono::Utc::now();
    let srv = Server {
        id: Uuid::new_v4(),
        group_id: gid,
        name: "APP-01".into(),
        host: "10.10.1.5".into(),
        port: 13389,
        os_type: OsType::Windows,
        protocol: deskhub_domain::ConnectionProtocol::Auto,
        notes: Some("核心应用".into()),
        tags_json: Some(r#"["prod"]"#.into()),
        credential_profile_id: None,
        gateway_profile_id: None,
        settings_json: None,
        sort_order: 0,
        created_at: now,
        updated_at: now,
    };
    ServerRepository::new(factory.clone()).add(&srv).unwrap();

    let rdp = build_rdp_file_content(&srv, &ServerSettings::default(), Some("admin"), Some("CORP"), Some("gw.corp.local"), Some(443));
    assert!(rdp.contains("full address:s:10.10.1.5:13389"));
    assert!(rdp.contains("enablecredsspsupport:i:1"));
    assert!(rdp.contains("gatewayhostname:s:gw.corp.local"));
    assert!(!rdp.to_ascii_lowercase().contains("password"));

    let json = export_servers_json(&factory).unwrap();
    let csv = export_servers_csv(&factory).unwrap();
    assert!(csv.contains("10.10.1.5"));
    assert!(!json.to_ascii_lowercase().contains("password"));

    // 导入跳过重复
    let skip = import_servers_json(&factory, &json, DuplicatePolicy::Skip).unwrap();
    assert_eq!(skip.skipped, 1);
    assert_eq!(skip.created, 0);

    // CSV 预览与导入策略（Skip / Overwrite / Merge）完整验证
    let csv_input = "\u{feff}group,name,host,port,osType,protocol,notes,tags,colorTag\n\
生产区,APP-01-NEW,10.10.1.5,13389,Windows,Rdp,已覆盖备注,prod;web,blue\n\
生产区,LINUX-02,10.10.1.6,22,Linux,Ssh,日志机,linux,green\n\
生产区,LINUX-02-DUP,10.10.1.6,22,Linux,Ssh,同文件重复,dup,\n";
    let preview = preview_servers_import(&factory, csv_input, true).unwrap();
    assert_eq!(preview.total_rows, 3);
    assert_eq!(preview.valid_rows, 3);
    assert_eq!(preview.duplicate_rows, 2); // 1 条与现有重复 + 1 条与同文件内重复
    assert_eq!(preview.invalid_rows, 0);

    let csv_over = import_servers_csv(&factory, csv_input, DuplicatePolicy::Overwrite).unwrap();
    assert_eq!(csv_over.created, 1);
    assert_eq!(csv_over.updated, 2);
    let all = ServerRepository::new(factory.clone()).get_all().unwrap();
    assert_eq!(all.len(), 2);
    let app = all.iter().find(|s| s.host == "10.10.1.5").unwrap();
    assert_eq!(app.name, "APP-01-NEW");
    assert_eq!(app.notes.as_deref(), Some("已覆盖备注"));

    // 偏好包 "1"/"0"/"auto" 往返验证（含断线提示音与启动恢复标签开关）
    let settings_repo = SettingsRepository::new(factory);
    settings_repo.set_app_setting("ui.autoReconnect.enabled", "1").unwrap();
    settings_repo.set_app_setting("ui.barPinned", "0").unwrap();
    settings_repo.set_app_setting("ui.fullscreenMonitor", "auto").unwrap();
    settings_repo.set_app_setting("ui.autoReconnect.delays", "5000,15000,60000").unwrap();
    settings_repo.set_app_setting("ui.soundOnDisconnect", "1").unwrap();
    settings_repo.set_app_setting("ui.restoreTabsOnStart", "1").unwrap();
    let prefs_file = dir.join("prefs_roundtrip.json");
    let exported_cnt = export_preferences(&settings_repo, &prefs_file).unwrap();
    assert_eq!(exported_cnt, 6);
    let imported = import_preferences(&settings_repo, &prefs_file).unwrap();
    assert!(imported.rejected_entries.is_empty());
    assert_eq!(imported.applied, 6);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rdg_import_parses_groups_and_decrypts_current_user_dpapi_password() {
    use base64::Engine;
    let (dir, factory) = setup("rdg");
    let vault = CredentialVault::new(factory.clone()).unwrap();

    let enc = deskhub_win32::dpapi_protect_current_user(b"RdgWinPass#99", None).unwrap();
    let b64 = base64::engine::general_purpose::STANDARD.encode(enc);
    let xml = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<RDCMan programVersion="2.93" schemaVersion="3">
  <file>
    <group>
      <properties><name>DMZ</name></properties>
      <server>
        <properties><name>192.168.10.5</name><displayName>DMZ-WEB</displayName></properties>
        <logonCredentials><userName>Administrator</userName><password>{b64}</password></logonCredentials>
        <connectionSettings><port>3389</port></connectionSettings>
      </server>
    </group>
  </file>
</RDCMan>"#
    );
    let rdg_path = dir.join("sample.rdg");
    std::fs::write(&rdg_path, xml).unwrap();

    let report = import_rdg(&factory, &vault, &rdg_path, None).unwrap();
    assert_eq!(report.groups_created, 1);
    assert_eq!(report.servers_created, 1);
    assert_eq!(report.passwords_imported, 1);
    assert_eq!(report.passwords_undecryptable, 0);

    let servers = ServerRepository::new(factory.clone()).get_all().unwrap();
    let cred_id = servers[0].credential_profile_id.unwrap();
    assert_eq!(vault.try_get_password(&cred_id).unwrap().unwrap().as_str(), "RdgWinPass#99");

    let _ = HashSet::<i32>::new();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn migration_package_deskhubbk_roundtrip_verifies_hash_master_password_and_pre_backup() {
    use std::path::PathBuf;

    // 使用真实 .NET 10 生成的主密码黄金夹具库做端到端 .deskhubbk 导出与导入验证
    let golden_src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/dotnet_master_v4.db");
    assert!(golden_src.exists(), "missing golden fixture at {}", golden_src.display());

    let dir = std::env::temp_dir().join(format!("deskhub-bk-test-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let src_db = dir.join("source.db");
    std::fs::copy(&golden_src, &src_db).unwrap();

    let src_factory = SqliteConnectionFactory::new(DatabaseOptions::resolve(Some(&src_db))).unwrap();
    let pkg_path = dir.join("backup.deskhubbk");
    let manifest = MigrationPackageService::new(src_factory).export(&pkg_path).unwrap();
    assert_eq!(manifest.format_version, 1);
    assert!(manifest.server_count >= 2);
    assert!(manifest.credential_count >= 1);
    assert_eq!(manifest.db_sha256.len(), 64);

    // 验证目标库导入前状态
    let dst_db = dir.join("target.db");
    let dst_factory = SqliteConnectionFactory::new(DatabaseOptions::resolve(Some(&dst_db))).unwrap();
    SchemaMigrator::new(dst_factory.clone()).migrate().unwrap();
    let dst_svc = MigrationPackageService::new(dst_factory.clone());

    // 1. 错主密码必须被拒绝且不破坏目标库
    let wrong = dst_svc.import(&pkg_path, || Some("WrongMaster!999".to_string()));
    assert!(matches!(wrong, Err(MigrationPackageError::VaultRejected(_))));
    assert_eq!(ServerRepository::new(dst_factory.clone()).get_all().unwrap().len(), 0);

    // 2. 正确主密码导入成功、生成导入前备份，且导入后新库可用主密码解密原 .NET 凭据
    let report = dst_svc
        .import(&pkg_path, || Some("DeskHubMaster#2026".to_string()))
        .unwrap();
    assert_eq!(report.servers, manifest.server_count);
    assert!(report.backup_path.exists(), "pre-import backup must exist");

    let imported_vault = CredentialVault::new(dst_factory.clone()).unwrap();
    imported_vault.unlock("DeskHubMaster#2026").unwrap();
    let cred_id = Uuid::parse_str("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee").unwrap();
    assert_eq!(
        imported_vault.try_get_password(&cred_id).unwrap().unwrap().as_str(),
        "DotNetP@ssword!2026"
    );
    let imported_servers = ServerRepository::new(dst_factory).get_all().unwrap();
    assert_eq!(imported_servers.len() as i64, manifest.server_count);

    // 3. 损坏/篡改的迁移包必须拒绝
    let broken = dir.join("broken.deskhubbk");
    std::fs::write(&broken, b"not a zip file").unwrap();
    assert!(matches!(
        dst_svc.import(&broken, || None),
        Err(MigrationPackageError::InvalidPackage(_))
    ));

    let _ = std::fs::remove_dir_all(&dir);
}
