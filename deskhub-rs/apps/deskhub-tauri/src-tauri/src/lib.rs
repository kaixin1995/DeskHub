mod commands;
mod desktop;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};

use deskhub_rdp::DirtyRectFrame;
use deskhub_runtime::{
    AppEvent, CompositeEventBridge, DEFAULT_PIPE_NAME, DeskHubRuntime, LaunchIntent, UiEventBridge,
    parse_launch_args, spawn_single_instance_listener, try_forward_to_primary,
};
use deskhub_web::rdp_local_ws::RdpLocalStreamServer;
use deskhub_web::{EmbeddedWebAssets, WebEventHub, WebServerManager};
use parking_lot::Mutex;
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{AppHandle, Emitter, Manager};

include!(concat!(env!("OUT_DIR"), "/embedded_web_assets.rs"));

use crate::desktop::{
    DesktopShellState, WINDOWS_WEBVIEW2_BROWSER_ARGS, force_exit_app, is_transient_webview2_error,
    resolve_webview2_user_data_dir, restore_main_window, setup_global_hotkeys, setup_tray_icon,
    try_build_main_window,
};

pub struct TauriBridge {
    app: AppHandle,
    /// 支持主窗口与所有拆出独立窗口并行订阅二进制 RDP 脏矩形帧流（兜底路径）。
    frame_channels: Mutex<HashMap<String, Channel<InvokeResponseBody>>>,
    /// 若桌面端高速回环 WebSocket 已有订阅，跳过较慢的 Tauri Channel 避免重复编码与 `fetch` 往返。
    rdp_local_ws: Arc<RdpLocalStreamServer>,
}

impl TauriBridge {
    fn new(app: AppHandle, rdp_local_ws: Arc<RdpLocalStreamServer>) -> Self {
        Self {
            app,
            frame_channels: Mutex::new(HashMap::new()),
            rdp_local_ws,
        }
    }

    pub fn set_frame_channel(&self, window_label: String, channel: Channel<InvokeResponseBody>) {
        self.frame_channels.lock().insert(window_label, channel);
    }

    pub fn remove_frame_channel(&self, window_label: &str) {
        self.frame_channels.lock().remove(window_label);
    }
}

impl UiEventBridge for TauriBridge {
    fn emit_event(&self, event: AppEvent) {
        log_session_event(&event);
        let _ = self.app.emit("deskhub://event", event);
    }

    fn emit_rdp_frame(&self, frame: DirtyRectFrame) {
        if self.rdp_local_ws.has_subscribers() {
            return;
        }
        let channels: Vec<Channel<InvokeResponseBody>> = {
            let guard = self.frame_channels.lock();
            if guard.is_empty() {
                return;
            }
            guard.values().cloned().collect()
        };
        let encoded = frame.encode_binary();
        if channels.len() == 1 {
            // 99% 单窗口热路径：零克隆直接移交原始二进制缓冲
            let _ = channels[0].send(InvokeResponseBody::Raw(encoded));
        } else {
            for ch in &channels {
                let _ = ch.send(InvokeResponseBody::Raw(encoded.clone()));
            }
        }
    }
}

static RESOLVED_LOGS_DIR: OnceLock<PathBuf> = OnceLock::new();

/// §4.1 便携日志落盘（`logs/startup-YYYY-MM-DD.log`、`logs/session-YYYY-MM-DD.log`、`logs/session-warnings.log`），严格遵循红线 #6 不记录凭据。
fn resolve_logs_dir() -> PathBuf {
    if let Some(dir) = RESOLVED_LOGS_DIR.get() {
        return dir.clone();
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let portable = dir.join("logs");
        if std::fs::create_dir_all(&portable).is_ok() {
            return portable;
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(local).join("DeskHub").join("logs");
    }
    PathBuf::from(".").join("logs")
}

fn append_portable_log(filename: &str, line: &str) {
    use std::io::Write as _;
    let dir = resolve_logs_dir();
    if std::fs::create_dir_all(&dir).is_ok()
        && let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(filename))
        {
            let ts = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ");
            let _ = writeln!(f, "[{ts}] {line}");
        }
}

pub(crate) fn log_startup(line: &str) {
    let today = chrono::Utc::now().format("%Y-%m-%d");
    append_portable_log(&format!("startup-{today}.log"), line);
}

fn log_session_event(event: &AppEvent) {
    let today = chrono::Utc::now().format("%Y-%m-%d");
    match event {
        AppEvent::SessionStateChanged {
            session_id,
            protocol,
            state,
            disconnect_reason,
            disconnect_label,
            message,
        } => {
            let summary = format!(
                "protocol={protocol} session={session_id} state={state:?} reason={disconnect_reason} label={disconnect_label:?} msg={message:?}"
            );
            append_portable_log(&format!("session-{today}.log"), &summary);
            if *disconnect_reason > 2 || matches!(state, deskhub_domain::RemoteSessionState::Failed) {
                append_portable_log("session-warnings.log", &summary);
            }
        }
        AppEvent::DangerCommandBlocked {
            session_id,
            rule_name,
            critical,
            ..
        } => {
            append_portable_log(
                "session-warnings.log",
                &format!("danger_blocked session={session_id} rule={rule_name} critical={critical}"),
            );
        }
        _ => {}
    }
}

pub struct AppState {
    pub runtime: Arc<DeskHubRuntime>,
    pub bridge: Arc<TauriBridge>,
    pub web_server: Arc<WebServerManager>,
    pub rdp_local_ws: Arc<RdpLocalStreamServer>,
    pub pending_launch_intent: Mutex<Option<LaunchIntent>>,
}

#[derive(Debug, Default)]
struct WebCliOptions {
    enabled: bool,
    show_help: bool,
    bind: Option<(String, u16)>,
    password: Option<String>,
    tls_cert: Option<String>,
    tls_key: Option<String>,
    data_dir: Option<PathBuf>,
}

fn parse_web_cli(args: &[String]) -> WebCliOptions {
    let mut opts = WebCliOptions::default();
    let mut bind_host: Option<String> = None;
    let mut bind_port: Option<u16> = None;
    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        if matches!(a, "--web" | "--headless" | "--serve") {
            opts.enabled = true;
        } else if matches!(a, "--web-help") {
            opts.enabled = true;
            opts.show_help = true;
        } else if matches!(a, "-h" | "--help") {
            opts.show_help = true;
        } else if let Some(val) = a.strip_prefix("--bind=") {
            parse_bind_spec(val, &mut bind_host, &mut bind_port);
        } else if a == "--bind" && i + 1 < args.len() {
            i += 1;
            parse_bind_spec(&args[i], &mut bind_host, &mut bind_port);
        } else if let Some(val) = a.strip_prefix("--port=") {
            if let Ok(p) = val.trim().parse::<u16>()
                && p > 0
            {
                bind_port = Some(p);
            }
        } else if a == "--port" && i + 1 < args.len() {
            i += 1;
            if let Ok(p) = args[i].trim().parse::<u16>()
                && p > 0
            {
                bind_port = Some(p);
            }
        } else if let Some(val) = a.strip_prefix("--password=") {
            opts.password = Some(val.to_string());
        } else if a == "--password" && i + 1 < args.len() {
            i += 1;
            opts.password = Some(args[i].clone());
        } else if let Some(val) = a.strip_prefix("--tls-cert=") {
            opts.tls_cert = Some(val.to_string());
        } else if a == "--tls-cert" && i + 1 < args.len() {
            i += 1;
            opts.tls_cert = Some(args[i].clone());
        } else if let Some(val) = a.strip_prefix("--tls-key=") {
            opts.tls_key = Some(val.to_string());
        } else if a == "--tls-key" && i + 1 < args.len() {
            i += 1;
            opts.tls_key = Some(args[i].clone());
        } else if let Some(val) = a.strip_prefix("--data-dir=") {
            if !val.trim().is_empty() {
                opts.data_dir = Some(PathBuf::from(val.trim()));
            }
        } else if a == "--data-dir" && i + 1 < args.len() {
            i += 1;
            if !args[i].trim().is_empty() {
                opts.data_dir = Some(PathBuf::from(args[i].trim()));
            }
        }
        i += 1;
    }

    if opts.password.is_none()
        && let Ok(env_pwd) = std::env::var("DESKHUB_WEB_PASSWORD")
        && !env_pwd.trim().is_empty()
    {
        opts.password = Some(env_pwd);
    }

    if bind_host.is_some() || bind_port.is_some() {
        opts.bind = Some((
            bind_host.unwrap_or_else(|| "0.0.0.0".to_string()),
            bind_port.unwrap_or(deskhub_web::DEFAULT_WEB_PORT),
        ));
    }
    opts
}

fn parse_bind_spec(spec: &str, host_out: &mut Option<String>, port_out: &mut Option<u16>) {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return;
    }
    if let Some((h, p)) = trimmed.rsplit_once(':')
        && let Ok(port) = p.parse::<u16>()
        && port > 0
    {
        let clean_host = h.trim_matches(|c| c == '[' || c == ']').trim();
        if !clean_host.is_empty() {
            *host_out = Some(clean_host.to_string());
        }
        *port_out = Some(port);
    } else {
        *host_out = Some(trimmed.to_string());
    }
}

#[cfg(windows)]
fn attach_parent_console_for_cli() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(dw_process_id: u32) -> i32;
    }
    const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

fn configure_openssl_legacy_modules() {
    // 配置 OpenSSL 3 模块目录指向便携包内 legacy.dll，确保 Windows NLA/NTLM (MD4/RC4) 可用
    if std::env::var_os("OPENSSL_MODULES").is_none()
        && let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let candidate = if dir.join("legacy.dll").exists() {
            Some(dir.to_path_buf())
        } else if dir.join("ossl-modules").join("legacy.dll").exists() {
            Some(dir.join("ossl-modules"))
        } else {
            None
        };
        if let Some(mod_dir) = candidate {
            unsafe {
                std::env::set_var("OPENSSL_MODULES", &mod_dir);
            }
        }
    }
}

fn print_web_cli_help() {
    println!("DeskHub v{} — 跨平台远程桌面与 Web 远程工作台", env!("CARGO_PKG_VERSION"));
    println!();
    println!("无头 Web 常驻模式用法:");
    println!("  DeskHub.exe --web [选项]");
    println!();
    println!("选项:");
    println!("  --web                     以无头 Web 远程工作台模式启动（不打开桌面窗口）");
    println!("  --bind <HOST[:PORT]>      监听地址与端口（默认 0.0.0.0:17888；反代推荐 127.0.0.1:17888）");
    println!("  --port <PORT>             单独指定监听端口（1-65535）");
    println!("  --password <PWD>          设置/重置 Web 访问密码（也可通过环境变量 DESKHUB_WEB_PASSWORD 指定）");
    println!("  --tls-cert <PEM_PATH>     启用原生 HTTPS 的证书链 PEM 文件路径");
    println!("  --tls-key <PEM_PATH>      启用原生 HTTPS 的私钥 PEM 文件路径");
    println!("  --data-dir <DIR>          自定义 SQLite 数据库与配置目录");
    println!("  -h, --help                显示本帮助信息");
}

fn run_headless_web_mode(opts: WebCliOptions) {
    #[cfg(windows)]
    attach_parent_console_for_cli();

    if opts.show_help {
        print_web_cli_help();
        return;
    }

    configure_openssl_legacy_modules();
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();

    let tls_override = match (opts.tls_cert, opts.tls_key) {
        (Some(c), Some(k)) if !c.trim().is_empty() && !k.trim().is_empty() => Some((c, k)),
        (Some(_), None) | (None, Some(_)) => {
            eprintln!("错误：启用原生 HTTPS 时必须同时指定 --tls-cert 与 --tls-key。");
            std::process::exit(2);
        }
        _ => None,
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to create tokio runtime for DeskHub Web server");

    let exit_code = rt.block_on(async move {
        let override_db_path = opts.data_dir.as_ref().map(|p| {
            let is_db_file = p
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("db") || ext.eq_ignore_ascii_case("sqlite"));
            if is_db_file {
                if let Some(parent) = p.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                p.clone()
            } else {
                let _ = std::fs::create_dir_all(p);
                p.join("deskhub.db")
            }
        });
        let hub = Arc::new(WebEventHub::new());
        let runtime = match DeskHubRuntime::initialize(override_db_path.as_deref(), hub.clone()) {
            Ok(r) => Arc::new(r),
            Err(e) => {
                eprintln!("初始化 DeskHub 运行时失败：{e}");
                return 1;
            }
        };
        if let Some(base) = runtime.data_dir().parent() {
            let _ = RESOLVED_LOGS_DIR.set(base.join("logs"));
        }
        let assets = EmbeddedWebAssets::from_slice(EMBEDDED_WEB_ASSETS);
        let res = deskhub_web::run_headless_web_server(
            runtime.clone(),
            hub,
            assets,
            opts.bind,
            opts.password,
            tls_override,
        )
        .await;
        runtime.disconnect_all();
        match res {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("DeskHub Web 服务启动或运行失败：{e}");
                1
            }
        }
    });
    if exit_code != 0 {
        std::process::exit(exit_code);
    }
}

pub fn run() {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();

    // 0. 优先检测无头 Web 远程工作台模式（`DeskHub.exe --web ...`）
    let web_cli = parse_web_cli(&raw_args);
    if web_cli.enabled || (web_cli.show_help && raw_args.len() == 1) {
        run_headless_web_mode(web_cli);
        return;
    }

    // 1. 解析命令行 / `deskhub://` 深链意图并尝试转发至已运行的主实例（单实例守护）
    let initial_intent = parse_launch_args(&raw_args);
    #[cfg(windows)]
    {
        if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            && rt.block_on(try_forward_to_primary(DEFAULT_PIPE_NAME, &initial_intent)) {
                return;
            }
    }

    // 1.5 配置 OpenSSL 3 模块目录指向便携包内 legacy.dll，确保 Windows NLA/NTLM (MD4/RC4) 可用
    configure_openssl_legacy_modules();

    // 2. 规避 Windows WebView2 MPO 双光标冻结、SmartScreen/MiniMenu 干扰与自动播放音频限制（计划书 §6 P0 / §8.4 / §8.6）
    if std::env::var_os("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS").is_none() {
        unsafe {
            std::env::set_var(
                "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS",
                WINDOWS_WEBVIEW2_BROWSER_ARGS,
            );
        }
    }
    let primary_wv2_dir = resolve_webview2_user_data_dir();
    if std::env::var_os("WEBVIEW2_USER_DATA_FOLDER").is_none() {
        unsafe {
            std::env::set_var("WEBVIEW2_USER_DATA_FOLDER", &primary_wv2_dir);
        }
    }

    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();
    // 捕获任何未预期 panic 并写入便携日志 logs/crash-YYYY-MM-DD.log（严禁泄露凭据）
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown>".to_string());
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
            .unwrap_or("<non-string panic>");
        let today = chrono::Utc::now().format("%Y-%m-%d");
        let bt = std::backtrace::Backtrace::force_capture();
        append_portable_log(
            &format!("crash-{today}.log"),
            &format!("PANIC at {loc}: {msg}\n{bt}"),
        );
        prev_hook(info);
    }));
    log_startup(&format!(
        "DeskHub starting (pid={}, intent={initial_intent:?}, wv2_dir={})",
        std::process::id(),
        primary_wv2_dir.display()
    ));

    tauri::Builder::default()
        .setup(move |app| {
            let rdp_local_ws = Arc::new(RdpLocalStreamServer::new());
            let bridge = Arc::new(TauriBridge::new(app.handle().clone(), rdp_local_ws.clone()));
            let web_hub = Arc::new(WebEventHub::new());
            let composite_bridge = Arc::new(CompositeEventBridge::new(vec![
                rdp_local_ws.clone(),
                bridge.clone(),
                web_hub.clone(),
            ]));
            let runtime = Arc::new(
                DeskHubRuntime::initialize(None, composite_bridge)
                    .map_err(|e| Box::<dyn std::error::Error>::from(e.to_string()))?,
            );
            rdp_local_ws.bind_runtime(runtime.clone());
            let rdp_ws_boot = rdp_local_ws.clone();
            tauri::async_runtime::spawn(async move {
                if let Err(e) = rdp_ws_boot.start().await {
                    log_startup(&format!("Local RDP stream WS start failed (will use Channel fallback): {e}"));
                }
            });
            if let Some(base) = runtime.data_dir().parent() {
                let _ = RESOLVED_LOGS_DIR.set(base.join("logs"));
            }
            let web_server = Arc::new(WebServerManager::new(
                runtime.clone(),
                web_hub,
                EmbeddedWebAssets::from_slice(EMBEDDED_WEB_ASSETS),
            ));
            let web_st = web_server.status();
            if web_st.auto_start && web_st.has_password {
                let ws_auto = web_server.clone();
                tauri::async_runtime::spawn(async move {
                    match ws_auto.start().await {
                        Ok(st) => log_startup(&format!(
                            "Embedded Web workbench auto-started on {:?}",
                            st.bound_addr
                        )),
                        Err(e) => log_startup(&format!(
                            "Embedded Web workbench auto-start failed: {e}"
                        )),
                    }
                });
            }
            let queued_intent = if initial_intent != LaunchIntent::ActivateOnly {
                Some(initial_intent.clone())
            } else {
                None
            };
            app.manage(AppState {
                runtime,
                bridge,
                web_server,
                rdp_local_ws,
                pending_launch_intent: Mutex::new(queued_intent),
            });
            app.manage(DesktopShellState::new(primary_wv2_dir.clone()));

            // 托盘与全局热键
            if let Err(e) = setup_tray_icon(app.handle()) {
                tracing::warn!(error = %e, "System tray setup skipped");
            }
            setup_global_hotkeys(app.handle());

            // Windows 命名管道单实例监听：二次启动时唤醒主窗口并广播 LaunchIntent
            #[cfg(windows)]
            {
                let pipe_app = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    spawn_single_instance_listener(DEFAULT_PIPE_NAME.to_string(), move |intent| {
                        restore_main_window(&pipe_app);
                        if intent != LaunchIntent::ActivateOnly {
                            let _ = pipe_app.emit(
                                "deskhub://event",
                                AppEvent::LaunchIntentReceived { intent },
                            );
                        }
                    });
                });
            }

            // 创建主窗口（带 WebView2 瞬态初始化 4 步重试恢复，§8.6）
            let handle = app.handle().clone();
            match try_build_main_window(&handle, Some(primary_wv2_dir.clone())) {
                Ok(_) => {
                    log_startup("Main WebView2 window created successfully");
                }
                Err(first_err) => {
                log_startup(&format!("Primary WebView2 main window creation failed: {first_err}"));
                tracing::warn!(error = %first_err, "Primary WebView2 main window creation failed; scheduling bounded recovery");
                if is_transient_webview2_error(&first_err) {
                    let retry_handle = handle.clone();
                    let local_fallback = std::env::var_os("LOCALAPPDATA")
                        .map(|p| std::path::PathBuf::from(p).join("DeskHub").join("webview2-fallback"))
                        .unwrap_or_else(|| primary_wv2_dir.with_file_name("webview2-fallback"));
                    let temp_fallback = std::env::temp_dir()
                        .join(format!("deskhub-webview2-fallback-{}", std::process::id()));
                    tauri::async_runtime::spawn(async move {
                        let attempts: [(u64, Option<std::path::PathBuf>); 4] = [
                            (350, None),
                            (800, None),
                            (1500, Some(local_fallback)),
                            (3000, Some(temp_fallback)),
                        ];
                        for (idx, (delay_ms, dir)) in attempts.into_iter().enumerate() {
                            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                            match try_build_main_window(&retry_handle, dir.clone()) {
                                Ok(_) => {
                                    if let Some(recovered_dir) = dir
                                        && let Some(shell) = retry_handle.try_state::<DesktopShellState>()
                                    {
                                        *shell.webview2_data_dir.lock() = recovered_dir;
                                    }
                                    log_startup(&format!("Main WebView2 window recovered on attempt {}", idx + 1));
                                    tracing::info!(attempt = idx + 1, "Main WebView2 window recovered");
                                    return;
                                }
                                Err(err) => {
                                    log_startup(&format!("WebView2 recovery attempt {} failed: {err}", idx + 1));
                                    tracing::warn!(attempt = idx + 1, error = %err, "WebView2 recovery attempt failed");
                                }
                            }
                        }
                        log_startup("All WebView2 recovery attempts exhausted; exiting cleanly");
                        tracing::error!("All WebView2 recovery attempts exhausted; exiting cleanly");
                        retry_handle.exit(1);
                    });
                } else {
                    return Err(Box::<dyn std::error::Error>::from(first_err));
                }
                }
            }

            Ok(())
        })
        .on_window_event(|window, event| match event {
            // 红线 #27/#31：主窗口关闭走异步防重入状态机（最小化绝不进托盘，仅 × 关闭遵循 closeAction）
            tauri::WindowEvent::CloseRequested { api, .. } if window.label() == "main" => {
                let Some(shell) = window.try_state::<DesktopShellState>() else {
                    return;
                };
                if shell.allow_close.load(Ordering::SeqCst) {
                    return;
                }
                api.prevent_close();
                if shell.is_closing.load(Ordering::SeqCst) {
                    return;
                }
                let action = window
                    .try_state::<AppState>()
                    .and_then(|s| s.runtime.get_all_app_settings().ok())
                    .and_then(|m| m.get("ui.closeAction").cloned())
                    .unwrap_or_else(|| "ask".to_string());
                match action.trim().to_ascii_lowercase().as_str() {
                    "tray" => {
                        let _ = window.hide();
                    }
                    "exit" => {
                        force_exit_app(window.app_handle());
                    }
                    _ => {
                        restore_main_window(window.app_handle());
                        let _ = window.app_handle().emit_to("main", "deskhub://close-requested", ());
                    }
                }
            }
            tauri::WindowEvent::Destroyed => {
                if let Some(shell) = window.try_state::<DesktopShellState>() {
                    shell.pre_fullscreen.lock().remove(window.label());
                }
                if let Some(state) = window.try_state::<AppState>() {
                    state.bridge.remove_frame_channel(window.label());
                    if window.label() == "main" {
                        state.runtime.disconnect_all();
                    } else if let Some(shell) = window.try_state::<DesktopShellState>()
                        && let Some((proto, sid)) = shell.detached_sessions.lock().remove(window.label())
                    {
                        match proto.as_str() {
                            "rdp" => state.runtime.disconnect_rdp(sid),
                            "ssh" => state.runtime.disconnect_ssh(sid),
                            "krp" => state.runtime.disconnect_krp(sid),
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_runtime_info,
            commands::take_pending_launch_intent,
            commands::register_rdp_frame_channel,
            commands::set_immersive_fullscreen,
            commands::detach_session_window,
            commands::confirm_app_close,
            commands::pick_open_file,
            commands::pick_save_file,
            commands::vault_status,
            commands::unlock_vault,
            commands::unlock_vault_with_recovery,
            commands::lock_vault,
            commands::enable_master_password,
            commands::change_master_password,
            commands::disable_master_password,
            commands::reset_dpapi_vault,
            commands::get_catalog_snapshot,
            commands::upsert_group,
            commands::delete_group,
            commands::upsert_server,
            commands::batch_add_servers,
            commands::delete_server,
            commands::set_favorite,
            commands::upsert_credential,
            commands::delete_credential,
            commands::upsert_gateway,
            commands::delete_gateway,
            commands::upsert_smart_group,
            commands::delete_smart_group,
            commands::delete_known_host,
            commands::upsert_self_hosted_relay,
            commands::delete_self_hosted_relay,
            commands::resolve_server_credential,
            commands::probe_server_port,
            commands::get_all_app_settings,
            commands::set_app_setting,
            commands::get_ui_state,
            commands::set_ui_state,
            commands::get_ai_settings,
            commands::save_ai_settings,
            commands::list_ai_models,
            commands::test_ai_connection,
            commands::list_quick_commands,
            commands::save_quick_commands,
            commands::upsert_quick_command,
            commands::delete_quick_command,
            commands::validate_danger_regex,
            commands::list_audit_events,
            commands::import_rdg_file,
            commands::export_servers_file,
            commands::preview_servers_import_file,
            commands::import_servers_list_file,
            commands::import_servers_json_file,
            commands::list_builtin_danger_rules,
            commands::open_folder_in_explorer,
            commands::export_server_rdp_file,
            commands::export_preferences_file,
            commands::import_preferences_file,
            commands::export_migration_package,
            commands::import_migration_package,
            commands::connect_server,
            commands::batch_connect_servers,
            commands::start_rdp_session,
            commands::rdp_mouse,
            commands::rdp_key,
            commands::rdp_unicode,
            commands::rdp_resize,
            commands::rdp_request_full_frame,
            commands::rdp_sync_local_clipboard,
            commands::rdp_save_screenshot,
            commands::rdp_send_maintenance,
            commands::rdp_set_reconnect_paused,
            commands::rdp_reconnect_now,
            commands::resolve_rdp_auth,
            commands::rdp_reconnect_with_credentials,
            commands::open_external_mstsc,
            commands::disconnect_rdp,
            commands::start_ssh_session,
            commands::ssh_input,
            commands::ssh_resize,
            commands::ssh_set_monitor_enabled,
            commands::disconnect_ssh,
            commands::resolve_host_key,
            commands::resolve_ssh_auth,
            commands::ssh_reconnect_now,
            commands::ssh_reconnect_with_credentials,
            commands::get_ssh_session_snapshot,
            commands::get_pending_session_prompts,
            commands::sftp_list_dir,
            commands::sftp_list_local_dir,
            commands::sftp_mkdir,
            commands::sftp_rename,
            commands::sftp_remove,
            commands::sftp_chmod,
            commands::sftp_upload,
            commands::sftp_download,
            commands::sftp_cancel_transfer,
            commands::ai_send_prompt,
            commands::ai_set_safety_mode,
            commands::ai_resolve_approval,
            commands::ai_steer,
            commands::ai_abort,
            commands::ai_rollback,
            commands::ai_clear_session,
            commands::ai_get_snapshot,
            commands::ai_export_markdown,
            commands::ai_quick_complete,
            commands::krp_scan_lan,
            commands::krp_probe_relay,
            commands::krp_import_relay_share_code,
            commands::krp_export_relay_share_code,
            commands::krp_connect,
            commands::krp_quick_connect,
            commands::krp_connect_server,
            commands::krp_issue_ticket,
            commands::krp_subscribe_rgba_fallback,
            commands::krp_switch_target,
            commands::krp_request_keyframe,
            commands::krp_set_cursor_capture,
            commands::krp_send_pointer,
            commands::krp_send_hid_key,
            commands::krp_send_wheel,
            commands::krp_send_text_commit,
            commands::krp_release_all_inputs,
            commands::krp_get_input_diagnostics,
            commands::krp_refresh_targets,
            commands::krp_list_display_modes,
            commands::krp_set_display_resolution,
            commands::krp_create_virtual_display,
            commands::krp_remove_virtual_display,
            commands::krp_set_quality,
            commands::krp_send_key_combo,
            commands::krp_submit_dynamic_auth,
            commands::krp_cancel_dynamic_auth,
            commands::krp_push_local_clipboard,
            commands::krp_retrust_host_key,
            commands::delete_krp_known_host,
            commands::disconnect_krp,
            commands::save_canvas_png,
            commands::read_clipboard,
            commands::write_clipboard,
            commands::web_server_status,
            commands::web_server_start,
            commands::web_server_stop,
            commands::web_server_set_password,
            commands::web_server_save_config,
            commands::web_server_kick_sessions,
            commands::get_rdp_stream_endpoint,
        ])
        .run(tauri::generate_context!())
        .expect("error while running DeskHub Tauri application");
}
