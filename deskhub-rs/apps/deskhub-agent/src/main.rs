//! `deskhub-agent.exe` entrypoint.
//!
//! - Double-click (no args): runs native Windows System Tray + High-DPI Settings Window (zero black console!).
//! - `--service`: Windows SCM Session-0 Service dispatcher (`DeskHubAgentService`).
//! - `--worker`: Active console session `SYSTEM` desktop worker spawned by `--service`.
//! - `--headless`: Run directly in foreground console (no GUI tray, prints Peer ID / PIN / LAN endpoints).
//! - `--print-info`: Initialize/load config, print Peer ID, LAN endpoints, PIN, fingerprint, and exit.
//! - `--install-service` / `--uninstall-service` / `--start-service` / `--stop-service` / `--restart-service`.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::process::ExitCode;

use deskhub_agent::backend::AgentRuntime;
use deskhub_agent::config::{
    AGENT_VERSION, load_or_create_identity, load_or_init_config, resolve_data_dir, save_config,
};
use deskhub_agent::{service, tray_ui};

#[cfg(target_os = "windows")]
fn attach_parent_console_if_available() {
    use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(not(target_os = "windows"))]
fn attach_parent_console_if_available() {}

#[cfg(target_os = "windows")]
fn acquire_tray_single_instance_mutex() -> bool {
    use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, LPARAM, WPARAM};
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW, WM_APP};
    use windows::core::PCWSTR;
    let name: Vec<u16> = "Local\\DeskHubAgent_Tray_SingleInstance_v1\0"
        .encode_utf16()
        .collect();
    unsafe {
        let Ok(_h) = CreateMutexW(None, false, PCWSTR(name.as_ptr())) else {
            return true;
        };
        if GetLastError() == ERROR_ALREADY_EXISTS {
            // Wake the already-running tray window instead of silently disappearing
            let cls: Vec<u16> = "DeskHubAgentTrayWndClass\0".encode_utf16().collect();
            if let Ok(existing) = FindWindowW(PCWSTR(cls.as_ptr()), PCWSTR::null())
                && !existing.0.is_null()
            {
                let _ = PostMessageW(Some(existing), WM_APP + 11, WPARAM(0), LPARAM(0));
            }
            return false;
        }
        true
    }
}

fn install_crash_log_hook(data_dir: PathBuf) {
    std::panic::set_hook(Box::new(move |info| {
        let _ = std::fs::create_dir_all(&data_dir);
        let log_path = data_dir.join("crash.log");
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".into());
        let msg = format!(
            "[{}] panic at {}: {}\n",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            loc,
            info
        );
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, msg.as_bytes()));
    }));
}

#[cfg(not(target_os = "windows"))]
fn acquire_tray_single_instance_mutex() -> bool {
    true
}

#[derive(Default)]
struct CliArgs {
    help: bool,
    print_info: bool,
    headless: bool,
    hidden: bool,
    service_mode: bool,
    worker_mode: bool,
    install_service: bool,
    uninstall_service: bool,
    start_service: bool,
    stop_service: bool,
    restart_service: bool,
    data_dir: Option<PathBuf>,
    port: Option<u16>,
    pin: Option<String>,
    relay_url: Option<String>,
    relay_key: Option<String>,
    relay_pubkey: Option<String>,
}

fn parse_args() -> Result<CliArgs, String> {
    let mut out = CliArgs::default();
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => out.help = true,
            "--print-info" => out.print_info = true,
            "--headless" => out.headless = true,
            "--hidden" | "--minimized" => out.hidden = true,
            "--service" => out.service_mode = true,
            "--worker" => out.worker_mode = true,
            "--install-service" => out.install_service = true,
            "--uninstall-service" => out.uninstall_service = true,
            "--start-service" => out.start_service = true,
            "--stop-service" => out.stop_service = true,
            "--restart-service" => out.restart_service = true,
            "--data-dir" => {
                let v = it.next().ok_or("--data-dir 需要目录路径")?;
                out.data_dir = Some(PathBuf::from(v));
            }
            "--port" => {
                let v = it.next().ok_or("--port 需要端口号")?;
                out.port = Some(v.parse::<u16>().map_err(|_| format!("无效端口号: {v}"))?);
            }
            "--pin" => {
                out.pin = Some(it.next().ok_or("--pin 需要密码值")?);
            }
            "--relay-url" => {
                out.relay_url = Some(it.next().ok_or("--relay-url 需要 ws:// 或 wss:// 地址")?);
            }
            "--relay-key" => {
                out.relay_key = Some(it.next().ok_or("--relay-key 需要访问密钥")?);
            }
            "--relay-pubkey" => {
                out.relay_pubkey = Some(it.next().ok_or("--relay-pubkey 需要 64 位 Hex 公钥")?);
            }
            other => return Err(format!("未知参数: {other}（使用 --help 查看帮助）")),
        }
    }
    Ok(out)
}

fn print_help() {
    println!(
        "DeskHub Agent v{AGENT_VERSION} — 轻量化 Windows 被控端 (直连局域网 + 自建中继, 零 WebView2)\n\n\
用法:\n\
  deskhub-agent.exe [选项]\n\n\
模式选项:\n\
  (无参数)                启动原生系统托盘与高分屏设置窗口\n\
  --hidden                启动后直接最小化到系统托盘\n\
  --headless              纯命令行后台模式运行（不创建托盘窗口）\n\
  --print-info            打印 9 位设备码、局域网地址、连接密码、Ed25519 指纹后退出\n\n\
Windows 系统服务 (支持开机自启 / 锁屏 Winlogon / UAC 穿透 / Ctrl+Alt+Del):\n\
  --install-service       一键安装并启动 Windows 系统服务（需管理员权限）\n\
  --uninstall-service     停止并卸载 Windows 系统服务（需管理员权限）\n\
  --start-service         启动系统服务\n\
  --stop-service          停止系统服务\n\
  --restart-service       重启系统服务\n\n\
配置覆盖选项:\n\
  --data-dir <PATH>       指定配置与密钥存储目录\n\
  --port <PORT>           指定 KRP 监听端口 (默认 17582)\n\
  --pin <PASSWORD>        设置固定连接密码\n\
  --relay-url <WS_URL>    配置自建中继地址 (ws://host:17690 或 wss://...)\n\
  --relay-key <KEY>       配置自建中继访问密钥 (>=12 字符)\n\
  --relay-pubkey <HEX>    可选: 固定自建中继 Ed25519 公钥"
    );
}

fn apply_cli_overrides(data_dir: &std::path::Path, args: &CliArgs) -> Result<(), String> {
    let mut cfg = load_or_init_config(data_dir)?;
    let mut dirty = false;
    if let Some(p) = args.port {
        cfg.listen_port = p;
        dirty = true;
    }
    if let Some(ref pin) = args.pin {
        cfg.security_pin = pin.trim().to_owned();
        dirty = true;
    }
    if let Some(ref url) = args.relay_url {
        cfg.relay_ws_url = url.trim().to_owned();
        cfg.relay_enabled = !cfg.relay_ws_url.is_empty();
        dirty = true;
    }
    if let Some(ref key) = args.relay_key {
        cfg.relay_access_key = key.trim().to_owned();
        dirty = true;
    }
    if let Some(ref pk) = args.relay_pubkey {
        cfg.relay_pubkey_hex = pk.trim().to_owned();
        dirty = true;
    }
    if dirty {
        save_config(data_dir, &cfg)?;
    }
    Ok(())
}

fn run_headless_or_worker(data_dir: PathBuf, worker_mode: bool) -> Result<(), String> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(4)
        .build()
        .map_err(|e| format!("创建 Tokio 运行时失败: {e}"))?;

    let agent = AgentRuntime::start_on(rt.handle().clone(), data_dir.clone(), "0.0.0.0", None, true)?;
    let cfg = agent.config_snapshot();
    if !worker_mode {
        println!("DeskHub Agent v{AGENT_VERSION} 已启动 (Headless 模式)");
        println!("  9 位设备码   : {}", cfg.formatted_peer_code());
        println!("  局域网地址   : {}", agent.local_lan_endpoints().join(", "));
        println!("  连接密码     : {}", cfg.security_pin);
        println!("  安全指纹     : {}", agent.backend().identity_fingerprint());
        println!("  自建中继     : {}", if cfg.has_valid_relay_config() { &cfg.relay_ws_url } else { "未启用" });
        println!("按 Ctrl+C 停止服务...");
    }

    rt.block_on(async {
        if worker_mode {
            loop {
                if service::poll_worker_stop_signal() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        } else {
            let _ = tokio::signal::ctrl_c().await;
        }
    });

    agent.stop();
    Ok(())
}

fn main() -> ExitCode {
    // Enable Per-Monitor V2 DPI awareness upfront across ALL modes (Tray, --headless, --worker
    // SYSTEM service) so monitor bounds, SendInput coordinates, and GDI capture are always
    // physical-pixel accurate on 125%/150%/200% Windows displays.
    deskhub_agent::capture::init_process_dpi_awareness();

    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            attach_parent_console_if_available();
            eprintln!("参数错误: {e}");
            return ExitCode::from(2);
        }
    };

    let wants_console = args.help
        || args.print_info
        || args.headless
        || args.install_service
        || args.uninstall_service
        || args.start_service
        || args.stop_service
        || args.restart_service;
    if wants_console {
        attach_parent_console_if_available();
    }

    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init();

    if args.help {
        print_help();
        return ExitCode::SUCCESS;
    }

    let system_mode = args.service_mode || args.worker_mode;
    let data_dir = resolve_data_dir(args.data_dir.as_deref(), system_mode);
    install_crash_log_hook(data_dir.clone());

    if let Err(e) = apply_cli_overrides(&data_dir, &args) {
        eprintln!("应用参数失败: {e}");
        return ExitCode::FAILURE;
    }

    if args.print_info {
        match (load_or_init_config(&data_dir), load_or_create_identity(&data_dir)) {
            (Ok(cfg), Ok((_, fp))) => {
                let addrs: Vec<String> = kuku_remote::detect_local_lan_ips(cfg.listen_port);
                let svc = service::query_service_status();
                println!("DeskHub Agent v{AGENT_VERSION}");
                println!("  数据目录     : {}", data_dir.display());
                println!("  设备名称     : {}", cfg.device_name);
                println!("  9 位设备码   : {}", cfg.formatted_peer_code());
                println!("  监听端口     : {}", cfg.listen_port);
                println!(
                    "  局域网地址   : {}",
                    if addrs.is_empty() {
                        format!("127.0.0.1:{}", cfg.listen_port)
                    } else {
                        addrs.join(", ")
                    }
                );
                println!("  连接密码     : {}", cfg.security_pin);
                println!("  安全指纹     : {fp}");
                println!("  自建中继     : {}", if cfg.has_valid_relay_config() { &cfg.relay_ws_url } else { "未启用" });
                println!("  系统服务     : {}", svc.state_text);
                return ExitCode::SUCCESS;
            }
            (Err(e), _) | (_, Err(e)) => {
                eprintln!("读取配置失败: {e}");
                return ExitCode::FAILURE;
            }
        }
    }

    if args.install_service {
        match service::install_and_start_service(&data_dir) {
            Ok(msg) => {
                println!("{msg}");
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("错误: {e}");
                return ExitCode::FAILURE;
            }
        }
    }
    if args.uninstall_service {
        match service::uninstall_service() {
            Ok(msg) => {
                println!("{msg}");
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("错误: {e}");
                return ExitCode::FAILURE;
            }
        }
    }
    if args.start_service {
        match service::start_service() {
            Ok(msg) => {
                println!("{msg}");
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("错误: {e}");
                return ExitCode::FAILURE;
            }
        }
    }
    if args.stop_service {
        match service::stop_service() {
            Ok(msg) => {
                println!("{msg}");
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("错误: {e}");
                return ExitCode::FAILURE;
            }
        }
    }
    if args.restart_service {
        match service::restart_service() {
            Ok(msg) => {
                println!("{msg}");
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("错误: {e}");
                return ExitCode::FAILURE;
            }
        }
    }

    if args.service_mode {
        if let Err(e) = service::run_windows_service_dispatcher(data_dir) {
            tracing::error!("service dispatcher error: {e}");
            return ExitCode::FAILURE;
        }
        return ExitCode::SUCCESS;
    }

    if args.worker_mode || args.headless {
        if let Err(e) = run_headless_or_worker(data_dir, args.worker_mode) {
            eprintln!("启动失败: {e}");
            return ExitCode::FAILURE;
        }
        return ExitCode::SUCCESS;
    }

    // Default: Native Windows Tray + Clean Minimal Settings Card
    if !acquire_tray_single_instance_mutex() {
        return ExitCode::SUCCESS;
    }
    let start_hidden = args.hidden
        || load_or_init_config(&data_dir)
            .map(|c| c.start_minimized)
            .unwrap_or(false);
    if let Err(e) = tray_ui::run_native_tray_app(data_dir, start_hidden) {
        attach_parent_console_if_available();
        eprintln!("托盘界面启动失败: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
