//! Pi 架构 AI 会话原子持久化与残缺 tool_calls 自愈（严格遵守红线 #22）。

use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::client::ChatMessage;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedOpsSession {
    pub version: u32,
    pub host_title: String,
    pub current_working_directory: String,
    pub use_native_tools: bool,
    pub context_window_tokens: u32,
    pub was_interrupted: bool,
    pub transcript: Vec<ChatMessage>,
}

/// 红线 #22：清理失去前驱 `assistant(tool_calls)` 的孤儿 `tool` 消息，并自动补齐残缺 `tool_calls` 对应 `tool` 结果槽位，防止下次请求报 HTTP 400。
pub fn repair_orphan_tool_calls(transcript: &mut Vec<ChatMessage>) -> bool {
    let mut repaired = false;
    // 1. 先移除没有对应前驱 assistant.tool_calls 的孤儿 role="tool"（如压缩切割落点导致的孤儿 tool）
    let mut valid_call_ids: HashSet<String> = HashSet::new();
    let mut cleaned: Vec<ChatMessage> = Vec::with_capacity(transcript.len());
    for msg in transcript.drain(..) {
        if msg.role == "assistant" {
            valid_call_ids.clear();
            if let Some(calls) = &msg.tool_calls {
                for c in calls {
                    valid_call_ids.insert(c.id.clone());
                }
            }
            cleaned.push(msg);
        } else if msg.role == "tool" {
            if msg
                .tool_call_id
                .as_ref()
                .is_some_and(|id| valid_call_ids.contains(id))
            {
                cleaned.push(msg);
            } else {
                repaired = true;
            }
        } else {
            valid_call_ids.clear();
            cleaned.push(msg);
        }
    }
    *transcript = cleaned;

    // 2. 再补齐崩溃/中止留下的残缺 assistant(tool_calls) 对应 tool 结果
    let mut i = 0;
    while i < transcript.len() {
        let expected_ids: Vec<String> = match &transcript[i].tool_calls {
            Some(calls) if transcript[i].role == "assistant" && !calls.is_empty() => {
                calls.iter().map(|c| c.id.clone()).collect()
            }
            _ => {
                i += 1;
                continue;
            }
        };

        let mut seen = HashSet::new();
        let mut j = i + 1;
        while j < transcript.len() && transcript[j].role == "tool" {
            if let Some(id) = &transcript[j].tool_call_id {
                seen.insert(id.clone());
            }
            j += 1;
        }

        let missing: Vec<String> = expected_ids
            .into_iter()
            .filter(|id| !seen.contains(id))
            .collect();

        if !missing.is_empty() {
            repaired = true;
            let added = missing.len();
            for (offset, id) in missing.into_iter().enumerate() {
                transcript.insert(
                    j + offset,
                    ChatMessage {
                        role: "tool".into(),
                        content: Some("[操作已由用户中止或上次会话异常退出，未产生工具输出]".into()),
                        tool_calls: None,
                        tool_call_id: Some(id),
                    },
                );
            }
            j += added;
        }
        i = j;
    }
    repaired
}

/// 原子写盘（写临时文件再 rename），防止进程崩溃损坏会话 JSON。
pub fn save_session_atomic(path: &Path, snapshot: &PersistedOpsSession) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let raw = serde_json::to_vec_pretty(snapshot)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    std::fs::write(&tmp, raw)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub fn load_and_repair_session(path: &Path) -> Option<PersistedOpsSession> {
    let raw = std::fs::read_to_string(path).ok()?;
    let mut session: PersistedOpsSession = serde_json::from_str(&raw).ok()?;
    if repair_orphan_tool_calls(&mut session.transcript) {
        session.was_interrupted = true;
        let _ = save_session_atomic(path, &session);
    }
    Some(session)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{AssistantToolCall, ToolFunctionCall};

    #[test]
    fn repairs_incomplete_tool_calls_after_abort_or_crash() {
        let mut msgs = vec![
            ChatMessage { role: "user".into(), content: Some("查一下磁盘".into()), tool_calls: None, tool_call_id: None },
            ChatMessage {
                role: "assistant".into(),
                content: None,
                tool_calls: Some(vec![
                    AssistantToolCall {
                        id: "call_1".into(),
                        call_type: "function".into(),
                        function: ToolFunctionCall { name: "ssh_exec".into(), arguments: r#"{"command":"df -h"}"#.into() },
                    },
                    AssistantToolCall {
                        id: "call_2".into(),
                        call_type: "function".into(),
                        function: ToolFunctionCall { name: "remote_read".into(), arguments: r#"{"path":"/etc/fstab"}"#.into() },
                    },
                ]),
                tool_call_id: None,
            },
            ChatMessage { role: "tool".into(), content: Some("ok".into()), tool_calls: None, tool_call_id: Some("call_1".into()) },
        ];

        assert!(repair_orphan_tool_calls(&mut msgs));
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[3].role, "tool");
        assert_eq!(msgs[3].tool_call_id.as_deref(), Some("call_2"));
        assert!(!repair_orphan_tool_calls(&mut msgs));
    }
}
