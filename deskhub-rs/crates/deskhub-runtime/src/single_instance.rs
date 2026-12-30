//! Windows 命名管道单实例守护（`\\.\pipe\DeskHub.SingleInstance.v1`）与命令行/深链协议解析。
//! 支持 `--connect <目标>`、`--goto <目标>`、`deskhub://connect/<目标>`、`deskhub://goto/<目标>`。

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub const DEFAULT_PIPE_NAME: &str = r"\\.\pipe\DeskHub.SingleInstance.v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
pub enum LaunchIntent {
    ActivateOnly,
    Connect { target: String },
    Goto { target: String },
}

/// 解析进程启动参数或二次实例转发过来的命令行参数列表（跳过 argv[0]）。
pub fn parse_launch_args<S: AsRef<str>>(args: &[S]) -> LaunchIntent {
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_ref().trim();
        if let Some(rest) = a.strip_prefix("deskhub://") {
            let trimmed = rest.trim_matches('/');
            if let Some(target) = trimmed.strip_prefix("connect/") {
                if !target.is_empty() {
                    return LaunchIntent::Connect {
                        target: percent_decode_basic(target),
                    };
                }
            } else if let Some(target) = trimmed.strip_prefix("goto/")
                && !target.is_empty() {
                    return LaunchIntent::Goto {
                        target: percent_decode_basic(target),
                    };
                }
        } else if a == "--connect" && i + 1 < args.len() {
            let t = args[i + 1].as_ref().trim();
            if !t.is_empty() {
                return LaunchIntent::Connect {
                    target: t.to_string(),
                };
            }
            i += 2;
            continue;
        } else if let Some(t) = a.strip_prefix("--connect=") {
            if !t.trim().is_empty() {
                return LaunchIntent::Connect {
                    target: t.trim().to_string(),
                };
            }
        } else if a == "--goto" && i + 1 < args.len() {
            let t = args[i + 1].as_ref().trim();
            if !t.is_empty() {
                return LaunchIntent::Goto {
                    target: t.to_string(),
                };
            }
            i += 2;
            continue;
        } else if let Some(t) = a.strip_prefix("--goto=")
            && !t.trim().is_empty() {
                return LaunchIntent::Goto {
                    target: t.trim().to_string(),
                };
            }
        i += 1;
    }
    LaunchIntent::ActivateOnly
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_basic(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 尝试将命令行意图转发到已运行的 DeskHub 主实例。
/// 返回 `true` 表示主实例存在并已接收命令，当前二次启动进程应直接退出。
#[cfg(windows)]
pub async fn try_forward_to_primary(pipe_name: &str, intent: &LaunchIntent) -> bool {
    use tokio::net::windows::named_pipe::ClientOptions;

    const ERROR_PIPE_BUSY: i32 = 231;
    let mut client = None;
    for attempt in 0..8 {
        match ClientOptions::new().open(pipe_name) {
            Ok(c) => {
                client = Some(c);
                break;
            }
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && attempt < 7 => {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            Err(_) => return false,
        }
    }
    let Some(mut client) = client else {
        return false;
    };
    let Ok(payload) = serde_json::to_vec(intent) else {
        return false;
    };
    if client.write_all(&payload).await.is_err() {
        return false;
    }
    let _ = client.flush().await;
    true
}

/// 在主实例内启动 Windows 命名管道监听，接收后续二次启动转发的激活/连接意图。
#[cfg(windows)]
pub fn spawn_single_instance_listener<F>(pipe_name: String, on_intent: F)
where
    F: Fn(LaunchIntent) + Send + Sync + 'static,
{
    use std::sync::Arc;
    use tokio::net::windows::named_pipe::ServerOptions;

    let callback = Arc::new(on_intent);
    tokio::spawn(async move {
        let mut server = match ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe_name)
        {
            Ok(s) => s,
            Err(_) => return,
        };
        loop {
            if server.connect().await.is_err() {
                match ServerOptions::new().create(&pipe_name) {
                    Ok(next) => {
                        server = next;
                        continue;
                    }
                    Err(_) => break,
                }
            }
            let connected = server;
            // 立即创建下一个命名管道监听实例，彻底消除并发二次启动的窗口间隙
            server = match ServerOptions::new().create(&pipe_name) {
                Ok(next) => next,
                Err(_) => {
                    let cb = callback.clone();
                    tokio::spawn(async move {
                        handle_pipe_client(connected, cb).await;
                    });
                    break;
                }
            };
            let cb = callback.clone();
            tokio::spawn(async move {
                handle_pipe_client(connected, cb).await;
            });
        }
    });
}

#[cfg(windows)]
async fn handle_pipe_client<F>(
    server: tokio::net::windows::named_pipe::NamedPipeServer,
    on_intent: std::sync::Arc<F>,
) where
    F: Fn(LaunchIntent) + Send + Sync + 'static,
{
    let mut limited = server.take(64 * 1024);
    let mut buf = Vec::new();
    let read_res = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        limited.read_to_end(&mut buf),
    )
    .await;
    if let Ok(Ok(_)) = read_res
        && !buf.is_empty()
        && let Ok(intent) = serde_json::from_slice::<LaunchIntent>(&buf)
    {
        on_intent(intent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cli_flags_and_deep_links() {
        assert_eq!(
            parse_launch_args(&["--connect", "10.0.0.5"]),
            LaunchIntent::Connect {
                target: "10.0.0.5".into()
            }
        );
        assert_eq!(
            parse_launch_args(&["--goto=APP-01"]),
            LaunchIntent::Goto {
                target: "APP-01".into()
            }
        );
        assert_eq!(
            parse_launch_args(&["deskhub://connect/WEB%2001"]),
            LaunchIntent::Connect {
                target: "WEB 01".into()
            }
        );
        // 含非 ASCII 字符紧跟在 '%' 后绝不可因 UTF-8 字符边界切片 panic
        assert_eq!(
            parse_launch_args(&["deskhub://connect/100%测试"]),
            LaunchIntent::Connect {
                target: "100%测试".into()
            }
        );
        assert_eq!(
            parse_launch_args(&["deskhub://connect/%E4%B8%AD%E6%96%87"]),
            LaunchIntent::Connect {
                target: "中文".into()
            }
        );
        assert_eq!(parse_launch_args::<&str>(&[]), LaunchIntent::ActivateOnly);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn named_pipe_forwards_launch_intent_to_primary() {
        let pipe = format!(r"\\.\pipe\DeskHub.TestPipe.{}", uuid::Uuid::new_v4().simple());
        let (tx, rx) = tokio::sync::oneshot::channel();
        let tx_cell = std::sync::Arc::new(parking_lot::Mutex::new(Some(tx)));
        spawn_single_instance_listener(pipe.clone(), move |intent| {
            if let Some(s) = tx_cell.lock().take() {
                let _ = s.send(intent);
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        let sent = try_forward_to_primary(
            &pipe,
            &LaunchIntent::Connect {
                target: "192.168.1.10".into(),
            },
        )
        .await;
        assert!(sent);
        let received = tokio::time::timeout(std::time::Duration::from_secs(2), rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            received,
            LaunchIntent::Connect {
                target: "192.168.1.10".into()
            }
        );
    }
}
