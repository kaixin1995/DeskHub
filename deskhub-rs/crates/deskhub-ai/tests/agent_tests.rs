use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use deskhub_ai::{
    AgentEvent, AgentEventSink, AiClientError, BoxFuture, ChatCompletionConfig, ChatMessage,
    LlmProvider, OpsAgentRuntime, RemoteExecResult, RemoteExecutor, SafetyMode, StreamDelta,
    stream_chat_completion_cancellable,
};
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::watch;
use uuid::Uuid;

struct MockExecutor {
    files: Mutex<HashMap<String, String>>,
    commands: Mutex<Vec<String>>,
    /// 若设置，则在读取指定路径第二次时模拟外部人员篡改文件内容（测红线 #23 写前漂移）。
    drift_on_second_read: Mutex<Option<(String, String)>>,
    read_counts: Mutex<HashMap<String, usize>>,
}

impl MockExecutor {
    fn new(initial_files: Vec<(&str, &str)>) -> Self {
        let mut map = HashMap::new();
        for (k, v) in initial_files {
            map.insert(k.to_string(), v.to_string());
        }
        Self {
            files: Mutex::new(map),
            commands: Mutex::new(Vec::new()),
            drift_on_second_read: Mutex::new(None),
            read_counts: Mutex::new(HashMap::new()),
        }
    }
}

impl RemoteExecutor for MockExecutor {
    fn exec<'a>(
        &'a self,
        command: &'a str,
        _timeout: Duration,
    ) -> BoxFuture<'a, Result<RemoteExecResult, String>> {
        let cmd = command.to_string();
        Box::pin(async move {
            self.commands.lock().push(cmd.clone());
            Ok(RemoteExecResult {
                exit_code: 0,
                stdout: format!("EXEC_OK:{cmd}\nAPI_KEY=sk-1234567890abcdef12345"),
                stderr: String::new(),
                timed_out: false,
            })
        })
    }

    fn read_file<'a>(&'a self, path: &'a str, _max_bytes: usize) -> BoxFuture<'a, Result<String, String>> {
        let p = path.to_string();
        Box::pin(async move {
            let count = {
                let mut counts = self.read_counts.lock();
                let c = counts.entry(p.clone()).or_insert(0);
                *c += 1;
                *c
            };
            if count == 2
                && let Some((dp, new_body)) = self.drift_on_second_read.lock().clone()
                    && dp == p {
                        self.files.lock().insert(dp, new_body);
                    }
            self.files
                .lock()
                .get(&p)
                .cloned()
                .ok_or_else(|| format!("文件不存在：{p}"))
        })
    }

    fn write_file<'a>(&'a self, path: &'a str, content: &'a str) -> BoxFuture<'a, Result<(), String>> {
        let p = path.to_string();
        let c = content.to_string();
        Box::pin(async move {
            self.files.lock().insert(p, c);
            Ok(())
        })
    }
}

type ScriptStep = Box<dyn Fn(&[ChatMessage], Option<&[serde_json::Value]>) -> Result<Vec<StreamDelta>, AiClientError> + Send + Sync>;

struct ScriptedProvider {
    steps: Mutex<Vec<ScriptStep>>,
    idx: AtomicUsize,
}

impl ScriptedProvider {
    fn new(steps: Vec<ScriptStep>) -> Self {
        Self {
            steps: Mutex::new(steps),
            idx: AtomicUsize::new(0),
        }
    }
}

impl LlmProvider for ScriptedProvider {
    fn stream_chat<'a>(
        &'a self,
        _cfg: &'a ChatCompletionConfig,
        messages: &'a [ChatMessage],
        tools: Option<&'a [serde_json::Value]>,
        _idle_timeout: Option<Duration>,
        _cancel_rx: watch::Receiver<bool>,
        mut on_delta: Box<dyn FnMut(StreamDelta) + Send + 'a>,
    ) -> BoxFuture<'a, Result<(), AiClientError>> {
        let i = self.idx.fetch_add(1, Ordering::SeqCst);
        let res = {
            let steps = self.steps.lock();
            if i < steps.len() {
                (steps[i])(messages, tools)
            } else {
                Ok(vec![StreamDelta::Content("完成。".into())])
            }
        };
        Box::pin(async move {
            let deltas = res?;
            for d in deltas {
                on_delta(d);
            }
            Ok(())
        })
    }

    fn complete<'a>(
        &'a self,
        _cfg: &'a ChatCompletionConfig,
        _messages: &'a [ChatMessage],
    ) -> BoxFuture<'a, Result<String, AiClientError>> {
        Box::pin(async move { Ok("结构化摘要：已完成磁盘与 Nginx 初步排查。".into()) })
    }
}

struct CollectingSink {
    events: Mutex<Vec<AgentEvent>>,
    auto_approve: Option<bool>,
    runtime_ref: Mutex<Option<Arc<OpsAgentRuntime>>>,
}

impl CollectingSink {
    fn new(auto_approve: Option<bool>) -> Self {
        Self {
            events: Mutex::new(Vec::new()),
            auto_approve,
            runtime_ref: Mutex::new(None),
        }
    }
}

impl AgentEventSink for CollectingSink {
    fn on_event(&self, event: AgentEvent) {
        if let AgentEvent::ApprovalRequired { ref request, .. } = event
            && let Some(decision) = self.auto_approve
                && let Some(rt) = self.runtime_ref.lock().clone() {
                    rt.resolve_approval(request.approval_id, decision);
                }
        self.events.lock().push(event);
    }
}

fn dummy_cfg() -> ChatCompletionConfig {
    ChatCompletionConfig {
        base_url: "http://127.0.0.1:1/v1".into(),
        api_key: "sk-test".into(),
        model: "test-model".into(),
        reasoning_effort: None,
    }
}

#[tokio::test]
async fn redline_21_streaming_sse_renews_idle_timeout_and_fails_only_when_stalled() {
    // 1. 持续推送 5 块（每块间隔 70ms，总时长 350ms > 180ms 空闲超时）必须成功不中断
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut req_buf = [0u8; 2048];
        let _ = sock.read(&mut req_buf).await;
        let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
        sock.write_all(header.as_bytes()).await.unwrap();
        for n in 0..5 {
            tokio::time::sleep(Duration::from_millis(70)).await;
            let body = format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"p{n}\"}}}}]}}\n\n");
            let chunk = format!("{:x}\r\n{}\r\n", body.len(), body);
            sock.write_all(chunk.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();
        }
        let done = "data: [DONE]\n\n";
        let end_chunk = format!("{:x}\r\n{}\r\n0\r\n\r\n", done.len(), done);
        sock.write_all(end_chunk.as_bytes()).await.unwrap();
    });

    let cfg = ChatCompletionConfig {
        base_url: format!("http://{addr}/v1"),
        api_key: String::new(),
        model: "m".into(),
        reasoning_effort: None,
    };
    let (_tx, rx) = watch::channel(false);
    let mut got = String::new();
    stream_chat_completion_cancellable(
        &cfg,
        &[ChatMessage {
            role: "user".into(),
            content: Some("hi".into()),
            tool_calls: None,
            tool_call_id: None,
        }],
        None,
        Some(Duration::from_millis(220)),
        rx,
        |d| {
            if let StreamDelta::Content(c) = d {
                got.push_str(&c);
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(got, "p0p1p2p3p4");

    // 2. 卡住超过 150ms 无任何数据必须触发 IdleTimeout
    let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = listener2.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut sock, _) = listener2.accept().await.unwrap();
        let mut req_buf = [0u8; 2048];
        let _ = sock.read(&mut req_buf).await;
        let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
        sock.write_all(header.as_bytes()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
    });
    let cfg2 = ChatCompletionConfig {
        base_url: format!("http://{addr2}/v1"),
        ..cfg
    };
    let (_tx2, rx2) = watch::channel(false);
    let err = stream_chat_completion_cancellable(&cfg2, &[], None, Some(Duration::from_millis(150)), rx2, |_| {})
        .await
        .unwrap_err();
    assert!(matches!(err, AiClientError::IdleTimeout));
}

#[tokio::test]
async fn redline_23_remote_edit_approval_rollback_and_drift_guard() {
    let exec = Arc::new(MockExecutor::new(vec![(
        "/etc/nginx/nginx.conf",
        "worker_processes 1;\nworker_connections 1024;\n",
    )]));
    let provider = Arc::new(ScriptedProvider::new(vec![
        Box::new(|_, _| {
            Ok(vec![StreamDelta::ToolCallChunk {
                index: 0,
                id: Some("call_edit_1".into()),
                name: Some("remote_edit".into()),
                arguments_delta: Some(
                    r#"{"path":"/etc/nginx/nginx.conf","old_snippet":"worker_processes 1;","new_snippet":"worker_processes auto;"}"#.into(),
                ),
            }])
        }),
        Box::new(|msgs, _| {
            assert!(msgs.iter().any(|m| m.role == "tool" && m.content.as_deref().unwrap_or("").contains("编辑成功")));
            Ok(vec![StreamDelta::Content("已修改 worker_processes 为 auto。".into())])
        }),
    ]));
    let sink = Arc::new(CollectingSink::new(Some(true)));
    let rt = Arc::new(OpsAgentRuntime::new(
        "WEB-01".into(),
        "/etc/nginx".into(),
        64000,
        None,
        vec![],
        provider,
        exec.clone(),
        sink.clone(),
    ));
    *sink.runtime_ref.lock() = Some(rt.clone());

    let reply = rt.run_turn(&dummy_cfg(), "优化 nginx worker".into(), None).await.unwrap();
    assert!(reply.contains("auto"));
    assert_eq!(
        exec.files.lock().get("/etc/nginx/nginx.conf").unwrap(),
        "worker_processes auto;\nworker_connections 1024;\n"
    );

    // 验证一键回滚
    let rb = rt.rollbacks();
    assert_eq!(rb.len(), 1);
    rt.rollback_edit(rb[0].id).await.unwrap();
    assert_eq!(
        exec.files.lock().get("/etc/nginx/nginx.conf").unwrap(),
        "worker_processes 1;\nworker_connections 1024;\n"
    );

    // 模拟审批期间外部篡改导致写前漂移阻断（红线 #23）
    *exec.drift_on_second_read.lock() = Some((
        "/etc/nginx/nginx.conf".into(),
        "worker_processes 8;\nworker_connections 1024;\n".into(),
    ));
    exec.read_counts.lock().clear();
    let provider_drift = Arc::new(ScriptedProvider::new(vec![
        Box::new(|_, _| {
            Ok(vec![StreamDelta::ToolCallChunk {
                index: 0,
                id: Some("call_drift".into()),
                name: Some("remote_edit".into()),
                arguments_delta: Some(
                    r#"{"path":"/etc/nginx/nginx.conf","old_snippet":"worker_processes 1;","new_snippet":"worker_processes auto;"}"#.into(),
                ),
            }])
        }),
        Box::new(|msgs, _| {
            let tool_msg = msgs.iter().rev().find(|m| m.role == "tool").unwrap();
            assert!(tool_msg.content.as_deref().unwrap_or("").contains("哈希漂移"));
            Ok(vec![StreamDelta::Content("检测到外部修改，已中止覆盖。".into())])
        }),
    ]));
    let sink2 = Arc::new(CollectingSink::new(Some(true)));
    let rt2 = Arc::new(OpsAgentRuntime::new(
        "WEB-01".into(),
        "/etc/nginx".into(),
        64000,
        None,
        vec![],
        provider_drift,
        exec.clone(),
        sink2.clone(),
    ));
    *sink2.runtime_ref.lock() = Some(rt2.clone());
    let _ = rt2.run_turn(&dummy_cfg(), "再次修改".into(), None).await.unwrap();
    // 确认没有覆盖外部人员的 8
    assert!(exec.files.lock().get("/etc/nginx/nginx.conf").unwrap().contains("worker_processes 8;"));
}

#[tokio::test]
async fn redline_16_22_24_25_danger_abort_compaction_and_tools_fallback() {
    let dir = std::env::temp_dir().join(format!("deskhub-ai-agent-{}", Uuid::new_v4()));
    let session_file = dir.join("ops-session.json");
    let exec = Arc::new(MockExecutor::new(vec![]));

    // 1. 首次请求返回 tools 不支持 -> 自动降级 ```run 模式 + 双向脱敏（红线 #24/#25）
    let provider = Arc::new(ScriptedProvider::new(vec![
        Box::new(|_, tools| {
            assert!(tools.is_some());
            Err(AiClientError::Api {
                status: 400,
                message: "Model does not support tools".into(),
                is_context_length_exceeded: false,
                is_tools_unsupported: true,
            })
        }),
        Box::new(|_, tools| {
            assert!(tools.is_none());
            Ok(vec![StreamDelta::Content("```run\ndf -h\n```".into())])
        }),
        Box::new(|msgs, _| {
            // 校验远端输出的 sk-... 已脱敏且带防注入隔离标签
            let last_user = msgs.last().unwrap().content.as_deref().unwrap_or("");
            assert!(last_user.contains("<untrusted_remote_output"));
            assert!(!last_user.contains("sk-1234567890abcdef12345"));
            Ok(vec![StreamDelta::Content("磁盘正常。".into())])
        }),
    ]));

    let sink = Arc::new(CollectingSink::new(Some(true)));
    let rt = Arc::new(OpsAgentRuntime::new(
        "APP-LINUX".into(),
        "/".into(),
        4096,
        Some(session_file.clone()),
        vec![],
        provider,
        exec.clone(),
        sink.clone(),
    ));
    *sink.runtime_ref.lock() = Some(rt.clone());
    let reply = rt.run_turn(&dummy_cfg(), "看下磁盘".into(), None).await.unwrap();
    assert_eq!(reply, "磁盘正常。");
    assert!(!rt.snapshot().use_native_tools);
    assert!(session_file.exists());

    // 2. 高危命令在 Autonomous 模式下仍然必须弹审批，拒绝后绝不执行（红线 #16）
    let exec2 = Arc::new(MockExecutor::new(vec![]));
    let provider2 = Arc::new(ScriptedProvider::new(vec![
        Box::new(|_, _| {
            Ok(vec![StreamDelta::ToolCallChunk {
                index: 0,
                id: Some("call_rm".into()),
                name: Some("ssh_exec".into()),
                arguments_delta: Some(r#"{"command":"rm -rf /tmp/prod"}"#.into()),
            }])
        }),
        Box::new(|msgs, _| {
            let tool_msg = msgs.iter().rev().find(|m| m.role == "tool").unwrap();
            assert!(tool_msg.content.as_deref().unwrap_or("").contains("拒绝"));
            Ok(vec![StreamDelta::Content("已取消删除。".into())])
        }),
    ]));
    let sink_deny = Arc::new(CollectingSink::new(Some(false)));
    let rt_auto = Arc::new(OpsAgentRuntime::new(
        "APP-LINUX".into(),
        "/".into(),
        4096,
        None,
        vec![],
        provider2,
        exec2.clone(),
        sink_deny.clone(),
    ));
    *sink_deny.runtime_ref.lock() = Some(rt_auto.clone());
    rt_auto.set_safety_mode(SafetyMode::Autonomous);
    let _ = rt_auto.run_turn(&dummy_cfg(), "清理目录".into(), None).await.unwrap();
    assert!(exec2.commands.lock().is_empty(), "denied critical command must never execute");

    // 3. 验证 80% 上下文自动压缩触发（红线 #25）
    let big_text = "日志分析数据 ".repeat(1500);
    let provider_compact = Arc::new(ScriptedProvider::new(vec![
        Box::new(move |_, _| Ok(vec![StreamDelta::Content(big_text.clone())])),
        Box::new(|_, _| Ok(vec![StreamDelta::Content("第二轮".into())])),
        Box::new(|_, _| Ok(vec![StreamDelta::Content("第三轮".into())])),
        Box::new(|_, _| Ok(vec![StreamDelta::Content("第四轮".into())])),
    ]));
    let sink_cmp = Arc::new(CollectingSink::new(Some(true)));
    let rt_cmp = Arc::new(OpsAgentRuntime::new(
        "CMP".into(),
        "/".into(),
        4096,
        None,
        vec![],
        provider_compact,
        exec.clone(),
        sink_cmp.clone(),
    ));
    for n in 0..4 {
        let _ = rt_cmp.run_turn(&dummy_cfg(), format!("问题 {n}"), None).await.unwrap();
    }
    assert!(
        sink_cmp
            .events
            .lock()
            .iter()
            .any(|e| matches!(e, AgentEvent::ContextCompacted { .. })),
        "80% context compaction should trigger on oversized history"
    );

    let report = rt.export_markdown_report();
    assert!(report.contains("DeskHub AI 运维诊断报告"));
    assert!(!report.contains("sk-1234567890abcdef12345"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn readonly_shell_command_blocks_chaining_subshells_redirection_and_mutating_flags() {
    use deskhub_ai::is_readonly_shell_command;

    // 允许的安全只读命令与纯只读管道
    assert!(is_readonly_shell_command("ps aux | grep nginx | head -n 5"));
    assert!(is_readonly_shell_command("ip -br a"));
    assert!(is_readonly_shell_command("find /var/log -name '*.log' | head -n 20"));
    assert!(is_readonly_shell_command("systemctl status nginx"));

    // 严禁语句拼接、命令替换、重定向、后台执行或带副作用参数的命令
    assert!(!is_readonly_shell_command("ls; rm -rf /tmp/x"));
    assert!(!is_readonly_shell_command("ls && touch /tmp/pwn"));
    assert!(!is_readonly_shell_command("ls || reboot"));
    assert!(!is_readonly_shell_command("echo $(whoami)"));
    assert!(!is_readonly_shell_command("ls `id`"));
    assert!(!is_readonly_shell_command("cat /etc/hosts > /tmp/out"));
    assert!(!is_readonly_shell_command("find /tmp -name '*.log' -delete"));
    assert!(!is_readonly_shell_command("find /tmp -exec rm {} +"));
    assert!(!is_readonly_shell_command("ip addr add 10.0.0.2/24 dev eth0"));
    assert!(!is_readonly_shell_command("ls | sh"));
}
