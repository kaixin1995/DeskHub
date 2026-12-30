use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

use deskhub_relay::{
    RELAY_VERSION, RelayConfig, encode_relay_import_code, load_or_create_access_key, start_relay,
};
use kuku_proto::RELAY_DEFAULT_NODE_PORT;

fn print_help() {
    println!(
        "DeskHub Self-Hosted Relay v{RELAY_VERSION} (KRP 自建中继与 P2P 穿透节点)\n\n\
         用法:\n  \
           deskhub-relay [选项]\n\n\
         选项:\n  \
           --bind <IP>           监听地址 (默认 0.0.0.0，可用环境变量 DESKHUB_RELAY_BIND)\n  \
           --port <PORT>         监听 TCP/UDP 端口 (默认 {RELAY_DEFAULT_NODE_PORT}，可用 DESKHUB_RELAY_PORT)\n  \
           --key <ACCESS_KEY>    连接访问密钥 (>= 8 位，可用 DESKHUB_RELAY_KEY；留空首次自动生成)\n  \
           --data-dir <DIR>      持久化目录 (默认 ./data-relay，保存节点 Ed25519 公钥与密钥)\n  \
           --public-url <URL>    对外访问地址 (例如 ws://your-ip:{RELAY_DEFAULT_NODE_PORT}，用于生成导入分享码)\n  \
           --no-stun             关闭内置 UDP STUN 反射服务\n  \
           -h, --help            显示此帮助信息"
    );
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

    let mut bind_str = std::env::var("DESKHUB_RELAY_BIND").unwrap_or_else(|_| "0.0.0.0".into());
    let mut port: u16 = std::env::var("DESKHUB_RELAY_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(RELAY_DEFAULT_NODE_PORT);
    let mut explicit_key = std::env::var("DESKHUB_RELAY_KEY")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let mut data_dir = std::env::var("DESKHUB_RELAY_DATA_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.join("data-relay")))
                .unwrap_or_else(|| PathBuf::from("./data-relay"))
        });
    let mut public_ws_url = std::env::var("DESKHUB_RELAY_PUBLIC_URL")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let mut enable_stun = true;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print_help();
                return;
            }
            "--bind" => {
                if let Some(v) = args.next() {
                    bind_str = v;
                }
            }
            "--port" => {
                if let Some(v) = args.next() {
                    match v.parse::<u16>() {
                        Ok(p) if p > 0 => port = p,
                        _ => {
                            eprintln!("无效端口号: {v}");
                            std::process::exit(2);
                        }
                    }
                }
            }
            "--key" => {
                explicit_key = args.next();
            }
            "--data-dir" => {
                if let Some(v) = args.next() {
                    data_dir = PathBuf::from(v);
                }
            }
            "--public-url" => {
                public_ws_url = args.next();
            }
            "--no-stun" => {
                enable_stun = false;
            }
            other => {
                eprintln!("未知参数: {other}（使用 --help 查看帮助）");
                std::process::exit(2);
            }
        }
    }

    let bind_ip: IpAddr = match bind_str.parse() {
        Ok(ip) => ip,
        Err(e) => {
            eprintln!("无效 --bind 地址 '{bind_str}': {e}");
            std::process::exit(2);
        }
    };
    let access_key = match load_or_create_access_key(&data_dir, explicit_key.as_deref()) {
        Ok(k) => k,
        Err(e) => {
            eprintln!("初始化访问密钥失败: {e}");
            std::process::exit(2);
        }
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
        Err(e) => {
            eprintln!("启动 deskhub-relay 失败: {e}");
            std::process::exit(1);
        }
    };

    println!("============================================================");
    println!("  DeskHub Self-Hosted Relay v{RELAY_VERSION} 已启动");
    println!("  监听地址   : {} (TCP WebSocket + {})", running.local_addr, if enable_stun { "UDP STUN" } else { "STUN 已禁用" });
    println!("  数据目录   : {}", data_dir.display());
    println!("  节点公钥   : {}", running.server_pubkey_hex);
    println!("  访问密钥   : {}", running.access_key);
    let display_url = public_ws_url.unwrap_or_else(|| format!("ws://<你的服务器IP>:{}", running.local_addr.port()));
    println!("  节点地址   : {display_url}");
    let import_code = encode_relay_import_code(
        "DeskHub 自建中继",
        &display_url,
        &running.access_key,
        &running.server_pubkey_hex,
    );
    println!("  导入分享码 : {import_code}");
    println!("  安全提示   : 全程零明文端到端加密转发，未携带正确密钥的连接一律拒绝");
    println!("============================================================");

    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("received Ctrl+C, shutting down deskhub-relay...");
    let _ = running.shutdown_tx.send(true);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), running.join_handle).await;
}
