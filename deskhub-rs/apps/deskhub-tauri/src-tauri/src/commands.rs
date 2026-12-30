//! 薄 Tauri 2 命令代理层（铁律 #2：严禁写任何业务逻辑，全部委托 `DeskHubRuntime`）。

use std::collections::HashMap;
use std::path::PathBuf;

use deskhub_ai::{FileRollbackRecord, PersistedOpsSession, SafetyMode};
use deskhub_domain::{GatewayProfile, ServerSettings, SmartGroup, VaultStatus};
use deskhub_import_export::{
    DuplicatePolicy, ImportPreview, ImportSummary, MigrationImportReport, MigrationManifest,
    PreferencesImportResult, RdgImportReport,
};
use deskhub_ssh::{CustomDangerRule, QuickCommand, SftpDirListing, SshConnectRequest};
use deskhub_krp::{
    KrpConnectParams, KrpDiscoveredPeer, KrpDisplayModesView, KrpFrameWsEndpoint,
    KrpInputDiagnosticsView, KrpRelayProbeView, KrpTargetView,
};
use deskhub_rdp::{RdpConnectConfig, RdpMaintenanceAction};
use deskhub_runtime::{
    AppEvent, CatalogSnapshot, ConnectedSessionDescriptor, KrpQuickConnectRequest, LaunchIntent,
    PortProbeResult, ResolvedCredential, RuntimeInfo, SshSessionSnapshot, UpsertCredentialRequest,
    UpsertGroupRequest, UpsertRelayRequest, UpsertServerRequest,
};
use deskhub_storage::{AiSettings, AuditEventRecord};
use serde::Deserialize;
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{AppHandle, Manager, State, WebviewWindow};
use uuid::Uuid;

use crate::desktop::{
    DesktopShellState, force_exit_app, open_detached_session_window,
    set_window_immersive_fullscreen,
};
use crate::AppState;

// =========================================================================
// 1. Runtime & Window / Desktop Shell
// =========================================================================

#[tauri::command]
pub fn get_runtime_info(state: State<'_, AppState>) -> RuntimeInfo {
    state.runtime.info()
}

#[tauri::command]
pub fn take_pending_launch_intent(state: State<'_, AppState>) -> Option<LaunchIntent> {
    state.pending_launch_intent.lock().take()
}

#[tauri::command]
pub fn register_rdp_frame_channel(
    window: WebviewWindow,
    state: State<'_, AppState>,
    channel: Channel<InvokeResponseBody>,
) {
    state
        .bridge
        .set_frame_channel(window.label().to_string(), channel);
}

#[tauri::command]
pub async fn set_immersive_fullscreen(
    window: WebviewWindow,
    enabled: bool,
    monitor_index: Option<usize>,
) -> Result<(), String> {
    set_window_immersive_fullscreen(&window, enabled, monitor_index).await
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn detach_session_window(
    app: AppHandle,
    state: State<'_, AppState>,
    shell: State<'_, DesktopShellState>,
    session_id: String,
    protocol: String,
    title: String,
    server_id: Option<String>,
    host: Option<String>,
    port: Option<u16>,
    width: Option<u32>,
    height: Option<u32>,
    initial_state: Option<String>,
) -> Result<String, String> {
    // Tauri v2 Windows 铁律：创建 WebviewWindow 必须在 async 命令（非主 UI 线程）内执行，
    // 否则在主线程同步调用 WebviewWindowBuilder::build 会触发 WebView2 死锁导致新窗口永久白屏。
    let theme_pref = state
        .runtime
        .get_all_app_settings()
        .ok()
        .and_then(|m| m.get("ui.themePreference").cloned())
        .unwrap_or_else(|| "dark".to_string());
    open_detached_session_window(
        &app,
        &shell,
        &session_id,
        &protocol,
        &title,
        server_id.as_deref(),
        host.as_deref(),
        port,
        width,
        height,
        initial_state.as_deref(),
        &theme_pref,
    )
}

#[tauri::command]
pub async fn confirm_app_close(
    app: AppHandle,
    state: State<'_, AppState>,
    action: String,
    remember: bool,
) -> Result<(), String> {
    let normalized = match action.trim().to_ascii_lowercase().as_str() {
        "tray" => "tray",
        "exit" => "exit",
        _ => "ask",
    };
    if remember && normalized != "ask" {
        let _ = state.runtime.set_app_setting("ui.closeAction", normalized);
    }
    match normalized {
        "tray" => {
            if let Some(win) = app.get_webview_window("main") {
                let _ = win.hide();
            }
        }
        "exit" => force_exit_app(&app),
        _ => {}
    }
    Ok(())
}

#[tauri::command]
pub async fn pick_open_file(
    window: WebviewWindow,
    title: String,
    extensions: Vec<String>,
) -> Option<String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    // 独立 OS 线程运行 Windows 通用文件对话框并绑定父窗口句柄（确保干净 COM STA 与正确 Z-order）
    let _ = std::thread::Builder::new()
        .name("deskhub-rfd-open".into())
        .spawn(move || {
            let mut dlg = rfd::FileDialog::new()
                .set_title(&title)
                .set_parent(&window);
            if !extensions.is_empty() {
                let ext_refs: Vec<&str> = extensions.iter().map(|s| s.as_str()).collect();
                dlg = dlg.add_filter("Files", &ext_refs);
            }
            dlg = dlg.add_filter("All Files", &["*"]);
            let picked = dlg.pick_file().map(|p| p.to_string_lossy().into_owned());
            let _ = tx.send(picked);
        });
    rx.await.ok().flatten()
}

#[tauri::command]
pub async fn pick_save_file(
    window: WebviewWindow,
    title: String,
    default_name: Option<String>,
    extensions: Vec<String>,
) -> Option<String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let _ = std::thread::Builder::new()
        .name("deskhub-rfd-save".into())
        .spawn(move || {
            let mut dlg = rfd::FileDialog::new()
                .set_title(&title)
                .set_parent(&window);
            if let Some(name) = default_name {
                dlg = dlg.set_file_name(&name);
            }
            if !extensions.is_empty() {
                let ext_refs: Vec<&str> = extensions.iter().map(|s| s.as_str()).collect();
                dlg = dlg.add_filter("Files", &ext_refs);
            }
            let picked = dlg.save_file().map(|p| p.to_string_lossy().into_owned());
            let _ = tx.send(picked);
        });
    rx.await.ok().flatten()
}

// =========================================================================
// 2. Vault 主密码安全管理（600k PBKDF2 全部在后台线程池执行，绝不阻塞 UI 线程）
// =========================================================================

#[tauri::command]
pub fn vault_status(state: State<'_, AppState>) -> VaultStatus {
    state.runtime.vault_status()
}

#[tauri::command]
pub async fn unlock_vault(
    state: State<'_, AppState>,
    master_password: String,
) -> Result<VaultStatus, String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || rt.unlock_vault(&master_password))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn unlock_vault_with_recovery(
    state: State<'_, AppState>,
    recovery_key: String,
) -> Result<VaultStatus, String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || rt.unlock_vault_with_recovery(&recovery_key))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn lock_vault(state: State<'_, AppState>) -> Result<VaultStatus, String> {
    state.runtime.lock_vault().map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn enable_master_password(
    state: State<'_, AppState>,
    master_password: String,
) -> Result<String, String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || rt.enable_master_password(&master_password))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn change_master_password(
    state: State<'_, AppState>,
    old_password: String,
    new_password: String,
) -> Result<String, String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || rt.change_master_password(&old_password, &new_password))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn disable_master_password(
    state: State<'_, AppState>,
    current_password: String,
) -> Result<(), String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || rt.disable_master_password(&current_password))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn reset_dpapi_vault(state: State<'_, AppState>) -> Result<(), String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || rt.reset_dpapi_vault())
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

// =========================================================================
// 3. 资产目录 CRUD、在线探测、凭据继承链
// =========================================================================

#[tauri::command]
pub fn get_catalog_snapshot(state: State<'_, AppState>) -> Result<CatalogSnapshot, String> {
    state.runtime.get_catalog_snapshot().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn upsert_group(state: State<'_, AppState>, req: UpsertGroupRequest) -> Result<Uuid, String> {
    state.runtime.upsert_group(req).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_group(state: State<'_, AppState>, group_id: Uuid) -> Result<(), String> {
    state.runtime.delete_group(group_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn upsert_server(state: State<'_, AppState>, req: UpsertServerRequest) -> Result<Uuid, String> {
    state.runtime.upsert_server(req).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn batch_add_servers(
    state: State<'_, AppState>,
    items: Vec<UpsertServerRequest>,
) -> Result<Vec<Uuid>, String> {
    state.runtime.batch_add_servers(items).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_server(state: State<'_, AppState>, server_id: Uuid) -> Result<(), String> {
    state.runtime.delete_server(server_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn set_favorite(state: State<'_, AppState>, server_id: Uuid, favorite: bool) -> Result<(), String> {
    state
        .runtime
        .set_favorite(server_id, favorite)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn upsert_credential(
    state: State<'_, AppState>,
    req: UpsertCredentialRequest,
) -> Result<Uuid, String> {
    state.runtime.upsert_credential(req).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_credential(state: State<'_, AppState>, credential_id: Uuid) -> Result<(), String> {
    state
        .runtime
        .delete_credential(credential_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn upsert_gateway(state: State<'_, AppState>, gateway: GatewayProfile) -> Result<Uuid, String> {
    state.runtime.upsert_gateway(gateway).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_gateway(state: State<'_, AppState>, gateway_id: Uuid) -> Result<(), String> {
    state
        .runtime
        .delete_gateway(gateway_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn upsert_smart_group(state: State<'_, AppState>, smart_group: SmartGroup) -> Result<Uuid, String> {
    state
        .runtime
        .upsert_smart_group(smart_group)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_smart_group(state: State<'_, AppState>, smart_group_id: Uuid) -> Result<(), String> {
    state
        .runtime
        .delete_smart_group(smart_group_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_known_host(state: State<'_, AppState>, host: String, port: u16) -> Result<(), String> {
    state
        .runtime
        .delete_known_host(&host, port)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn upsert_self_hosted_relay(
    state: State<'_, AppState>,
    req: UpsertRelayRequest,
) -> Result<Uuid, String> {
    state
        .runtime
        .upsert_self_hosted_relay(req)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_self_hosted_relay(state: State<'_, AppState>, relay_id: Uuid) -> Result<(), String> {
    state
        .runtime
        .delete_self_hosted_relay(relay_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn resolve_server_credential(
    state: State<'_, AppState>,
    server_id: Uuid,
) -> Result<Option<ResolvedCredential>, String> {
    state
        .runtime
        .resolve_server_credential(server_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn probe_server_port(
    state: State<'_, AppState>,
    host: String,
    port: u16,
) -> Result<PortProbeResult, String> {
    Ok(state.runtime.probe_server_port(&host, port).await)
}

// =========================================================================
// 4. 设置、AI 设置、快捷命令、审计日志、导入导出
// =========================================================================

#[tauri::command]
pub fn get_all_app_settings(state: State<'_, AppState>) -> Result<HashMap<String, String>, String> {
    state.runtime.get_all_app_settings().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn set_app_setting(state: State<'_, AppState>, key: String, value: String) -> Result<(), String> {
    state
        .runtime
        .set_app_setting(&key, &value)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_ui_state(state: State<'_, AppState>, key: String) -> Result<Option<String>, String> {
    state.runtime.get_ui_state(&key).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn set_ui_state(state: State<'_, AppState>, key: String, value: String) -> Result<(), String> {
    state.runtime.set_ui_state(&key, &value).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_ai_settings(state: State<'_, AppState>) -> Result<Option<AiSettings>, String> {
    state.runtime.get_ai_settings().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn save_ai_settings(state: State<'_, AppState>, settings: AiSettings) -> Result<(), String> {
    state
        .runtime
        .save_ai_settings(&settings)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn list_ai_models(
    state: State<'_, AppState>,
    base_url: String,
    api_key: String,
) -> Result<Vec<String>, String> {
    state
        .runtime
        .list_ai_models(&base_url, &api_key)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn test_ai_connection(
    state: State<'_, AppState>,
    settings: AiSettings,
) -> Result<String, String> {
    state
        .runtime
        .test_ai_connection(&settings)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn list_quick_commands(
    state: State<'_, AppState>,
    server_id: Option<Uuid>,
) -> Result<Vec<QuickCommand>, String> {
    state
        .runtime
        .list_quick_commands(server_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn save_quick_commands(
    state: State<'_, AppState>,
    commands: Vec<QuickCommand>,
) -> Result<(), String> {
    state
        .runtime
        .save_quick_commands(&commands)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn upsert_quick_command(
    state: State<'_, AppState>,
    command: QuickCommand,
) -> Result<Vec<QuickCommand>, String> {
    state
        .runtime
        .upsert_quick_command(command)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_quick_command(
    state: State<'_, AppState>,
    id: String,
    server_id: Option<Uuid>,
) -> Result<Vec<QuickCommand>, String> {
    state
        .runtime
        .delete_quick_command(&id, server_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn validate_danger_regex(state: State<'_, AppState>, pattern: String) -> Result<(), String> {
    state
        .runtime
        .validate_danger_regex(&pattern)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn list_audit_events(
    state: State<'_, AppState>,
    limit: Option<usize>,
) -> Result<Vec<AuditEventRecord>, String> {
    state
        .runtime
        .list_audit_events(limit.unwrap_or(100))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn import_rdg_file(
    state: State<'_, AppState>,
    path: String,
    target_parent_group_id: Option<Uuid>,
) -> Result<RdgImportReport, String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || {
        rt.import_rdg_file(&PathBuf::from(path), target_parent_group_id)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn export_servers_file(
    state: State<'_, AppState>,
    path: String,
    format: String,
) -> Result<(), String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let content = if format.eq_ignore_ascii_case("csv") {
            rt.export_servers_csv_text().map_err(|e| e.to_string())?
        } else {
            rt.export_servers_json_text().map_err(|e| e.to_string())?
        };
        std::fs::write(path, content).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn preview_servers_import_file(
    state: State<'_, AppState>,
    path: String,
) -> Result<ImportPreview, String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let is_csv = path.to_ascii_lowercase().ends_with(".csv");
        let raw = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        rt.preview_servers_import_text(&raw, is_csv)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn import_servers_list_file(
    state: State<'_, AppState>,
    path: String,
    policy: DuplicatePolicy,
) -> Result<ImportSummary, String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let is_csv = path.to_ascii_lowercase().ends_with(".csv");
        let raw = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        if is_csv {
            rt.import_servers_csv_text(&raw, policy)
                .map_err(|e| e.to_string())
        } else {
            rt.import_servers_json_text(&raw, policy)
                .map_err(|e| e.to_string())
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn list_builtin_danger_rules(state: State<'_, AppState>) -> Vec<CustomDangerRule> {
    state.runtime.list_builtin_danger_rules()
}

#[tauri::command]
pub fn open_folder_in_explorer(state: State<'_, AppState>, kind: String) -> Result<String, String> {
    let data_dir = state.runtime.data_dir();
    let base_dir = data_dir
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .to_path_buf();
    let target = match kind.trim().to_ascii_lowercase().as_str() {
        "logs" => base_dir.join("logs"),
        "screenshots" => base_dir.join("screenshots"),
        _ => data_dir,
    };
    let _ = std::fs::create_dir_all(&target);
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer.exe")
            .arg(&target)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    Ok(target.to_string_lossy().into_owned())
}

#[tauri::command]
pub async fn import_servers_json_file(
    state: State<'_, AppState>,
    path: String,
    policy: DuplicatePolicy,
) -> Result<ImportSummary, String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let raw = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        rt.import_servers_json_text(&raw, policy)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn export_server_rdp_file(
    state: State<'_, AppState>,
    server_id: Uuid,
    path: String,
) -> Result<(), String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || {
        rt.export_server_rdp_file(server_id, &PathBuf::from(path))
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn export_preferences_file(state: State<'_, AppState>, path: String) -> Result<usize, String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || rt.export_preferences_file(&PathBuf::from(path)))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn import_preferences_file(
    state: State<'_, AppState>,
    path: String,
) -> Result<PreferencesImportResult, String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || rt.import_preferences_file(&PathBuf::from(path)))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn export_migration_package(
    state: State<'_, AppState>,
    path: String,
) -> Result<MigrationManifest, String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || rt.export_migration_package(&PathBuf::from(path)))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn import_migration_package(
    state: State<'_, AppState>,
    path: String,
    master_password: Option<String>,
) -> Result<MigrationImportReport, String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || {
        rt.import_migration_package(&PathBuf::from(path), master_password)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

// =========================================================================
// 5. 统一连接、RDP、SSH、SFTP、AI Agent、KRP 会话命令
// =========================================================================

#[tauri::command]
pub async fn connect_server(
    state: State<'_, AppState>,
    server_id: Uuid,
    width: Option<u32>,
    height: Option<u32>,
    cols: Option<u32>,
    rows: Option<u32>,
) -> Result<ConnectedSessionDescriptor, String> {
    let rt = state.runtime.clone();
    let w = width.unwrap_or(1280);
    let h = height.unwrap_or(720);
    let c = cols.unwrap_or(100);
    let r = rows.unwrap_or(30);
    // 在 Tokio 异步上下文内执行（spawn_blocking 线程同样持有 Tokio runtime handle），
    // 既不阻塞 WebView2 主线程，又确保 SSH 会话在共享 Tokio 运行时上派生而绝不 panic 闪退。
    tauri::async_runtime::spawn_blocking(move || rt.connect_server(server_id, w, h, c, r))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn batch_connect_servers(
    state: State<'_, AppState>,
    server_ids: Vec<Uuid>,
    concurrency: Option<usize>,
    width: Option<u32>,
    height: Option<u32>,
) -> Result<Vec<Result<ConnectedSessionDescriptor, String>>, String> {
    Ok(state
        .runtime
        .batch_connect_servers(
            server_ids,
            concurrency.unwrap_or(5),
            width.unwrap_or(1280),
            height.unwrap_or(720),
        )
        .await)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartRdpArgs {
    pub session_id: Option<Uuid>,
    pub title: String,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub domain: Option<String>,
    pub password: Option<String>,
    pub width: u32,
    pub height: u32,
    pub gateway_hostname: Option<String>,
    pub gateway_port: Option<u16>,
}

#[tauri::command]
pub async fn start_rdp_session(state: State<'_, AppState>, args: StartRdpArgs) -> Result<Uuid, String> {
    let cfg = RdpConnectConfig {
        session_id: args.session_id.unwrap_or_else(Uuid::new_v4),
        title: args.title,
        host: args.host,
        port: args.port,
        username: args.username,
        domain: args.domain,
        password: args.password,
        width: args.width,
        height: args.height,
        settings: ServerSettings::default(),
        gateway_hostname: args.gateway_hostname,
        gateway_port: args.gateway_port.unwrap_or(443),
        gateway_username: None,
        gateway_domain: None,
        gateway_password: None,
        ignore_certificate: true,
    };
    state.runtime.start_rdp(cfg).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn rdp_mouse(
    state: State<'_, AppState>,
    session_id: Uuid,
    flags: u16,
    x: u16,
    y: u16,
) -> Result<(), String> {
    // 非阻塞入队每会话 FIFO 输入通道（纳秒级返回，严格保证移动+点击/Shift+键/中文 IME 绝对保序）
    state
        .runtime
        .rdp_mouse(session_id, flags, x, y)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn rdp_key(
    state: State<'_, AppState>,
    session_id: Uuid,
    flags: u16,
    scancode: u16,
) -> Result<(), String> {
    state
        .runtime
        .rdp_key(session_id, flags, scancode)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn rdp_unicode(
    state: State<'_, AppState>,
    session_id: Uuid,
    flags: u16,
    codepoint: u16,
) -> Result<(), String> {
    state
        .runtime
        .rdp_unicode(session_id, flags, codepoint)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn rdp_resize(
    state: State<'_, AppState>,
    session_id: Uuid,
    width: u32,
    height: u32,
    desktop_scale: u32,
) -> Result<(), String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || {
        rt.rdp_resize(session_id, width, height, desktop_scale)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn rdp_request_full_frame(state: State<'_, AppState>, session_id: Uuid) -> Result<(), String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || rt.rdp_request_full_frame(session_id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn rdp_sync_local_clipboard(
    state: State<'_, AppState>,
    session_id: Uuid,
    only_if_changed: Option<bool>,
) -> Result<String, String> {
    let rt = state.runtime.clone();
    let only_changed = only_if_changed.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        rt.rdp_sync_local_clipboard(session_id, only_changed)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn rdp_save_screenshot(state: State<'_, AppState>, session_id: Uuid) -> Result<String, String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || {
        rt.rdp_save_screenshot(session_id)
            .map(|p| p.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn rdp_send_maintenance(
    state: State<'_, AppState>,
    session_id: Uuid,
    action: String,
) -> Result<(), String> {
    let act = match action.trim().to_ascii_lowercase().as_str() {
        "rdpclip" | "repair_clipboard" => RdpMaintenanceAction::RepairClipboard,
        "explorer" | "restart_explorer" => RdpMaintenanceAction::RestartExplorer,
        "taskmgr" | "task_manager" => RdpMaintenanceAction::TaskManager,
        "ctrl_alt_end" | "security_screen" => RdpMaintenanceAction::SecurityScreen,
        _ => return Err(format!("未知远程维护动作：{action}")),
    };
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || rt.rdp_send_maintenance(session_id, act))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn rdp_set_reconnect_paused(state: State<'_, AppState>, session_id: Uuid, paused: bool) {
    state.runtime.rdp_set_reconnect_paused(session_id, paused);
}

#[tauri::command]
pub async fn rdp_reconnect_now(state: State<'_, AppState>, session_id: Uuid) -> Result<(), String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || rt.rdp_reconnect_now(session_id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn resolve_rdp_auth(
    state: State<'_, AppState>,
    prompt_id: Uuid,
    accept: bool,
    username: Option<String>,
    domain: Option<String>,
    password: Option<String>,
    save_for_server_id: Option<Uuid>,
) -> Result<(), String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || {
        rt.resolve_rdp_auth(prompt_id, accept, username, domain, password, save_for_server_id)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn rdp_reconnect_with_credentials(
    state: State<'_, AppState>,
    session_id: Uuid,
    username: String,
    domain: Option<String>,
    password: String,
    save_for_server_id: Option<Uuid>,
    is_gateway: Option<bool>,
) -> Result<(), String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || {
        rt.rdp_reconnect_with_credentials(
            session_id,
            username,
            domain,
            password,
            save_for_server_id,
            is_gateway,
        )
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn open_external_mstsc(state: State<'_, AppState>, server_id: Uuid) -> Result<(), String> {
    state.runtime.open_external_mstsc(server_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn disconnect_rdp(state: State<'_, AppState>, session_id: Uuid) -> Result<(), String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || rt.disconnect_rdp(session_id))
        .await
        .map_err(|e| e.to_string())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartSshArgs {
    pub session_id: Option<Uuid>,
    pub title: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: Option<String>,
    pub private_key_path: Option<String>,
    pub passphrase: Option<String>,
    pub cols: u32,
    pub rows: u32,
}

#[tauri::command]
pub async fn start_ssh_session(state: State<'_, AppState>, args: StartSshArgs) -> Result<Uuid, String> {
    let req = SshConnectRequest {
        session_id: args.session_id.unwrap_or_else(Uuid::new_v4),
        title: args.title,
        host: args.host,
        port: args.port,
        username: args.username,
        password: args.password,
        private_key_path: args.private_key_path,
        passphrase: args.passphrase,
        cols: args.cols,
        rows: args.rows,
    };
    Ok(state.runtime.start_ssh(req))
}

#[tauri::command]
pub fn ssh_input(
    state: State<'_, AppState>,
    session_id: Uuid,
    text: String,
    bypass_danger: Option<bool>,
) -> Result<(), String> {
    state
        .runtime
        .ssh_send_input(session_id, &text, bypass_danger.unwrap_or(false))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn ssh_resize(state: State<'_, AppState>, session_id: Uuid, cols: u32, rows: u32) -> Result<(), String> {
    state.runtime.ssh_resize(session_id, cols, rows).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn ssh_set_monitor_enabled(
    state: State<'_, AppState>,
    session_id: Uuid,
    enabled: bool,
) -> Result<(), String> {
    state
        .runtime
        .ssh_set_monitor_enabled(session_id, enabled)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn disconnect_ssh(state: State<'_, AppState>, session_id: Uuid) {
    state.runtime.disconnect_ssh(session_id);
}

#[tauri::command]
pub fn resolve_host_key(state: State<'_, AppState>, prompt_id: Uuid, accept: bool) {
    state.runtime.resolve_host_key(prompt_id, accept);
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn resolve_ssh_auth(
    state: State<'_, AppState>,
    prompt_id: Uuid,
    accept: bool,
    username: Option<String>,
    password: Option<String>,
    private_key_path: Option<String>,
    passphrase: Option<String>,
    save_for_server_id: Option<Uuid>,
) -> Result<(), String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || {
        rt.resolve_ssh_auth(
            prompt_id,
            accept,
            username,
            password,
            private_key_path,
            passphrase,
            save_for_server_id,
        )
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn ssh_reconnect_now(state: State<'_, AppState>, session_id: Uuid) -> Result<(), String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || rt.ssh_reconnect_now(session_id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn ssh_reconnect_with_credentials(
    state: State<'_, AppState>,
    session_id: Uuid,
    username: String,
    password: Option<String>,
    private_key_path: Option<String>,
    passphrase: Option<String>,
    save_for_server_id: Option<Uuid>,
) -> Result<(), String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || {
        rt.ssh_reconnect_with_credentials(
            session_id,
            username,
            password,
            private_key_path,
            passphrase,
            save_for_server_id,
        )
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_ssh_session_snapshot(
    state: State<'_, AppState>,
    session_id: Uuid,
) -> Option<SshSessionSnapshot> {
    state.runtime.get_ssh_session_snapshot(session_id)
}

#[tauri::command]
pub fn get_pending_session_prompts(state: State<'_, AppState>, session_id: Uuid) -> Vec<AppEvent> {
    state.runtime.get_pending_session_prompts(session_id)
}

// =========================================================================
// 6. SFTP 文件面板命令
// =========================================================================

#[tauri::command]
pub async fn sftp_list_dir(
    state: State<'_, AppState>,
    session_id: Uuid,
    path: String,
) -> Result<SftpDirListing, String> {
    state
        .runtime
        .sftp_list_dir(session_id, &path)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn sftp_list_local_dir(state: State<'_, AppState>, path: String) -> Result<SftpDirListing, String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || rt.sftp_list_local_dir(&path))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn sftp_mkdir(
    state: State<'_, AppState>,
    session_id: Uuid,
    path: String,
) -> Result<(), String> {
    state
        .runtime
        .sftp_mkdir(session_id, &path)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn sftp_rename(
    state: State<'_, AppState>,
    session_id: Uuid,
    old_path: String,
    new_path: String,
) -> Result<(), String> {
    state
        .runtime
        .sftp_rename(session_id, &old_path, &new_path)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn sftp_remove(
    state: State<'_, AppState>,
    session_id: Uuid,
    path: String,
    is_dir: bool,
) -> Result<(), String> {
    state
        .runtime
        .sftp_remove(session_id, &path, is_dir)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn sftp_chmod(
    state: State<'_, AppState>,
    session_id: Uuid,
    path: String,
    mode: u32,
) -> Result<(), String> {
    state
        .runtime
        .sftp_chmod(session_id, &path, mode)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn sftp_upload(
    state: State<'_, AppState>,
    session_id: Uuid,
    local_path: String,
    remote_path: String,
) -> Result<String, String> {
    state
        .runtime
        .sftp_upload(session_id, &PathBuf::from(local_path), &remote_path)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn sftp_download(
    state: State<'_, AppState>,
    session_id: Uuid,
    remote_path: String,
    local_path: String,
) -> Result<String, String> {
    state
        .runtime
        .sftp_download(session_id, &remote_path, &PathBuf::from(local_path))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn sftp_cancel_transfer(state: State<'_, AppState>, transfer_id: String) {
    state.runtime.sftp_cancel_transfer(&transfer_id);
}

// =========================================================================
// 7. Pi AI 运维 Agent 命令
// =========================================================================

#[tauri::command]
pub async fn ai_send_prompt(
    state: State<'_, AppState>,
    session_id: Uuid,
    prompt: String,
) -> Result<String, String> {
    state
        .runtime
        .ai_send_prompt(session_id, prompt)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn ai_set_safety_mode(
    state: State<'_, AppState>,
    session_id: Uuid,
    mode: SafetyMode,
) -> Result<(), String> {
    state
        .runtime
        .ai_set_safety_mode(session_id, mode)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn ai_resolve_approval(
    state: State<'_, AppState>,
    session_id: Uuid,
    approval_id: Uuid,
    approved: bool,
) -> bool {
    state.runtime.ai_resolve_approval(session_id, approval_id, approved)
}

#[tauri::command]
pub fn ai_steer(state: State<'_, AppState>, session_id: Uuid, message: String) {
    state.runtime.ai_steer(session_id, message);
}

#[tauri::command]
pub fn ai_abort(state: State<'_, AppState>, session_id: Uuid) {
    state.runtime.ai_abort(session_id);
}

#[tauri::command]
pub async fn ai_rollback(
    state: State<'_, AppState>,
    session_id: Uuid,
    rollback_id: Uuid,
) -> Result<String, String> {
    state
        .runtime
        .ai_rollback(session_id, rollback_id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn ai_clear_session(state: State<'_, AppState>, session_id: Uuid) {
    state.runtime.ai_clear_session(session_id);
}

#[tauri::command]
pub fn ai_get_snapshot(
    state: State<'_, AppState>,
    session_id: Uuid,
) -> Result<(PersistedOpsSession, Vec<FileRollbackRecord>, SafetyMode), String> {
    state
        .runtime
        .ai_get_snapshot(session_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn ai_export_markdown(
    state: State<'_, AppState>,
    session_id: Uuid,
    save_path: Option<String>,
) -> Result<String, String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let md = rt
            .ai_export_markdown(session_id)
            .map_err(|e| e.to_string())?;
        if let Some(p) = save_path {
            std::fs::write(&p, &md).map_err(|e| e.to_string())?;
        }
        Ok(md)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn ai_quick_complete(state: State<'_, AppState>, prompt: String) -> Result<String, String> {
    state
        .runtime
        .ai_quick_complete(prompt)
        .await
        .map_err(|e| e.to_string())
}

// =========================================================================
// 8. KuKu Remote (KRP) 纯主控命令（P4.5）
// =========================================================================

#[tauri::command]
pub async fn krp_scan_lan(
    state: State<'_, AppState>,
    timeout_ms: Option<u64>,
) -> Result<Vec<KrpDiscoveredPeer>, String> {
    Ok(state.runtime.krp_scan_lan(timeout_ms.unwrap_or(1500)).await)
}

#[tauri::command]
pub async fn krp_probe_relay(
    state: State<'_, AppState>,
    ws_url: String,
    access_key: Option<String>,
    pubkey_hex: Option<String>,
) -> Result<KrpRelayProbeView, String> {
    state
        .runtime
        .krp_probe_relay(&ws_url, access_key.as_deref(), pubkey_hex.as_deref())
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn krp_import_relay_share_code(
    state: State<'_, AppState>,
    code: String,
    passphrase: Option<String>,
) -> Result<Vec<Uuid>, String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || {
        rt.krp_import_relay_share_code(&code, passphrase.as_deref())
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn krp_export_relay_share_code(
    state: State<'_, AppState>,
    relay_ids: Vec<Uuid>,
    passphrase: Option<String>,
) -> Result<String, String> {
    let rt = state.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || {
        rt.krp_export_relay_share_code(&relay_ids, passphrase.as_deref())
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn krp_connect(
    state: State<'_, AppState>,
    params: KrpConnectParams,
) -> Result<KrpFrameWsEndpoint, String> {
    state
        .runtime
        .krp_connect(params)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn krp_quick_connect(
    state: State<'_, AppState>,
    req: KrpQuickConnectRequest,
) -> Result<KrpFrameWsEndpoint, String> {
    state
        .runtime
        .krp_quick_connect(req)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn krp_connect_server(
    state: State<'_, AppState>,
    server_id: Uuid,
    session_id: Option<Uuid>,
) -> Result<KrpFrameWsEndpoint, String> {
    state
        .runtime
        .krp_connect_server(server_id, session_id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn krp_issue_ticket(
    state: State<'_, AppState>,
    session_id: Uuid,
) -> Result<KrpFrameWsEndpoint, String> {
    state
        .runtime
        .krp_issue_ticket(session_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn krp_subscribe_rgba_fallback(
    state: State<'_, AppState>,
    session_id: Uuid,
) -> Result<(), String> {
    state
        .runtime
        .krp_subscribe_rgba_fallback(session_id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn krp_switch_target(
    state: State<'_, AppState>,
    session_id: Uuid,
    target_id: String,
    max_fps: Option<u32>,
) -> Result<(), String> {
    state
        .runtime
        .krp_switch_target(session_id, &target_id, max_fps.unwrap_or(60))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn krp_request_keyframe(
    state: State<'_, AppState>,
    session_id: Uuid,
) -> Result<(), String> {
    state
        .runtime
        .krp_request_keyframe(session_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn krp_set_cursor_capture(
    state: State<'_, AppState>,
    session_id: Uuid,
    capture_cursor: bool,
) -> Result<(), String> {
    state
        .runtime
        .krp_set_cursor_capture(session_id, capture_cursor)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn krp_send_pointer(
    state: State<'_, AppState>,
    session_id: Uuid,
    relative: bool,
    buttons: u8,
    x_or_dx: i32,
    y_or_dy: i32,
) -> Result<(), String> {
    state
        .runtime
        .krp_send_pointer(session_id, relative, buttons, x_or_dx, y_or_dy)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn krp_send_hid_key(
    state: State<'_, AppState>,
    session_id: Uuid,
    usb_hid_usage: u16,
    pressed: bool,
    modifiers: u8,
    lock_flags: Option<u8>,
) -> Result<(), String> {
    state
        .runtime
        .krp_send_hid_key(
            session_id,
            usb_hid_usage,
            pressed,
            modifiers,
            lock_flags.unwrap_or(0),
        )
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn krp_send_wheel(
    state: State<'_, AppState>,
    session_id: Uuid,
    line_units: bool,
    dx: f32,
    dy: f32,
) -> Result<(), String> {
    state
        .runtime
        .krp_send_wheel(session_id, line_units, dx, dy)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn krp_send_text_commit(
    state: State<'_, AppState>,
    session_id: Uuid,
    text: String,
) -> Result<(), String> {
    state
        .runtime
        .krp_send_text_commit(session_id, &text)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn krp_release_all_inputs(
    state: State<'_, AppState>,
    session_id: Uuid,
) -> Result<(), String> {
    state
        .runtime
        .krp_release_all_inputs(session_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn krp_get_input_diagnostics(
    state: State<'_, AppState>,
    session_id: Uuid,
) -> Result<KrpInputDiagnosticsView, String> {
    state
        .runtime
        .krp_get_input_diagnostics(session_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn krp_refresh_targets(
    state: State<'_, AppState>,
    session_id: Uuid,
) -> Result<Vec<KrpTargetView>, String> {
    state
        .runtime
        .krp_refresh_targets(session_id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn krp_list_display_modes(
    state: State<'_, AppState>,
    session_id: Uuid,
    target_id: Option<String>,
) -> Result<KrpDisplayModesView, String> {
    state
        .runtime
        .krp_list_display_modes(session_id, target_id.as_deref())
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn krp_set_display_resolution(
    state: State<'_, AppState>,
    session_id: Uuid,
    target_id: Option<String>,
    width: u32,
    height: u32,
    hi_dpi: Option<bool>,
    permanent: Option<bool>,
    scale_percent: Option<u32>,
) -> Result<String, String> {
    state
        .runtime
        .krp_set_display_resolution(
            session_id,
            target_id.as_deref(),
            width,
            height,
            hi_dpi,
            permanent.unwrap_or(false),
            scale_percent,
        )
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn krp_create_virtual_display(
    state: State<'_, AppState>,
    session_id: Uuid,
    width: u32,
    height: u32,
    refresh_rate: Option<u32>,
    hi_dpi: Option<bool>,
    name: Option<String>,
    scale_percent: Option<u32>,
) -> Result<Vec<KrpTargetView>, String> {
    state
        .runtime
        .krp_create_virtual_display(
            session_id,
            width,
            height,
            refresh_rate.unwrap_or(60),
            hi_dpi.unwrap_or(false),
            name,
            scale_percent,
        )
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn krp_remove_virtual_display(
    state: State<'_, AppState>,
    session_id: Uuid,
    target_id: String,
) -> Result<Vec<KrpTargetView>, String> {
    state
        .runtime
        .krp_remove_virtual_display(session_id, &target_id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn krp_set_quality(
    state: State<'_, AppState>,
    session_id: Uuid,
    preset: String,
    max_fps: Option<u32>,
    max_height_px: Option<u32>,
    yuv444: Option<bool>,
) -> Result<(), String> {
    state
        .runtime
        .krp_set_quality(session_id, &preset, max_fps, max_height_px, yuv444)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn krp_send_key_combo(
    state: State<'_, AppState>,
    session_id: Uuid,
    combo: String,
) -> Result<String, String> {
    state
        .runtime
        .krp_send_key_combo(session_id, &combo)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn krp_submit_dynamic_auth(
    state: State<'_, AppState>,
    attempt_id: Option<String>,
    host_id: Option<String>,
    code: String,
    trust_device: Option<bool>,
) -> Result<(), String> {
    state
        .runtime
        .krp_submit_dynamic_auth(attempt_id.as_deref(), host_id.as_deref(), &code, trust_device)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn krp_cancel_dynamic_auth(
    state: State<'_, AppState>,
    attempt_id: Option<String>,
    host_id: Option<String>,
) -> bool {
    state
        .runtime
        .krp_cancel_dynamic_auth(attempt_id.as_deref(), host_id.as_deref())
}

#[tauri::command]
pub async fn krp_push_local_clipboard(
    state: State<'_, AppState>,
    session_id: Uuid,
) -> Result<bool, String> {
    state
        .runtime
        .krp_push_local_clipboard(session_id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn krp_retrust_host_key(state: State<'_, AppState>, host_id: String) -> Result<(), String> {
    state
        .runtime
        .krp_retrust_host_key(&host_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_krp_known_host(state: State<'_, AppState>, host_id: String) -> Result<(), String> {
    state
        .runtime
        .delete_krp_known_host(&host_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn disconnect_krp(state: State<'_, AppState>, session_id: Uuid) {
    state.runtime.disconnect_krp(session_id);
}

#[tauri::command]
pub async fn save_canvas_png(
    state: State<'_, AppState>,
    title: String,
    png_base64: String,
) -> Result<String, String> {
    let data_dir = state.runtime.data_dir();
    tauri::async_runtime::spawn_blocking(move || {
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(png_base64.trim())
            .map_err(|e| format!("PNG Base64 解码失败：{e}"))?;
        let safe_title: String = title
            .chars()
            .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .take(40)
            .collect();
        let shots_dir = data_dir
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("screenshots");
        std::fs::create_dir_all(&shots_dir).map_err(|e| e.to_string())?;
        let out = shots_dir.join(format!(
            "{safe_title}-{}.png",
            chrono::Utc::now().format("%Y%m%d-%H%M%S")
        ));
        std::fs::write(&out, bytes).map_err(|e| e.to_string())?;
        Ok(out.to_string_lossy().into_owned())
    })
    .await
    .map_err(|e| e.to_string())?
}

// =========================================================================
// 9. 原生剪贴板（红线 #17）
// =========================================================================

#[tauri::command]
pub fn read_clipboard(state: State<'_, AppState>) -> Result<String, String> {
    state.runtime.read_clipboard_text().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn write_clipboard(state: State<'_, AppState>, text: String) -> Result<(), String> {
    state
        .runtime
        .write_clipboard_text(text)
        .map_err(|e| e.to_string())
}

// =========================================================================
// 10. 内嵌 Web 远程工作台服务控制
// =========================================================================

#[tauri::command]
pub fn web_server_status(state: State<'_, AppState>) -> deskhub_web::WebServerStatus {
    state.web_server.status()
}

#[tauri::command]
pub async fn web_server_start(
    state: State<'_, AppState>,
) -> Result<deskhub_web::WebServerStatus, String> {
    state.web_server.start().await
}

#[tauri::command]
pub async fn web_server_stop(
    state: State<'_, AppState>,
) -> Result<deskhub_web::WebServerStatus, String> {
    Ok(state.web_server.stop().await)
}

#[tauri::command]
pub fn web_server_set_password(
    state: State<'_, AppState>,
    password: String,
    kick_existing: Option<bool>,
) -> Result<deskhub_web::WebServerStatus, String> {
    state
        .web_server
        .set_password(&password, kick_existing.unwrap_or(true))
}

#[tauri::command]
pub fn web_server_save_config(
    state: State<'_, AppState>,
    config: deskhub_web::WebServerConfigPatch,
) -> Result<deskhub_web::WebServerStatus, String> {
    state.web_server.save_config(config)
}

#[tauri::command]
pub fn web_server_kick_sessions(state: State<'_, AppState>) -> usize {
    state.web_server.kick_all_sessions()
}

#[tauri::command]
pub async fn get_rdp_stream_endpoint(
    state: State<'_, AppState>,
) -> Result<Option<deskhub_web::rdp_local_ws::RdpStreamEndpoint>, String> {
    if let Some(ep) = state.rdp_local_ws.endpoint() {
        return Ok(Some(ep));
    }
    state.rdp_local_ws.start().await.map(Some)
}
