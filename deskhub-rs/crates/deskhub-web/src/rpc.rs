//! 完整 Web RPC 分发器（`POST /api/rpc/{cmd}`）及浏览器 SFTP / 截图文件流端点。
//! - 100% 对齐桌面端 Tauri 命令契约（camelCase 入参 / JSON 返回），实现零前端业务代码重复；
//! - 自动把 KRP `wsUrl` 改写为同源代理 `/api/krp/frame-ws`，支持局域网 HTTP 与公网 HTTPS `wss://` 零混合内容穿透。

use std::path::PathBuf;
use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::{Multipart, Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use deskhub_ai::SafetyMode;
use deskhub_domain::{GatewayProfile, ServerSettings, SmartGroup};
use deskhub_import_export::DuplicatePolicy;
use deskhub_krp::{KrpConnectParams, KrpFrameWsEndpoint};
use deskhub_rdp::{RdpConnectConfig, RdpMaintenanceAction};
use deskhub_runtime::{
    KrpQuickConnectRequest, UpsertCredentialRequest, UpsertGroupRequest, UpsertRelayRequest,
    UpsertServerRequest,
};
use deskhub_ssh::{QuickCommand, SshConnectRequest};
use deskhub_storage::AiSettings;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{WebAppState, WebServerConfigPatch, extract_request_token};

fn arg_req<T: DeserializeOwned>(args: &Value, key: &str) -> Result<T, String> {
    let val = args
        .get(key)
        .cloned()
        .ok_or_else(|| format!("缺少必需参数：{key}"))?;
    serde_json::from_value(val).map_err(|e| format!("参数 {key} 格式错误：{e}"))
}

fn arg_opt<T: DeserializeOwned>(args: &Value, key: &str) -> Result<Option<T>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => serde_json::from_value(v.clone())
            .map(Some)
            .map_err(|e| format!("参数 {key} 格式错误：{e}")),
    }
}

fn ok_json<T: serde::Serialize>(v: T) -> Result<Value, String> {
    serde_json::to_value(v).map_err(|e| e.to_string())
}

fn rewrite_krp_endpoint_for_web(mut ep: KrpFrameWsEndpoint) -> KrpFrameWsEndpoint {
    ep.ws_url = "/api/krp/frame-ws".to_string();
    ep
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartRdpArgs {
    session_id: Option<Uuid>,
    title: String,
    host: String,
    port: u16,
    username: Option<String>,
    domain: Option<String>,
    password: Option<String>,
    width: u32,
    height: u32,
    gateway_hostname: Option<String>,
    gateway_port: Option<u16>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartSshArgs {
    session_id: Option<Uuid>,
    title: String,
    host: String,
    port: u16,
    username: String,
    password: Option<String>,
    private_key_path: Option<String>,
    passphrase: Option<String>,
    cols: u32,
    rows: u32,
}

pub async fn handle_rpc(
    State(state): State<Arc<WebAppState>>,
    AxumPath(cmd): AxumPath<String>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    // 1. CSRF 防护：强制要求自定义非简单请求头
    if headers
        .get("x-deskhub-rpc")
        .and_then(|v| v.to_str().ok())
        != Some("1")
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "缺少 X-DeskHub-Rpc 安全头，已拒绝请求" })),
        )
            .into_response();
    }

    // 2. 会话鉴权
    let Some(token) = extract_request_token(&headers, None) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "未登录或会话已失效，请重新登录" })),
        )
            .into_response();
    };
    if !state.auth.validate_session(&token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "会话已过期或已被管理员踢出，请重新登录" })),
        )
            .into_response();
    }

    let args = body.map(|Json(v)| v).unwrap_or_else(|| json!({}));
    match dispatch_rpc_command(&state, &cmd, &args).await {
        Ok(val) => (StatusCode::OK, Json(val)).into_response(),
        Err(msg) => (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response(),
    }
}

pub async fn dispatch_rpc_command(
    state: &Arc<WebAppState>,
    cmd: &str,
    args: &Value,
) -> Result<Value, String> {
    let rt = &state.runtime;

    match cmd {
        // =====================================================================
        // 1. Runtime & Web 工作台控制
        // =====================================================================
        "get_runtime_info" => ok_json(rt.info()),
        "take_pending_launch_intent" => Ok(Value::Null),
        "get_rdp_stream_endpoint" => Ok(Value::Null),
        "web_server_status" => ok_json(state.manager_status()),
        "web_server_start" => ok_json(state.manager_status()),
        "web_server_stop" => Err(
            "当前正通过浏览器访问 Web 工作台；为避免断开自身连接，请在桌面端设置页或服务端控制台停止服务。"
                .into(),
        ),
        "web_server_set_password" => {
            let pwd: String = arg_req(args, "password")?;
            let kick: bool = arg_opt(args, "kickExisting")?.unwrap_or(true);
            state.set_password_from_rpc(&pwd, kick)?;
            ok_json(state.manager_status())
        }
        "web_server_kick_sessions" => {
            let kicked = state.auth.revoke_all_sessions();
            ok_json(kicked)
        }
        "web_server_save_config" => {
            let patch: WebServerConfigPatch = arg_req(args, "config")?;
            state.save_config_from_rpc(patch)?;
            ok_json(state.manager_status())
        }

        // =====================================================================
        // 2. Vault 主密码安全管理
        // =====================================================================
        "vault_status" => ok_json(rt.vault_status()),
        "unlock_vault" => {
            let pwd: String = arg_req(args, "masterPassword")?;
            let r = rt.clone();
            let res = tokio::task::spawn_blocking(move || r.unlock_vault(&pwd))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            ok_json(res)
        }
        "unlock_vault_with_recovery" => {
            let key: String = arg_req(args, "recoveryKey")?;
            let r = rt.clone();
            let res = tokio::task::spawn_blocking(move || r.unlock_vault_with_recovery(&key))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            ok_json(res)
        }
        "lock_vault" => ok_json(rt.lock_vault().map_err(|e| e.to_string())?),
        "enable_master_password" => {
            let pwd: String = arg_req(args, "masterPassword")?;
            let r = rt.clone();
            let res = tokio::task::spawn_blocking(move || r.enable_master_password(&pwd))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            ok_json(res)
        }
        "change_master_password" => {
            let old_p: String = arg_req(args, "oldPassword")?;
            let new_p: String = arg_req(args, "newPassword")?;
            let r = rt.clone();
            let res = tokio::task::spawn_blocking(move || r.change_master_password(&old_p, &new_p))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            ok_json(res)
        }
        "disable_master_password" => {
            let cur: String = arg_req(args, "currentPassword")?;
            let r = rt.clone();
            tokio::task::spawn_blocking(move || r.disable_master_password(&cur))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "reset_dpapi_vault" => {
            let r = rt.clone();
            tokio::task::spawn_blocking(move || r.reset_dpapi_vault())
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }

        // =====================================================================
        // 3. 资产目录 CRUD、在线探测、凭据继承链
        // =====================================================================
        "get_catalog_snapshot" => ok_json(rt.get_catalog_snapshot().map_err(|e| e.to_string())?),
        "upsert_group" => {
            let req: UpsertGroupRequest = arg_req(args, "req")?;
            ok_json(rt.upsert_group(req).map_err(|e| e.to_string())?)
        }
        "delete_group" => {
            let id: Uuid = arg_req(args, "groupId")?;
            rt.delete_group(id).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "upsert_server" => {
            let req: UpsertServerRequest = arg_req(args, "req")?;
            ok_json(rt.upsert_server(req).map_err(|e| e.to_string())?)
        }
        "batch_add_servers" => {
            let items: Vec<UpsertServerRequest> = arg_req(args, "items")?;
            ok_json(rt.batch_add_servers(items).map_err(|e| e.to_string())?)
        }
        "delete_server" => {
            let id: Uuid = arg_req(args, "serverId")?;
            rt.delete_server(id).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "set_favorite" => {
            let id: Uuid = arg_req(args, "serverId")?;
            let fav: bool = arg_req(args, "favorite")?;
            rt.set_favorite(id, fav).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "upsert_credential" => {
            let req: UpsertCredentialRequest = arg_req(args, "req")?;
            ok_json(rt.upsert_credential(req).map_err(|e| e.to_string())?)
        }
        "delete_credential" => {
            let id: Uuid = arg_req(args, "credentialId")?;
            rt.delete_credential(id).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "upsert_gateway" => {
            let gw: GatewayProfile = arg_req(args, "gateway")?;
            ok_json(rt.upsert_gateway(gw).map_err(|e| e.to_string())?)
        }
        "delete_gateway" => {
            let id: Uuid = arg_req(args, "gatewayId")?;
            rt.delete_gateway(id).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "upsert_smart_group" => {
            let sg: SmartGroup = arg_req(args, "smartGroup")?;
            ok_json(rt.upsert_smart_group(sg).map_err(|e| e.to_string())?)
        }
        "delete_smart_group" => {
            let id: Uuid = arg_req(args, "smartGroupId")?;
            rt.delete_smart_group(id).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "delete_known_host" => {
            let host: String = arg_req(args, "host")?;
            let port: u16 = arg_req(args, "port")?;
            rt.delete_known_host(&host, port).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "upsert_self_hosted_relay" => {
            let req: UpsertRelayRequest = arg_req(args, "req")?;
            ok_json(rt.upsert_self_hosted_relay(req).map_err(|e| e.to_string())?)
        }
        "delete_self_hosted_relay" => {
            let id: Uuid = arg_req(args, "relayId")?;
            rt.delete_self_hosted_relay(id).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "resolve_server_credential" => {
            let id: Uuid = arg_req(args, "serverId")?;
            ok_json(rt.resolve_server_credential(id).map_err(|e| e.to_string())?)
        }
        "probe_server_port" => {
            let host: String = arg_req(args, "host")?;
            let port: u16 = arg_req(args, "port")?;
            ok_json(rt.probe_server_port(&host, port).await)
        }

        // =====================================================================
        // 4. 设置、AI 设置、快捷命令、审计日志、导入导出
        // =====================================================================
        "get_all_app_settings" => ok_json(rt.get_all_app_settings().map_err(|e| e.to_string())?),
        "set_app_setting" => {
            let key: String = arg_req(args, "key")?;
            let val: String = arg_req(args, "value")?;
            if key.eq_ignore_ascii_case("web.passwordHash") {
                return Err("请使用专用密码修改接口更新 Web 访问密码。".into());
            }
            rt.set_app_setting(&key, &val).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "get_ui_state" => {
            let key: String = arg_req(args, "key")?;
            ok_json(rt.get_ui_state(&key).map_err(|e| e.to_string())?)
        }
        "set_ui_state" => {
            let key: String = arg_req(args, "key")?;
            let val: String = arg_req(args, "value")?;
            rt.set_ui_state(&key, &val).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "get_ai_settings" => ok_json(rt.get_ai_settings().map_err(|e| e.to_string())?),
        "save_ai_settings" => {
            let settings: AiSettings = arg_req(args, "settings")?;
            rt.save_ai_settings(&settings).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "list_ai_models" => {
            let base_url: String = arg_req(args, "baseUrl")?;
            let api_key: String = arg_req(args, "apiKey")?;
            ok_json(
                rt.list_ai_models(&base_url, &api_key)
                    .await
                    .map_err(|e| e.to_string())?,
            )
        }
        "test_ai_connection" => {
            let settings: AiSettings = arg_req(args, "settings")?;
            ok_json(rt.test_ai_connection(&settings).await.map_err(|e| e.to_string())?)
        }
        "list_quick_commands" => {
            let sid: Option<Uuid> = arg_opt(args, "serverId")?;
            ok_json(rt.list_quick_commands(sid).map_err(|e| e.to_string())?)
        }
        "save_quick_commands" => {
            let cmds: Vec<QuickCommand> = arg_req(args, "commands")?;
            rt.save_quick_commands(&cmds).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "upsert_quick_command" => {
            let cmd: QuickCommand = arg_req(args, "command")?;
            ok_json(rt.upsert_quick_command(cmd).map_err(|e| e.to_string())?)
        }
        "delete_quick_command" => {
            let id: String = arg_req(args, "id")?;
            let sid: Option<Uuid> = arg_opt(args, "serverId")?;
            ok_json(rt.delete_quick_command(&id, sid).map_err(|e| e.to_string())?)
        }
        "validate_danger_regex" => {
            let pattern: String = arg_req(args, "pattern")?;
            rt.validate_danger_regex(&pattern)
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "list_audit_events" => {
            let limit: usize = arg_opt(args, "limit")?.unwrap_or(100);
            ok_json(rt.list_audit_events(limit).map_err(|e| e.to_string())?)
        }
        "list_builtin_danger_rules" => ok_json(rt.list_builtin_danger_rules()),
        "import_rdg_file" => {
            let path: String = arg_req(args, "path")?;
            let parent: Option<Uuid> = arg_opt(args, "targetParentGroupId")?;
            let r = rt.clone();
            let res = tokio::task::spawn_blocking(move || r.import_rdg_file(&PathBuf::from(path), parent))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            ok_json(res)
        }
        "export_servers_file" => {
            let path: String = arg_req(args, "path")?;
            let format: String = arg_req(args, "format")?;
            let r = rt.clone();
            tokio::task::spawn_blocking(move || -> Result<(), String> {
                let content = if format.eq_ignore_ascii_case("csv") {
                    r.export_servers_csv_text().map_err(|e| e.to_string())?
                } else {
                    r.export_servers_json_text().map_err(|e| e.to_string())?
                };
                std::fs::write(path, content).map_err(|e| e.to_string())
            })
            .await
            .map_err(|e| e.to_string())??;
            Ok(Value::Null)
        }
        "preview_servers_import_file" => {
            let path: String = arg_req(args, "path")?;
            let r = rt.clone();
            let res = tokio::task::spawn_blocking(move || {
                let is_csv = path.to_ascii_lowercase().ends_with(".csv");
                let raw = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
                r.preview_servers_import_text(&raw, is_csv)
                    .map_err(|e| e.to_string())
            })
            .await
            .map_err(|e| e.to_string())??;
            ok_json(res)
        }
        "import_servers_list_file" => {
            let path: String = arg_req(args, "path")?;
            let policy: DuplicatePolicy = arg_req(args, "policy")?;
            let r = rt.clone();
            let res = tokio::task::spawn_blocking(move || {
                let is_csv = path.to_ascii_lowercase().ends_with(".csv");
                let raw = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
                if is_csv {
                    r.import_servers_csv_text(&raw, policy)
                        .map_err(|e| e.to_string())
                } else {
                    r.import_servers_json_text(&raw, policy)
                        .map_err(|e| e.to_string())
                }
            })
            .await
            .map_err(|e| e.to_string())??;
            ok_json(res)
        }
        "import_servers_json_file" => {
            let path: String = arg_req(args, "path")?;
            let policy: DuplicatePolicy = arg_req(args, "policy")?;
            let r = rt.clone();
            let res = tokio::task::spawn_blocking(move || {
                let raw = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
                r.import_servers_json_text(&raw, policy)
                    .map_err(|e| e.to_string())
            })
            .await
            .map_err(|e| e.to_string())??;
            ok_json(res)
        }
        "export_server_rdp_file" => {
            let id: Uuid = arg_req(args, "serverId")?;
            let path: String = arg_req(args, "path")?;
            let r = rt.clone();
            tokio::task::spawn_blocking(move || r.export_server_rdp_file(id, &PathBuf::from(path)))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "export_preferences_file" => {
            let path: String = arg_req(args, "path")?;
            let r = rt.clone();
            let n = tokio::task::spawn_blocking(move || r.export_preferences_file(&PathBuf::from(path)))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            ok_json(n)
        }
        "import_preferences_file" => {
            let path: String = arg_req(args, "path")?;
            let r = rt.clone();
            let res = tokio::task::spawn_blocking(move || r.import_preferences_file(&PathBuf::from(path)))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            ok_json(res)
        }
        "export_migration_package" => {
            let path: String = arg_req(args, "path")?;
            let r = rt.clone();
            let res = tokio::task::spawn_blocking(move || r.export_migration_package(&PathBuf::from(path)))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            ok_json(res)
        }
        "import_migration_package" => {
            let path: String = arg_req(args, "path")?;
            let mp: Option<String> = arg_opt(args, "masterPassword")?;
            let r = rt.clone();
            let res = tokio::task::spawn_blocking(move || {
                r.import_migration_package(&PathBuf::from(path), mp)
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
            ok_json(res)
        }

        // =====================================================================
        // 5. 统一连接与 RDP 会话
        // =====================================================================
        "connect_server" => {
            let server_id: Uuid = arg_req(args, "serverId")?;
            let w: u32 = arg_opt(args, "width")?.unwrap_or(1280);
            let h: u32 = arg_opt(args, "height")?.unwrap_or(720);
            let c: u32 = arg_opt(args, "cols")?.unwrap_or(100);
            let rows: u32 = arg_opt(args, "rows")?.unwrap_or(30);
            let r = rt.clone();
            let desc = tokio::task::spawn_blocking(move || r.connect_server(server_id, w, h, c, rows))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            ok_json(desc)
        }
        "batch_connect_servers" => {
            let ids: Vec<Uuid> = arg_req(args, "serverIds")?;
            let conc: usize = arg_opt(args, "concurrency")?.unwrap_or(5);
            let w: u32 = arg_opt(args, "width")?.unwrap_or(1280);
            let h: u32 = arg_opt(args, "height")?.unwrap_or(720);
            ok_json(rt.batch_connect_servers(ids, conc, w, h).await)
        }
        "start_rdp_session" => {
            let a: StartRdpArgs = arg_req(args, "args")?;
            let cfg = RdpConnectConfig {
                session_id: a.session_id.unwrap_or_else(Uuid::new_v4),
                title: a.title,
                host: a.host,
                port: a.port,
                username: a.username,
                domain: a.domain,
                password: a.password,
                width: a.width,
                height: a.height,
                settings: ServerSettings::default(),
                gateway_hostname: a.gateway_hostname,
                gateway_port: a.gateway_port.unwrap_or(443),
                gateway_username: None,
                gateway_domain: None,
                gateway_password: None,
                ignore_certificate: true,
            };
            ok_json(rt.start_rdp(cfg).map_err(|e| e.to_string())?)
        }
        "rdp_mouse" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let flags: u16 = arg_req(args, "flags")?;
            let x: u16 = arg_req(args, "x")?;
            let y: u16 = arg_req(args, "y")?;
            rt.rdp_mouse(sid, flags, x, y).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "rdp_key" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let flags: u16 = arg_req(args, "flags")?;
            let scancode: u16 = arg_req(args, "scancode")?;
            rt.rdp_key(sid, flags, scancode).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "rdp_unicode" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let flags: u16 = arg_req(args, "flags")?;
            let codepoint: u16 = arg_req(args, "codepoint")?;
            rt.rdp_unicode(sid, flags, codepoint)
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "rdp_resize" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let w: u32 = arg_req(args, "width")?;
            let h: u32 = arg_req(args, "height")?;
            let scale: u32 = arg_req(args, "desktopScale")?;
            let r = rt.clone();
            tokio::task::spawn_blocking(move || r.rdp_resize(sid, w, h, scale))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "rdp_request_full_frame" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let r = rt.clone();
            tokio::task::spawn_blocking(move || r.rdp_request_full_frame(sid))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "rdp_sync_local_clipboard" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            if let Some(text) = arg_opt::<String>(args, "text")? {
                rt.rdp_push_clipboard_text(sid, &text)
                    .map_err(|e| e.to_string())?;
                return ok_json("text");
            }
            let only_changed = arg_opt::<bool>(args, "onlyIfChanged")?.unwrap_or(false);
            let r = rt.clone();
            let kind = tokio::task::spawn_blocking(move || r.rdp_sync_local_clipboard(sid, only_changed))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            ok_json(kind)
        }
        "rdp_save_screenshot" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let r = rt.clone();
            let path = tokio::task::spawn_blocking(move || {
                r.rdp_save_screenshot(sid)
                    .map(|p| p.to_string_lossy().into_owned())
                    .map_err(|e| e.to_string())
            })
            .await
            .map_err(|e| e.to_string())??;
            ok_json(path)
        }
        "rdp_send_maintenance" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let action: String = arg_req(args, "action")?;
            let act = match action.trim().to_ascii_lowercase().as_str() {
                "rdpclip" | "repair_clipboard" => RdpMaintenanceAction::RepairClipboard,
                "explorer" | "restart_explorer" => RdpMaintenanceAction::RestartExplorer,
                "taskmgr" | "task_manager" => RdpMaintenanceAction::TaskManager,
                "ctrl_alt_end" | "security_screen" => RdpMaintenanceAction::SecurityScreen,
                _ => return Err(format!("未知远程维护动作：{action}")),
            };
            let r = rt.clone();
            tokio::task::spawn_blocking(move || r.rdp_send_maintenance(sid, act))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "rdp_set_reconnect_paused" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let paused: bool = arg_req(args, "paused")?;
            rt.rdp_set_reconnect_paused(sid, paused);
            Ok(Value::Null)
        }
        "rdp_reconnect_now" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let r = rt.clone();
            tokio::task::spawn_blocking(move || r.rdp_reconnect_now(sid))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "resolve_rdp_auth" => {
            let pid: Uuid = arg_req(args, "promptId")?;
            let accept: bool = arg_req(args, "accept")?;
            let user: Option<String> = arg_opt(args, "username")?;
            let dom: Option<String> = arg_opt(args, "domain")?;
            let pwd: Option<String> = arg_opt(args, "password")?;
            let save_id: Option<Uuid> = arg_opt(args, "saveForServerId")?;
            let r = rt.clone();
            tokio::task::spawn_blocking(move || {
                r.resolve_rdp_auth(pid, accept, user, dom, pwd, save_id)
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "rdp_reconnect_with_credentials" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let user: String = arg_req(args, "username")?;
            let dom: Option<String> = arg_opt(args, "domain")?;
            let pwd: String = arg_req(args, "password")?;
            let save_id: Option<Uuid> = arg_opt(args, "saveForServerId")?;
            let is_gw: Option<bool> = arg_opt(args, "isGateway")?;
            let r = rt.clone();
            tokio::task::spawn_blocking(move || {
                r.rdp_reconnect_with_credentials(sid, user, dom, pwd, save_id, is_gw)
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "disconnect_rdp" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let r = rt.clone();
            tokio::task::spawn_blocking(move || r.disconnect_rdp(sid))
                .await
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }

        // =====================================================================
        // 6. SSH 与 SFTP
        // =====================================================================
        "start_ssh_session" => {
            let a: StartSshArgs = arg_req(args, "args")?;
            let req = SshConnectRequest {
                session_id: a.session_id.unwrap_or_else(Uuid::new_v4),
                title: a.title,
                host: a.host,
                port: a.port,
                username: a.username,
                password: a.password,
                private_key_path: a.private_key_path,
                passphrase: a.passphrase,
                cols: a.cols,
                rows: a.rows,
            };
            ok_json(rt.start_ssh(req))
        }
        "ssh_input" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let text: String = arg_req(args, "text")?;
            let bypass: bool = arg_opt(args, "bypassDanger")?.unwrap_or(false);
            rt.ssh_send_input(sid, &text, bypass)
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "ssh_resize" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let cols: u32 = arg_req(args, "cols")?;
            let rows: u32 = arg_req(args, "rows")?;
            rt.ssh_resize(sid, cols, rows).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "ssh_set_monitor_enabled" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let enabled: bool = arg_req(args, "enabled")?;
            rt.ssh_set_monitor_enabled(sid, enabled)
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "disconnect_ssh" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            rt.disconnect_ssh(sid);
            Ok(Value::Null)
        }
        "resolve_host_key" => {
            let pid: Uuid = arg_req(args, "promptId")?;
            let accept: bool = arg_req(args, "accept")?;
            rt.resolve_host_key(pid, accept);
            Ok(Value::Null)
        }
        "resolve_ssh_auth" => {
            let pid: Uuid = arg_req(args, "promptId")?;
            let accept: bool = arg_req(args, "accept")?;
            let user: Option<String> = arg_opt(args, "username")?;
            let pwd: Option<String> = arg_opt(args, "password")?;
            let pk: Option<String> = arg_opt(args, "privateKeyPath")?;
            let pass: Option<String> = arg_opt(args, "passphrase")?;
            let save_id: Option<Uuid> = arg_opt(args, "saveForServerId")?;
            let r = rt.clone();
            tokio::task::spawn_blocking(move || {
                r.resolve_ssh_auth(pid, accept, user, pwd, pk, pass, save_id)
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "ssh_reconnect_now" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let r = rt.clone();
            tokio::task::spawn_blocking(move || r.ssh_reconnect_now(sid))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "ssh_reconnect_with_credentials" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let user: String = arg_req(args, "username")?;
            let pwd: Option<String> = arg_opt(args, "password")?;
            let pk: Option<String> = arg_opt(args, "privateKeyPath")?;
            let pass: Option<String> = arg_opt(args, "passphrase")?;
            let save_id: Option<Uuid> = arg_opt(args, "saveForServerId")?;
            let r = rt.clone();
            tokio::task::spawn_blocking(move || {
                r.ssh_reconnect_with_credentials(sid, user, pwd, pk, pass, save_id)
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "get_ssh_session_snapshot" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            ok_json(rt.get_ssh_session_snapshot(sid))
        }
        "get_pending_session_prompts" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            ok_json(rt.get_pending_session_prompts(sid))
        }
        "sftp_list_dir" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let path: String = arg_req(args, "path")?;
            ok_json(rt.sftp_list_dir(sid, &path).await.map_err(|e| e.to_string())?)
        }
        "sftp_list_local_dir" => {
            let path: String = arg_req(args, "path")?;
            let r = rt.clone();
            let res = tokio::task::spawn_blocking(move || r.sftp_list_local_dir(&path))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            ok_json(res)
        }
        "sftp_mkdir" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let path: String = arg_req(args, "path")?;
            rt.sftp_mkdir(sid, &path).await.map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "sftp_rename" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let old_p: String = arg_req(args, "oldPath")?;
            let new_p: String = arg_req(args, "newPath")?;
            rt.sftp_rename(sid, &old_p, &new_p)
                .await
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "sftp_remove" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let path: String = arg_req(args, "path")?;
            let is_dir: bool = arg_req(args, "isDir")?;
            rt.sftp_remove(sid, &path, is_dir)
                .await
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "sftp_chmod" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let path: String = arg_req(args, "path")?;
            let mode: u32 = arg_req(args, "mode")?;
            rt.sftp_chmod(sid, &path, mode)
                .await
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "sftp_upload" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let lp: String = arg_req(args, "localPath")?;
            let rp: String = arg_req(args, "remotePath")?;
            ok_json(
                rt.sftp_upload(sid, &PathBuf::from(lp), &rp)
                    .await
                    .map_err(|e| e.to_string())?,
            )
        }
        "sftp_download" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let rp: String = arg_req(args, "remotePath")?;
            let lp: String = arg_req(args, "localPath")?;
            ok_json(
                rt.sftp_download(sid, &rp, &PathBuf::from(lp))
                    .await
                    .map_err(|e| e.to_string())?,
            )
        }
        "sftp_cancel_transfer" => {
            let tid: String = arg_req(args, "transferId")?;
            rt.sftp_cancel_transfer(&tid);
            Ok(Value::Null)
        }

        // =====================================================================
        // 7. Pi AI 运维 Agent
        // =====================================================================
        "ai_send_prompt" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let prompt: String = arg_req(args, "prompt")?;
            ok_json(rt.ai_send_prompt(sid, prompt).await.map_err(|e| e.to_string())?)
        }
        "ai_set_safety_mode" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let mode: SafetyMode = arg_req(args, "mode")?;
            rt.ai_set_safety_mode(sid, mode)
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "ai_resolve_approval" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let aid: Uuid = arg_req(args, "approvalId")?;
            let approved: bool = arg_req(args, "approved")?;
            ok_json(rt.ai_resolve_approval(sid, aid, approved))
        }
        "ai_steer" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let msg: String = arg_req(args, "message")?;
            rt.ai_steer(sid, msg);
            Ok(Value::Null)
        }
        "ai_abort" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            rt.ai_abort(sid);
            Ok(Value::Null)
        }
        "ai_rollback" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let rid: Uuid = arg_req(args, "rollbackId")?;
            ok_json(rt.ai_rollback(sid, rid).await.map_err(|e| e.to_string())?)
        }
        "ai_clear_session" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            rt.ai_clear_session(sid);
            Ok(Value::Null)
        }
        "ai_get_snapshot" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            ok_json(rt.ai_get_snapshot(sid).map_err(|e| e.to_string())?)
        }
        "ai_export_markdown" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            ok_json(rt.ai_export_markdown(sid).map_err(|e| e.to_string())?)
        }
        "ai_quick_complete" => {
            let prompt: String = arg_req(args, "prompt")?;
            ok_json(rt.ai_quick_complete(prompt).await.map_err(|e| e.to_string())?)
        }

        // =====================================================================
        // 8. KuKu Remote (KRP) — 自动改写 wsUrl 为同源 /api/krp/frame-ws
        // =====================================================================
        "krp_scan_lan" => {
            let ms: u64 = arg_opt(args, "timeoutMs")?.unwrap_or(1500);
            ok_json(rt.krp_scan_lan(ms).await)
        }
        "krp_probe_relay" => {
            let ws_url: String = arg_req(args, "wsUrl")?;
            let key: Option<String> = arg_opt(args, "accessKey")?;
            let pk: Option<String> = arg_opt(args, "pubkeyHex")?;
            ok_json(
                rt.krp_probe_relay(&ws_url, key.as_deref(), pk.as_deref())
                    .await
                    .map_err(|e| e.to_string())?,
            )
        }
        "krp_import_relay_share_code" => {
            let code: String = arg_req(args, "code")?;
            let pass: Option<String> = arg_opt(args, "passphrase")?;
            let r = rt.clone();
            let res = tokio::task::spawn_blocking(move || {
                r.krp_import_relay_share_code(&code, pass.as_deref())
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
            ok_json(res)
        }
        "krp_export_relay_share_code" => {
            let ids: Vec<Uuid> = arg_req(args, "relayIds")?;
            let pass: Option<String> = arg_opt(args, "passphrase")?;
            let r = rt.clone();
            let res = tokio::task::spawn_blocking(move || {
                r.krp_export_relay_share_code(&ids, pass.as_deref())
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
            ok_json(res)
        }
        "krp_connect" => {
            let params: KrpConnectParams = arg_req(args, "params")?;
            let ep = rt.krp_connect(params).await.map_err(|e| e.to_string())?;
            ok_json(rewrite_krp_endpoint_for_web(ep))
        }
        "krp_quick_connect" => {
            let req: KrpQuickConnectRequest = arg_req(args, "req")?;
            let ep = rt.krp_quick_connect(req).await.map_err(|e| e.to_string())?;
            ok_json(rewrite_krp_endpoint_for_web(ep))
        }
        "krp_connect_server" => {
            let server_id: Uuid = arg_req(args, "serverId")?;
            let session_id: Option<Uuid> = arg_opt(args, "sessionId")?;
            let ep = rt
                .krp_connect_server(server_id, session_id)
                .await
                .map_err(|e| e.to_string())?;
            ok_json(rewrite_krp_endpoint_for_web(ep))
        }
        "krp_issue_ticket" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let ep = rt.krp_issue_ticket(sid).map_err(|e| e.to_string())?;
            ok_json(rewrite_krp_endpoint_for_web(ep))
        }
        "krp_subscribe_rgba_fallback" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            rt.krp_subscribe_rgba_fallback(sid)
                .await
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "krp_switch_target" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let tid: String = arg_req(args, "targetId")?;
            let fps: u32 = arg_opt(args, "maxFps")?.unwrap_or(60);
            rt.krp_switch_target(sid, &tid, fps)
                .await
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "krp_request_keyframe" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            rt.krp_request_keyframe(sid).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "krp_set_cursor_capture" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let cap: bool = arg_req(args, "captureCursor")?;
            rt.krp_set_cursor_capture(sid, cap)
                .await
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "krp_send_pointer" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let rel: bool = arg_req(args, "relative")?;
            let btn: u8 = arg_req(args, "buttons")?;
            let x: i32 = arg_req(args, "xOrDx")?;
            let y: i32 = arg_req(args, "yOrDy")?;
            rt.krp_send_pointer(sid, rel, btn, x, y)
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "krp_send_hid_key" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let usage: u16 = arg_req(args, "usbHidUsage")?;
            let pressed: bool = arg_req(args, "pressed")?;
            let mods: u8 = arg_req(args, "modifiers")?;
            let locks: u8 = arg_opt(args, "lockFlags")?.unwrap_or(0);
            rt.krp_send_hid_key(sid, usage, pressed, mods, locks)
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "krp_send_wheel" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let line_units: bool = arg_req(args, "lineUnits")?;
            let dx: f32 = arg_req(args, "dx")?;
            let dy: f32 = arg_req(args, "dy")?;
            rt.krp_send_wheel(sid, line_units, dx, dy)
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "krp_send_text_commit" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let text: String = arg_req(args, "text")?;
            rt.krp_send_text_commit(sid, &text)
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "krp_release_all_inputs" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            rt.krp_release_all_inputs(sid).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "krp_get_input_diagnostics" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            ok_json(rt.krp_get_input_diagnostics(sid).map_err(|e| e.to_string())?)
        }
        "krp_refresh_targets" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            ok_json(rt.krp_refresh_targets(sid).await.map_err(|e| e.to_string())?)
        }
        "krp_list_display_modes" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let tid: Option<String> = arg_opt(args, "targetId")?;
            ok_json(
                rt.krp_list_display_modes(sid, tid.as_deref())
                    .await
                    .map_err(|e| e.to_string())?,
            )
        }
        "krp_set_display_resolution" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let tid: Option<String> = arg_opt(args, "targetId")?;
            let w: u32 = arg_req(args, "width")?;
            let h: u32 = arg_req(args, "height")?;
            let hi_dpi: Option<bool> = arg_opt(args, "hiDpi")?;
            let perm: bool = arg_opt(args, "permanent")?.unwrap_or(false);
            let scale: Option<u32> = arg_opt(args, "scalePercent")?;
            ok_json(
                rt.krp_set_display_resolution(sid, tid.as_deref(), w, h, hi_dpi, perm, scale)
                    .await
                    .map_err(|e| e.to_string())?,
            )
        }
        "krp_create_virtual_display" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let w: u32 = arg_req(args, "width")?;
            let h: u32 = arg_req(args, "height")?;
            let hz: u32 = arg_opt(args, "refreshRate")?.unwrap_or(60);
            let hi_dpi: bool = arg_opt(args, "hiDpi")?.unwrap_or(false);
            let name: Option<String> = arg_opt(args, "name")?;
            let scale: Option<u32> = arg_opt(args, "scalePercent")?;
            ok_json(
                rt.krp_create_virtual_display(sid, w, h, hz, hi_dpi, name, scale)
                    .await
                    .map_err(|e| e.to_string())?,
            )
        }
        "krp_remove_virtual_display" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let tid: String = arg_req(args, "targetId")?;
            ok_json(
                rt.krp_remove_virtual_display(sid, &tid)
                    .await
                    .map_err(|e| e.to_string())?,
            )
        }
        "krp_set_quality" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let preset: String = arg_req(args, "preset")?;
            let max_fps: Option<u32> = arg_opt(args, "maxFps")?;
            let max_h: Option<u32> = arg_opt(args, "maxHeightPx")?;
            let yuv: Option<bool> = arg_opt(args, "yuv444")?;
            rt.krp_set_quality(sid, &preset, max_fps, max_h, yuv)
                .await
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "krp_send_key_combo" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            let combo: String = arg_req(args, "combo")?;
            ok_json(
                rt.krp_send_key_combo(sid, &combo)
                    .await
                    .map_err(|e| e.to_string())?,
            )
        }
        "krp_submit_dynamic_auth" => {
            let aid: Option<String> = arg_opt(args, "attemptId")?;
            let hid: Option<String> = arg_opt(args, "hostId")?;
            let code: String = arg_req(args, "code")?;
            let trust: Option<bool> = arg_opt(args, "trustDevice")?;
            rt.krp_submit_dynamic_auth(aid.as_deref(), hid.as_deref(), &code, trust)
                .await
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "krp_cancel_dynamic_auth" => {
            let aid: Option<String> = arg_opt(args, "attemptId")?;
            let hid: Option<String> = arg_opt(args, "hostId")?;
            ok_json(rt.krp_cancel_dynamic_auth(aid.as_deref(), hid.as_deref()))
        }
        "krp_push_local_clipboard" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            if let Some(text) = arg_opt::<String>(args, "text")? {
                return ok_json(
                    rt.krp_push_clipboard_text(sid, &text)
                        .await
                        .map_err(|e| e.to_string())?,
                );
            }
            ok_json(
                rt.krp_push_local_clipboard(sid)
                    .await
                    .map_err(|e| e.to_string())?,
            )
        }
        "krp_retrust_host_key" => {
            let hid: String = arg_req(args, "hostId")?;
            rt.krp_retrust_host_key(&hid).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "delete_krp_known_host" => {
            let hid: String = arg_req(args, "hostId")?;
            rt.delete_krp_known_host(&hid).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "disconnect_krp" => {
            let sid: Uuid = arg_req(args, "sessionId")?;
            rt.disconnect_krp(sid);
            Ok(Value::Null)
        }

        // =====================================================================
        // 9. 截图与辅助工具
        // =====================================================================
        "save_canvas_png" => {
            let title: String = arg_req(args, "title")?;
            let png_b64: String = arg_req(args, "pngBase64")?;
            let data_dir = rt.data_dir();
            let path = tokio::task::spawn_blocking(move || -> Result<String, String> {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(png_b64.trim())
                    .map_err(|e| format!("PNG Base64 解码失败：{e}"))?;
                let safe_title: String = title
                    .chars()
                    .map(|c| {
                        if c.is_alphanumeric() || c == '-' || c == '_' {
                            c
                        } else {
                            '_'
                        }
                    })
                    .take(48)
                    .collect();
                let dir = data_dir
                    .parent()
                    .unwrap_or_else(|| std::path::Path::new("."))
                    .join("screenshots");
                std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                let ts = chrono::Local::now().format("%Y%m%d_%H%M%S");
                let filename = format!(
                    "{}_{}.png",
                    if safe_title.is_empty() {
                        "krp"
                    } else {
                        &safe_title
                    },
                    ts
                );
                let out = dir.join(filename);
                std::fs::write(&out, &bytes).map_err(|e| e.to_string())?;
                Ok(out.to_string_lossy().into_owned())
            })
            .await
            .map_err(|e| e.to_string())??;
            ok_json(path)
        }
        "read_clipboard" => ok_json(rt.read_clipboard_text().map_err(|e| e.to_string())?),
        "write_clipboard" => {
            let text: String = arg_req(args, "text")?;
            rt.write_clipboard_text(text).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "open_folder_in_explorer" | "open_external_mstsc" => {
            Err("该操作仅支持在 DeskHub 本地桌面客户端中执行。".into())
        }
        _ => Err(format!("不支持的 Web RPC 命令：{cmd}")),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SftpDownloadQuery {
    pub session_id: Uuid,
    pub remote_path: String,
}

/// 浏览器直下远端 SFTP 文件（`GET /api/sftp/download?sessionId=...&remotePath=...`）。
pub async fn handle_sftp_browser_download(
    State(state): State<Arc<WebAppState>>,
    headers: HeaderMap,
    Query(q): Query<SftpDownloadQuery>,
) -> Response {
    let Some(token) = extract_request_token(&headers, None) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if !state.auth.validate_session(&token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match state
        .runtime
        .sftp_download_bytes(q.session_id, &q.remote_path)
        .await
    {
        Ok(bytes) => {
            let name = q
                .remote_path
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or("download.bin");
            let safe_name: String = name
                .chars()
                .filter(|c| !matches!(c, '"' | '\\' | '\r' | '\n'))
                .collect();
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header(
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{safe_name}\""),
                )
                .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
                .body(Body::from(bytes))
                .unwrap()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SftpUploadQuery {
    pub session_id: Uuid,
    pub remote_dir: String,
}

/// 浏览器直传本地文件到远端 SFTP 目录（`POST /api/sftp/upload?sessionId=...&remoteDir=...`）。
pub async fn handle_sftp_browser_upload(
    State(state): State<Arc<WebAppState>>,
    headers: HeaderMap,
    Query(q): Query<SftpUploadQuery>,
    mut multipart: Multipart,
) -> Response {
    let Some(token) = extract_request_token(&headers, None) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if !state.auth.validate_session(&token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut uploaded: Vec<String> = Vec::new();
    while let Ok(Some(field)) = multipart.next_field().await {
        let filename = field
            .file_name()
            .map(str::to_owned)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "upload.bin".to_string());
        let safe_base = filename
            .rsplit(['/', '\\'])
            .next()
            .filter(|s| !s.is_empty() && *s != "." && *s != "..")
            .unwrap_or("upload.bin");
        let Ok(data) = field.bytes().await else {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "读取上传文件数据失败" })),
            )
                .into_response();
        };
        let remote_path = format!(
            "{}/{}",
            q.remote_dir.trim_end_matches('/'),
            safe_base
        );
        if let Err(e) = state
            .runtime
            .sftp_upload_bytes(q.session_id, &remote_path, &data)
            .await
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
        uploaded.push(remote_path);
    }
    (StatusCode::OK, Json(json!({ "uploaded": uploaded }))).into_response()
}
