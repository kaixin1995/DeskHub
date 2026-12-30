//! OpenAI Chat Completions 兼容流式客户端（严格遵守红线 #21 & #25）。
//! - 非流式（ListModels / TestConnection / Complete）使用整体 60s 超时；
//! - 流式 SSE 严禁设总超时，改为 60s 空闲超时（收到任意 chunk 即自动续期）；
//! - 自动识别上下文超限与不支持原生 tools 的服务商错误，供 Agent 运行时降级/压缩重试。

use std::time::Duration;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::watch;

use crate::{COMPLETE_TOTAL_TIMEOUT, STREAM_IDLE_TIMEOUT, build_streaming_http_client};

#[derive(Debug, Error, Clone)]
pub enum AiClientError {
    #[error("网络/HTTP 错误：{0}")]
    Http(String),
    #[error("模型服务返回错误（HTTP {status}）：{message}")]
    Api {
        status: u16,
        message: String,
        is_context_length_exceeded: bool,
        is_tools_unsupported: bool,
    },
    #[error("流式响应空闲超时（超过 60 秒未收到新数据）")]
    IdleTimeout,
    #[error("请求已取消")]
    Aborted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatCompletionConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub reasoning_effort: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolFunctionCall {
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssistantToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub call_type: String,
    pub function: ToolFunctionCall,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<AssistantToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

#[derive(Debug, Clone)]
pub enum StreamDelta {
    Content(String),
    Reasoning(String),
    ToolCallChunk {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        arguments_delta: Option<String>,
    },
    Usage {
        prompt_tokens: u32,
        completion_tokens: u32,
        total_tokens: u32,
    },
}

pub fn build_chat_request_body(
    cfg: &ChatCompletionConfig,
    messages: &[ChatMessage],
    tools: Option<&[serde_json::Value]>,
    stream: bool,
) -> serde_json::Value {
    let mut body = serde_json::json!({
        "model": cfg.model,
        "messages": messages,
        "stream": stream,
        "temperature": 0.2,
    });
    if stream {
        body["stream_options"] = serde_json::json!({ "include_usage": true });
    }
    if let Some(t) = tools.filter(|slice| !slice.is_empty()) {
        body["tools"] = serde_json::Value::Array(t.to_vec());
        body["tool_choice"] = serde_json::Value::String("auto".into());
    }
    // 红线 #25：reasoning_effort 仅非空时透传
    if let Some(r) = cfg.reasoning_effort.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        body["reasoning_effort"] = serde_json::Value::String(r.to_string());
    }
    body
}

pub fn classify_api_error(status: u16, body: &str) -> AiClientError {
    let lower = body.to_ascii_lowercase();
    let is_context_length_exceeded = lower.contains("context_length_exceeded")
        || lower.contains("maximum context length")
        || lower.contains("too many tokens")
        || lower.contains("context window")
        || lower.contains("token limit");
    let is_tools_unsupported = status == 400
        && (lower.contains("does not support tools")
            || lower.contains("tool_choice")
            || lower.contains("tools is not supported")
            || lower.contains("function calling is not supported")
            || lower.contains("unknown field `tools`")
            || lower.contains("unrecognized request argument supplied: tools"));
    AiClientError::Api {
        status,
        message: body.chars().take(500).collect(),
        is_context_length_exceeded,
        is_tools_unsupported,
    }
}

pub fn parse_sse_data_line(line: &str) -> Vec<StreamDelta> {
    let trimmed = line.trim();
    let Some(json_str) = trimmed.strip_prefix("data:").map(str::trim) else {
        return Vec::new();
    };
    if json_str.is_empty() || json_str == "[DONE]" {
        return Vec::new();
    }
    let Ok(val) = serde_json::from_str::<serde_json::Value>(json_str) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    if let Some(usage) = val.get("usage") {
        let p = usage.get("prompt_tokens").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
        let c = usage.get("completion_tokens").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
        let t = usage.get("total_tokens").and_then(|v| v.as_u64()).unwrap_or((p + c) as u64) as u32;
        if t > 0 {
            out.push(StreamDelta::Usage {
                prompt_tokens: p,
                completion_tokens: c,
                total_tokens: t,
            });
        }
    }

    if let Some(delta) = val
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c0| c0.get("delta"))
    {
        if let Some(r) = delta
            .get("reasoning_content")
            .or_else(|| delta.get("reasoning"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            out.push(StreamDelta::Reasoning(r.to_string()));
        }
        if let Some(c) = delta
            .get("content")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            out.push(StreamDelta::Content(c.to_string()));
        }
        if let Some(tcs) = delta.get("tool_calls").and_then(|v| v.as_array()) {
            for tc in tcs {
                let index = tc.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                let id = tc.get("id").and_then(|v| v.as_str()).map(ToString::to_string);
                let func = tc.get("function");
                let name = func
                    .and_then(|f| f.get("name"))
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string);
                let arguments_delta = func
                    .and_then(|f| f.get("arguments"))
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string);
                out.push(StreamDelta::ToolCallChunk {
                    index,
                    id,
                    name,
                    arguments_delta,
                });
            }
        }
    }
    out
}

/// 拉取 OpenAI 兼容服务商的模型列表（非流式 60s 总超时）。
pub async fn list_models(base_url: &str, api_key: &str) -> Result<Vec<String>, AiClientError> {
    let client = build_streaming_http_client().map_err(|e| AiClientError::Http(e.to_string()))?;
    let endpoint = format!("{}/models", base_url.trim_end_matches('/'));
    let mut req = client.get(&endpoint);
    if !api_key.trim().is_empty() {
        req = req.bearer_auth(api_key.trim());
    }
    let resp = tokio::time::timeout(COMPLETE_TOTAL_TIMEOUT, req.send())
        .await
        .map_err(|_| AiClientError::IdleTimeout)?
        .map_err(|e| AiClientError::Http(e.to_string()))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return Err(classify_api_error(status, &text));
    }
    let val: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| AiClientError::Http(format!("模型列表 JSON 解析失败：{e}")))?;
    let mut models: Vec<String> = val
        .get("data")
        .and_then(|d| d.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.get("id").and_then(|v| v.as_str()).map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default();
    models.sort();
    models.dedup();
    Ok(models)
}

/// 非流式对话补全（60s 总超时，用于连接测试与 80% 摘要压缩）。
pub async fn complete_chat(
    cfg: &ChatCompletionConfig,
    messages: &[ChatMessage],
) -> Result<String, AiClientError> {
    let client = build_streaming_http_client().map_err(|e| AiClientError::Http(e.to_string()))?;
    let endpoint = format!("{}/chat/completions", cfg.base_url.trim_end_matches('/'));
    let body = build_chat_request_body(cfg, messages, None, false);

    let mut req = client.post(&endpoint).json(&body);
    if !cfg.api_key.trim().is_empty() {
        req = req.bearer_auth(cfg.api_key.trim());
    }

    let resp = tokio::time::timeout(COMPLETE_TOTAL_TIMEOUT, req.send())
        .await
        .map_err(|_| AiClientError::IdleTimeout)?
        .map_err(|e| AiClientError::Http(e.to_string()))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return Err(classify_api_error(status, &text));
    }
    let val: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| AiClientError::Http(format!("响应 JSON 解析失败：{e}")))?;
    let content = val
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c0| c0.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    Ok(content)
}

/// 测试 AI 接口连通性（优先短对话验证模型实际可用）。
pub async fn test_connection(cfg: &ChatCompletionConfig) -> Result<String, AiClientError> {
    let reply = complete_chat(
        cfg,
        &[ChatMessage {
            role: "user".into(),
            content: Some("Reply with exactly: OK".into()),
            tool_calls: None,
            tool_call_id: None,
        }],
    )
    .await?;
    Ok(reply.trim().to_string())
}

pub async fn stream_chat_completion<F>(
    cfg: &ChatCompletionConfig,
    messages: &[ChatMessage],
    tools: Option<&[serde_json::Value]>,
    idle_timeout: Option<Duration>,
    on_delta: F,
) -> Result<(), AiClientError>
where
    F: FnMut(StreamDelta),
{
    let (_tx, rx) = watch::channel(false);
    stream_chat_completion_cancellable(cfg, messages, tools, idle_timeout, rx, on_delta).await
}

/// 支持取消信号与 60s 空闲超时续期的流式 SSE 补全（红线 #21）。
pub async fn stream_chat_completion_cancellable<F>(
    cfg: &ChatCompletionConfig,
    messages: &[ChatMessage],
    tools: Option<&[serde_json::Value]>,
    idle_timeout: Option<Duration>,
    mut cancel_rx: watch::Receiver<bool>,
    mut on_delta: F,
) -> Result<(), AiClientError>
where
    F: FnMut(StreamDelta),
{
    if *cancel_rx.borrow() {
        return Err(AiClientError::Aborted);
    }

    let client = build_streaming_http_client().map_err(|e| AiClientError::Http(e.to_string()))?;
    let endpoint = format!("{}/chat/completions", cfg.base_url.trim_end_matches('/'));
    let body = build_chat_request_body(cfg, messages, tools, true);

    let mut req = client.post(&endpoint).json(&body);
    if !cfg.api_key.trim().is_empty() {
        req = req.bearer_auth(cfg.api_key.trim());
    }

    let send_fut = tokio::time::timeout(COMPLETE_TOTAL_TIMEOUT, req.send());
    let resp = tokio::select! {
        res = send_fut => {
            res.map_err(|_| AiClientError::IdleTimeout)?
               .map_err(|e| AiClientError::Http(e.to_string()))?
        }
        _ = cancel_rx.changed() => {
            return Err(AiClientError::Aborted);
        }
    };

    let status = resp.status().as_u16();
    if !resp.status().is_success() {
        let err_body = resp.text().await.unwrap_or_default();
        return Err(classify_api_error(status, &err_body));
    }

    let timeout_dur = idle_timeout.unwrap_or(STREAM_IDLE_TIMEOUT);
    let mut stream = resp.bytes_stream();
    // 按原始字节缓冲，遇到 '\n' (0x0A) 才转 UTF-8，彻底杜绝跨 HTTP 分片中文字符被劈成乱码
    let mut raw_buf: Vec<u8> = Vec::new();

    loop {
        if *cancel_rx.borrow() {
            return Err(AiClientError::Aborted);
        }

        let next = tokio::select! {
            chunk = tokio::time::timeout(timeout_dur, stream.next()) => {
                chunk.map_err(|_| AiClientError::IdleTimeout)?
            }
            _ = cancel_rx.changed() => {
                return Err(AiClientError::Aborted);
            }
        };

        let Some(chunk_res) = next else {
            break;
        };
        let chunk = chunk_res.map_err(|e| AiClientError::Http(e.to_string()))?;
        raw_buf.extend_from_slice(&chunk);

        while let Some(pos) = raw_buf.iter().position(|&b| b == b'\n') {
            let line = String::from_utf8_lossy(&raw_buf[..pos]).into_owned();
            raw_buf.drain(..=pos);
            for delta in parse_sse_data_line(&line) {
                on_delta(delta);
            }
        }
    }

    if !raw_buf.is_empty() {
        let tail = String::from_utf8_lossy(&raw_buf);
        if !tail.trim().is_empty() {
            for delta in parse_sse_data_line(&tail) {
                on_delta(delta);
            }
        }
    }

    Ok(())
}
