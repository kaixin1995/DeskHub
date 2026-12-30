use deskhub_ai::{
    AiClientError, ChatCompletionConfig, ChatMessage, StreamDelta, build_chat_request_body,
    classify_api_error, parse_sse_data_line,
};

#[test]
fn redline_25_reasoning_effort_only_sent_when_non_empty() {
    let msgs = vec![ChatMessage {
        role: "user".into(),
        content: Some("hi".into()),
        tool_calls: None,
        tool_call_id: None,
    }];

    let cfg_empty = ChatCompletionConfig {
        base_url: "https://api.example.com/v1".into(),
        api_key: String::new(),
        model: "deepseek-chat".into(),
        reasoning_effort: Some("   ".into()),
    };
    let body_empty = build_chat_request_body(&cfg_empty, &msgs, None, true);
    assert!(body_empty.get("reasoning_effort").is_none());

    let cfg_set = ChatCompletionConfig {
        reasoning_effort: Some("high".into()),
        ..cfg_empty
    };
    let body_set = build_chat_request_body(&cfg_set, &msgs, None, true);
    assert_eq!(body_set["reasoning_effort"], "high");
}

#[test]
fn redline_25_classifies_tools_unsupported_and_context_exceeded() {
    let err1 = classify_api_error(400, r#"{"error":{"message":"model does not support tools"}}"#);
    match err1 {
        AiClientError::Api {
            is_tools_unsupported,
            is_context_length_exceeded,
            ..
        } => {
            assert!(is_tools_unsupported);
            assert!(!is_context_length_exceeded);
        }
        other => panic!("unexpected {other:?}"),
    }

    let err2 = classify_api_error(400, r#"{"error":{"code":"context_length_exceeded"}}"#);
    match err2 {
        AiClientError::Api {
            is_context_length_exceeded,
            ..
        } => assert!(is_context_length_exceeded),
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn parses_streaming_sse_reasoning_content_tool_calls_and_usage() {
    let line = r#"data: {"choices":[{"delta":{"reasoning_content":"先看磁盘","content":"结果如下","tool_calls":[{"index":0,"id":"call_9","function":{"name":"ssh_exec","arguments":"{\"command\":\"df -h\"}"}}]}}],"usage":{"prompt_tokens":100,"completion_tokens":20,"total_tokens":120}}"#;
    let deltas = parse_sse_data_line(line);
    assert!(deltas.iter().any(|d| matches!(d, StreamDelta::Reasoning(s) if s == "先看磁盘")));
    assert!(deltas.iter().any(|d| matches!(d, StreamDelta::Content(s) if s == "结果如下")));
    assert!(deltas.iter().any(|d| matches!(d, StreamDelta::ToolCallChunk { index: 0, id: Some(id), name: Some(n), .. } if id == "call_9" && n == "ssh_exec")));
    assert!(deltas.iter().any(|d| matches!(d, StreamDelta::Usage { total_tokens: 120, .. })));
    assert!(parse_sse_data_line("data: [DONE]").is_empty());
}
