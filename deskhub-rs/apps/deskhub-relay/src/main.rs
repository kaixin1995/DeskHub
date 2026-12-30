use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::path::PathBuf;

use deskhub_relay::{
    RELAY_VERSION, RelayConfig, encode_relay_import_code, load_or_create_node_identity,
    load_or_init_relay_file_config, start_relay,
};
use kuku_proto::{RELAY_DEFAULT_NODE_PORT, validate_self_hosted_access_key};

fn print_help() {
    println!(
        "DeskHub Self-Hosted Relay v{RELAY_VERSION} (KRP 自建中继与 P2P 穿透节点)\n\n\
         配置文件优先用法（无需记忆命令行参数）:\n  \
           直接双击或运行 deskhub-relay，首次将自动生成 deskhub-relay.json，\n  \
           按需修改配置文件后重新启动即可。也支持把 deskhub-relay.json 直接放在程序同级目录。\n\n\
         命令选项（覆盖配置文件）:\n  \
           --init-config         初始化并输出 deskhub-relay.json 路径后退出\n  \
           --print-code          输出 DeskHub 导入分享码 (kuku-relay://v1/...) 后退出\n  \
           --bind <IP>           监听地址 (默认 0.0.0.0，可用环境变量 DESKHUB_RELAY_BIND)\n  \
           --port <PORT>         监听 TCP/UDP 端口 (默认 {RELAY_DEFAULT_NODE_PORT}，可用 DESKHUB_RELAY_PORT)\n  \
           --key <ACCESS_KEY>    连接访问密钥 (>= 12 位，可用 DESKHUB_RELAY_KEY)\n  \
           --data-dir <DIR>      配置与密钥目录 (默认同级 deskhub-relay.json 所在目录或 ./data-relay)\n  \
           --public-url <URL>    对外访问地址 (例如 ws://your-ip:{RELAY_DEFAULT_NODE_PORT})\n  \
           --name <NAME>         中继节点显示名称\n  \
           --no-stun             关闭内置 UDP STUN 反射服务\n  \
           -h, --help            显示此帮助信息"
    );
}

fn detect_primary_lan_ip() -> Option<IpAddr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    let ip = sock.local_addr().ok()?.ip();
    if ip.is_loopback() || ip.is_unspecified() {
        None
    } else {
        Some(ip)
    }
}

fn resolve_default_data_dir() -> PathBuf {
    if let Ok(env_dir) = std::env::var("DESKHUB_RELAY_DATA_DIR")
        && !env_dir.trim().is_empty()
    {
        return PathBuf::from(env_dir);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        // 支持将 deskhub-relay.json 直接放在程序同级目录的极简部署方式
        if parent.join("deskhub-relay.json").is_file() {
            return parent.to_path_buf();
        }
        return parent.join("data-relay");
    }
    PathBuf::from("./data-relay")
}

#[cfg(target_os = "windows")]
fn set_console_title(title: &str) {
    use windows::Win32::System::Console::SetConsoleTitleW;
    use windows::core::PCWSTR;
    let w: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let _ = SetConsoleTitleW(PCWSTR(w.as_ptr()));
    }
}

#[cfg(not(target_os = "windows"))]
fn set_console_title(_title: &str) {}

/// Pause before exit on error ONLY when launched directly by double-clicking in Windows Explorer
/// (so the console window doesn't flash and vanish before the user sees the error message).
#[cfg(target_os = "windows")]
fn pause_if_owned_console_on_error() {
    use windows::Win32::System::Console::GetConsoleProcessList;
    let mut pids = [0u32; 4];
    let count = unsafe { GetConsoleProcessList(&mut pids) };
    if count == 1 {
        eprint!("\n按回车键关闭窗口...");
        let mut buf = String::new();
        let _ = std::io::stdin().read_line(&mut buf);
    }
}

#[cfg(not(target_os = "windows"))]
fn pause_if_owned_console_on_error() {}

fn fail_exit(code: i32, msg: &str) -> ! {
    eprintln!("{msg}");
    pause_if_owned_console_on_error();
    std::process::exit(code);
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let mut init_config_only = false;
    let mut print_code_only = false;
    let mut cli_data_dir: Option<PathBuf> = None;
    let mut cli_bind: Option<String> = None;
    let mut cli_port: Option<u16> = None;
    let mut cli_key: Option<String> = None;
    let mut cli_public_url: Option<String> = None;
    let mut cli_node_name: Option<String> = None;
    let mut cli_no_stun = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print_help();
                return;
            }
            "--init-config" => init_config_only = true,
            "--print-code" => print_code_only = true,
            "--bind" => {
                cli_bind = args.next();
            }
            "--port" => {
                if let Some(v) = args.next() {
                    match v.parse::<u16>() {
                        Ok(p) if p > 0 => cli_port = Some(p),
                        _ => fail_exit(2, &format!("无效端口号: {v}")),
                    }
                }
            }
            "--key" => {
                cli_key = args.next();
            }
            "--data-dir" => {
                if let Some(v) = args.next() {
                    cli_data_dir = Some(PathBuf::from(v));
                }
            }
            "--public-url" => {
                cli_public_url = args.next();
            }
            "--name" => {
                cli_node_name = args.next();
            }
            "--no-stun" => {
                cli_no_stun = true;
            }
            other => {
                fail_exit(2, &format!("未知参数: {other}（使用 --help 查看帮助）"));
            }
        }
    }

    let data_dir = cli_data_dir.unwrap_or_else(resolve_default_data_dir);
    let (file_cfg, cfg_path) = match load_or_init_relay_file_config(&data_dir) {
        Ok(res) => res,
        Err(e) => fail_exit(2, &format!("初始化配置文件失败: {e}")),
    };

    // Priority: CLI > Env > deskhub-relay.json > defaults
    let bind_str = cli_bind
        .or_else(|| std::env::var("DESKHUB_RELAY_BIND").ok().filter(|s| !s.trim().is_empty()))
        .unwrap_or(file_cfg.bind);
    let port = cli_port
        .or_else(|| std::env::var("DESKHUB_RELAY_PORT").ok().and_then(|s| s.parse().ok()))
        .unwrap_or(file_cfg.port);
    let raw_key = cli_key
        .or_else(|| std::env::var("DESKHUB_RELAY_KEY").ok().filter(|s| !s.trim().is_empty()))
        .unwrap_or(file_cfg.access_key);
    let access_key = match validate_self_hosted_access_key(Some(&raw_key)) {
        Ok(k) => k,
        Err(e) => fail_exit(2, &format!("访问密钥不符合安全要求: {e}")),
    };
    let public_ws_url = cli_public_url
        .or_else(|| std::env::var("DESKHUB_RELAY_PUBLIC_URL").ok().filter(|s| !s.trim().is_empty()))
        .or_else(|| {
            let trimmed = file_cfg.public_ws_url.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        });
    let node_name = cli_node_name.unwrap_or(file_cfg.node_name);
    let enable_stun = if cli_no_stun { false } else { file_cfg.enable_stun };

    if init_config_only {
        let (_, pubkey_hex) = match load_or_create_node_identity(&data_dir) {
            Ok(v) => v,
            Err(e) => fail_exit(1, &format!("初始化节点密钥失败: {e}")),
        };
        println!("配置文件已就绪: {}", cfg_path.display());
        println!("节点 Ed25519 公钥: {pubkey_hex}");
        println!("访问密钥: {access_key}");
        return;
    }

    let display_url = public_ws_url.clone().unwrap_or_else(|| {
        if let Some(lan_ip) = detect_primary_lan_ip() {
            format!("ws://{lan_ip}:{port}")
        } else {
            format!("ws://<你的服务器IP>:{port}")
        }
    });

    if print_code_only {
        let (_, pubkey_hex) = match load_or_create_node_identity(&data_dir) {
            Ok(v) => v,
            Err(e) => fail_exit(1, &format!("读取节点公钥失败: {e}")),
        };
        let code = encode_relay_import_code(&node_name, &display_url, &access_key, &pubkey_hex);
        println!("{code}");
        return;
    }

    let bind_ip: IpAddr = match bind_str.parse() {
        Ok(ip) => ip,
        Err(e) => fail_exit(2, &format!("无效 --bind 地址 '{bind_str}': {e}")),
    };

    let running = match start_relay(RelayConfig {
        bind_addr: SocketAddr::new(bind_ip, port),
        access_key,
        data_dir: data_dir.clone(),
        enable_stun,
        public_ws_url: public_ws_url.clone(),
    })
    .await
    {
        Ok(r) => r,
        Err(e) => fail_exit(1, &format!("启动 deskhub-relay 失败: {e}")),
    };

    set_console_title(&format!(
        "DeskHub Relay v{RELAY_VERSION} — {} ({})",
        running.local_addr, node_name
    ));

    let import_code = encode_relay_import_code(
        &node_name,
        &display_url,
        &running.access_key,
        &running.server_pubkey_hex,
    );

    println!("================================================================");
    println!("  DeskHub Self-Hosted Relay v{RELAY_VERSION} 已启动");
    println!("  配置文件   : {}", cfg_path.display());
    println!(
        "  监听地址   : {} (TCP WebSocket + {})",
        running.local_addr,
        if enable_stun { "UDP STUN" } else { "STUN 已禁用" }
    );
    println!("  节点地址   : {display_url}");
    println!("  节点公钥   : {}", running.server_pubkey_hex);
    println!("  访问密钥   : {}", running.access_key);
    println!("  导入分享码 : {import_code}");
    println!("  安全提示   : 全程零明文端到端加密转发；直接修改配置文件重启生效");
    println!("================================================================");

    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("received Ctrl+C, shutting down deskhub-relay...");
    let _ = running.shutdown_tx.send(true);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), running.join_handle).await;
}
