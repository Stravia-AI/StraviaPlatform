use super::*;

#[test]
fn omitted_output_token_limits_are_only_filled_for_required_protocols() {
    let protocols = [
        (
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            json!({"model": "model", "messages": [{"role": "user", "content": "hello"}]}),
            "/max_tokens",
        ),
        (
            OPEN_RESPONSES_2026_04_24,
            json!({"model": "model", "input": "hello"}),
            "/max_output_tokens",
        ),
        (
            ANTHROPIC_MESSAGES_2023_06_01,
            json!({"model": "model", "messages": [{"role": "user", "content": "hello"}]}),
            "/max_tokens",
        ),
        (
            GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
            json!({"model": "model", "contents": [{"role": "user", "parts": [{"text": "hello"}]}]}),
            "/generationConfig/maxOutputTokens",
        ),
    ];

    for (ingress, body, _) in &protocols {
        for (egress, _, limit_pointer) in &protocols {
            let pair = ProtocolTransform::global().bind(*ingress, *egress).unwrap();
            let request = pair.decode_request(body.clone()).unwrap();
            let encoded = pair.encode_request(request).unwrap();
            if *egress == ANTHROPIC_MESSAGES_2023_06_01 {
                assert_eq!(
                    encoded.body.pointer(limit_pointer),
                    Some(&json!(64_000)),
                    "{ingress} -> {egress} must satisfy the required output limit"
                );
            } else {
                assert!(
                    encoded.body.pointer(limit_pointer).is_none(),
                    "{ingress} -> {egress} synthesized an optional output token limit: {}",
                    encoded.body
                );
            }
        }
    }
}

#[test]
fn openai_to_anthropic_thinking_blocks() {
    let mut resp = IrAiResponse::new("msg_1", "minimax-m2.7");
    resp.push_reasoning("reasoning summary", None);
    resp.push_output_text("hello");
    resp.stop_reason = Some("stop".to_string());
    resp.usage = Usage {
        prompt_tokens: 10,
        completion_tokens: 20,
        ..Usage::default()
    };

    let out = AnthropicResponseFormatter.format_response(&resp);
    let content = out
        .get("content")
        .and_then(|v| v.as_array())
        .expect("content should be array");
    assert_eq!(
        content[0].get("type").and_then(|v| v.as_str()),
        Some("thinking")
    );
    assert_eq!(
        content[0].get("thinking").and_then(|v| v.as_str()),
        Some("reasoning summary")
    );
}
#[test]
fn anthropic_encoder_replays_reasoning_extra_as_thinking_block() {
    for signature in [None, Some("opaque-signature")] {
        let mut extra = serde_json::Map::new();
        extra.insert(
            "reasoning_content".to_string(),
            serde_json::Value::String("I should run a shell command.".to_string()),
        );
        if let Some(signature) = signature {
            extra.insert(
                "reasoning_signature".to_string(),
                serde_json::Value::String(signature.to_string()),
            );
        }

        let messages = vec![AiItem {
            role: IrRole::Assistant,
            content: IrMessageContent::Text("".to_string().into()),
            tool_calls: Some(vec![ToolCall {
                id: ("call_1".to_string()).into(),
                name: "exec_command".to_string(),
                arguments: "{\"cmd\":\"echo hello\"}".to_string(),
                format: Default::default(),
            }]),
            tool_call_id: None,
            meta: Some(
                stravia_runtime_contract::protocol::ir::AiItemMetadata::boxed(
                    serde_json::Value::Object(extra),
                ),
            ),
        }];
        let mut req = AiRequest::new("deepseek-v4-flash", messages);
        req.stream = StreamConfig {
            enabled: false,
            include_usage: false,
        };
        req.meta.source_protocol = Some(OPEN_RESPONSES_2026_04_24);

        let (body, _) = AnthropicEncoder
            .encode_request(req)
            .expect("encode anthropic body");
        let blocks = body["messages"][0]["content"]
            .as_array()
            .expect("assistant content blocks");

        match signature {
            // 有签名的明文原生回放为 thinking 块。
            Some(signature) => {
                assert_eq!(blocks[0]["type"].as_str(), Some("thinking"));
                assert_eq!(
                    blocks[0]["thinking"].as_str(),
                    Some("I should run a shell command.")
                );
                assert_eq!(blocks[0]["signature"].as_str(), Some(signature));
            }
            // Anthropic 拒绝无签名 thinking：明文降级为 text 块。
            None => {
                assert_eq!(blocks[0]["type"].as_str(), Some("text"));
                assert_eq!(
                    blocks[0]["text"].as_str(),
                    Some("I should run a shell command.")
                );
            }
        }
        assert_eq!(blocks[1]["type"].as_str(), Some("tool_use"));
    }
}
#[test]
fn openai_formatter_sets_tool_calls_finish_reason_when_tool_calls_present() {
    let mut resp = IrAiResponse::new("gen_1", "gemini-2.5-flash");
    resp.extend_tool_calls(vec![ToolCall {
        id: ("call_1".to_string()).into(),
        name: "bash".to_string(),
        arguments: "{\"command\":\"ls\"}".to_string(),
        format: Default::default(),
    }]);
    resp.stop_reason = Some("stop".to_string());
    resp.usage = Usage {
        prompt_tokens: 44,
        completion_tokens: 13,
        ..Usage::default()
    };

    let out =
        crate::codec::openai::compatible::stream::OpenAIResponseFormatter.format_response(&resp);
    let finish_reason = out
        .get("choices")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .and_then(|c| c.get("finish_reason"))
        .and_then(|v| v.as_str());
    assert_eq!(finish_reason, Some("tool_calls"));
}
#[test]
fn openai_stream_formatter_sets_tool_calls_finish_reason_when_tool_calls_seen() {
    let mut fmt = OpenAIStreamFormatter::new();
    let ai_deltas = vec![
        IrStreamDelta::MessageStart {
            id: "gen_1".to_string(),
            model: "gemini-2.5-flash".to_string(),
        },
        IrStreamDelta::ToolCallStart {
            index: 0,
            id: "call_1".to_string(),
            name: "bash".to_string(),
            format: Default::default(),
        },
        IrStreamDelta::ToolCallDelta {
            index: 0,
            arguments: "{\"command\":\"ls\"}".to_string(),
        },
        IrStreamDelta::Done {
            stop_reason: "stop".to_string(),
        },
    ];
    let events = fmt.format_deltas(&ai_deltas);
    let last_json = events
        .iter()
        .filter_map(|e| serde_json::from_str::<serde_json::Value>(&e.data).ok())
        .next_back()
        .expect("has final json");
    let finish_reason = last_json
        .get("choices")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .and_then(|c| c.get("finish_reason"))
        .and_then(|v| v.as_str());
    assert_eq!(finish_reason, Some("tool_calls"));
}
#[test]
fn anthropic_tool_result_decodes_to_tool_role() {
    let body = serde_json::json!({
        "model": "claude-sonnet",
        "max_tokens": 1024,
        "messages": [
            {
                "role": "assistant",
                "content": [
                    {
                        "type": "tool_use",
                        "id": "call_abc",
                        "name": "read_file",
                        "input": {"path": "Cargo.toml"}
                    }
                ]
            },
            {
                "role": "user",
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "call_abc",
                        "content": {"ok": true}
                    }
                ]
            }
        ]
    });

    let req = AnthropicDecoder
        .decode_request(body)
        .expect("decode anthropic request");
    assert_eq!(req.items.len(), 2);
    assert_eq!(req.items[1].role, IrRole::Tool);
    assert_eq!(req.items[1].tool_call_id.as_deref(), Some("call_abc"));
}
#[test]
fn anthropic_multi_tool_result_decodes_to_multiple_tool_messages() {
    let body = serde_json::json!({
        "model": "claude-sonnet",
        "max_tokens": 1024,
        "messages": [
            {
                "role": "assistant",
                "content": [
                    { "type": "tool_use", "id": "call_a", "name": "read_file", "input": {"path":"a"} },
                    { "type": "tool_use", "id": "call_b", "name": "read_file", "input": {"path":"b"} }
                ]
            },
            {
                "role": "user",
                "content": [
                    { "type": "tool_result", "tool_use_id": "call_a", "content": {"ok": true} },
                    { "type": "tool_result", "tool_use_id": "call_b", "content": {"ok": true} }
                ]
            }
        ]
    });
    let req = AnthropicDecoder
        .decode_request(body)
        .expect("decode anthropic request");
    assert_eq!(req.items.len(), 3);
    assert_eq!(req.items[1].role, IrRole::Tool);
    assert_eq!(req.items[2].role, IrRole::Tool);
    assert_eq!(req.items[1].tool_call_id.as_deref(), Some("call_a"));
    assert_eq!(req.items[2].tool_call_id.as_deref(), Some("call_b"));
}
#[test]
fn anthropic_thinking_block_round_trips_with_signature() {
    let body = serde_json::json!({
        "model": "claude-sonnet",
        "max_tokens": 1024,
        "messages": [{
            "role": "assistant",
            "content": [
                {
                    "type": "thinking",
                    "thinking": "review prior tool output",
                    "signature": "sig_123"
                },
                {
                    "type": "text",
                    "text": "Ready."
                }
            ]
        }]
    });

    let req = AnthropicDecoder
        .decode_request(body)
        .expect("decode anthropic request");
    let IrMessageContent::Blocks(blocks) = &req.items[0].content else {
        panic!("thinking must remain a structured block");
    };
    assert!(matches!(
        &blocks[0],
        IrContentBlock::Thinking { thinking, signature }
            if thinking == "review prior tool output" && signature.as_deref() == Some("sig_123")
    ));

    let (encoded, _) = AnthropicEncoder
        .encode_request(req)
        .expect("encode anthropic request");
    let block = encoded
        .get("messages")
        .and_then(|v| v.as_array())
        .and_then(|messages| messages.first())
        .and_then(|message| message.get("content"))
        .and_then(|content| content.as_array())
        .and_then(|content| content.first())
        .expect("first content block");
    assert_eq!(block.get("type").and_then(|v| v.as_str()), Some("thinking"));
    assert_eq!(
        block.get("thinking").and_then(|v| v.as_str()),
        Some("review prior tool output")
    );
    assert_eq!(
        block.get("signature").and_then(|v| v.as_str()),
        Some("sig_123")
    );
}
#[test]
fn anthropic_mixed_assistant_history_encodes_as_ordered_responses_items() {
    let pair = ProtocolTransform::global()
        .bind(ANTHROPIC_MESSAGES_2023_06_01, OPEN_RESPONSES_2026_04_24)
        .expect("protocol pair");
    let request = pair
        .decode_request(json!({
            "model": "gpt-5.6-luna",
            "max_tokens": 1024,
            "messages": [
                {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "", "signature": "opaque"},
                        {"type": "text", "text": "I will inspect the repository."},
                        {
                            "type": "tool_use",
                            "id": "call_1",
                            "name": "todowrite",
                            "input": {"todos": []}
                        }
                    ]
                },
                {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": "call_1",
                        "content": "[]"
                    }]
                }
            ]
        }))
        .expect("Anthropic request");

    let encoded = pair
        .encode_request(request)
        .expect("mixed assistant history must remain representable")
        .body;
    let input = encoded["input"].as_array().expect("Responses input");

    assert_eq!(
        input
            .iter()
            .map(|item| item["type"].as_str().expect("item type"))
            .collect::<Vec<_>>(),
        ["message", "function_call", "function_call_output"]
    );
    assert_eq!(
        input[0]["content"],
        json!([
            {"type":"output_text","text":"I will inspect the repository."}
        ])
    );
    assert_eq!(input[1]["call_id"], "call_1");
    assert_eq!(input[1]["name"], "todowrite");
    assert_eq!(input[1]["arguments"], r#"{"todos":[]}"#);
    assert_eq!(input[2]["call_id"], "call_1");
    assert_eq!(input[2]["output"], "[]");
    assert!(!encoded.to_string().contains("opaque"));
}
#[test]
fn openai_encoder_injects_synthetic_tool_call_before_orphan_tool_result() {
    let messages = vec![AiItem {
        role: IrRole::Tool,
        content: IrMessageContent::Text("{\"ok\":true}".to_string().into()),
        tool_calls: None,
        tool_call_id: Some(("call_orphan_1".to_string()).into()),
        meta: None,
    }];
    let mut req = AiRequest::new("minimax-m2.7", messages);
    req.stream = StreamConfig {
        enabled: false,
        include_usage: false,
    };
    req.meta.source_protocol = Some(OPEN_RESPONSES_2026_04_24);

    let (body, _) = OpenAIEncoder
        .encode_request(req)
        .expect("encode openai body");
    let messages = body
        .get("messages")
        .and_then(|v| v.as_array())
        .expect("messages array");
    assert_eq!(messages.len(), 2);
    assert_eq!(
        messages[0].get("role").and_then(|v| v.as_str()),
        Some("assistant")
    );
    assert_eq!(
        messages[1].get("role").and_then(|v| v.as_str()),
        Some("tool")
    );
    assert_eq!(
        messages[1].get("tool_call_id").and_then(|v| v.as_str()),
        Some("call_orphan_1")
    );
}

#[test]
fn openai_encoder_remaps_duplicate_tool_call_ids() {
    let messages = vec![
        AiItem {
            role: IrRole::Assistant,
            content: IrMessageContent::Text(String::new().into()),
            tool_calls: Some(vec![ToolCall {
                id: ("call_dup".to_string()).into(),
                name: "exec_command".to_string(),
                arguments: "{}".to_string(),
                format: Default::default(),
            }]),
            tool_call_id: None,
            meta: None,
        },
        AiItem {
            role: IrRole::Assistant,
            content: IrMessageContent::Text(String::new().into()),
            tool_calls: Some(vec![ToolCall {
                id: ("call_dup".to_string()).into(),
                name: "exec_command".to_string(),
                arguments: "{}".to_string(),
                format: Default::default(),
            }]),
            tool_call_id: None,
            meta: None,
        },
        AiItem {
            role: IrRole::Tool,
            content: IrMessageContent::Text("{\"ok\":true}".to_string().into()),
            tool_calls: None,
            tool_call_id: Some(("call_dup".to_string()).into()),
            meta: None,
        },
        AiItem {
            role: IrRole::Tool,
            content: IrMessageContent::Text("{\"ok\":true}".to_string().into()),
            tool_calls: None,
            tool_call_id: Some(("call_dup".to_string()).into()),
            meta: None,
        },
    ];
    let mut req = AiRequest::new("MiniMax-M2.7", messages);
    req.stream = StreamConfig {
        enabled: false,
        include_usage: false,
    };
    req.meta.source_protocol = Some(OPEN_RESPONSES_2026_04_24);

    let (body, _) = OpenAIEncoder
        .encode_request(req)
        .expect("encode openai body");
    let messages = body
        .get("messages")
        .and_then(|v| v.as_array())
        .expect("messages array");

    let assistant_count = messages
        .iter()
        .filter(|m| m.get("role").and_then(|v| v.as_str()) == Some("assistant"))
        .count();
    assert_eq!(assistant_count, 1);

    let ids: Vec<String> = messages
        .iter()
        .flat_map(|m| {
            m.get("tool_calls")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
        })
        .filter_map(|tc| tc.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()))
        .collect();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);

    let tool_ids: Vec<String> = messages
        .iter()
        .filter(|m| m.get("role").and_then(|v| v.as_str()) == Some("tool"))
        .filter_map(|m| {
            m.get("tool_call_id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
        .collect();
    assert_eq!(tool_ids.len(), 2);
    assert!(ids.contains(&tool_ids[0]));
    assert!(ids.contains(&tool_ids[1]));
}
#[test]
fn anthropic_encoder_maps_required_tool_choice_to_any() {
    let messages = vec![AiItem {
        role: IrRole::User,
        content: IrMessageContent::Text("hello".to_string().into()),
        tool_calls: None,
        tool_call_id: None,
        meta: None,
    }];
    let tools = Some(vec![ToolSpec {
        name: "exec_command".to_string(),
        description: Some("Execute command".to_string()),
        parameters: serde_json::json!({"type":"object","properties":{"command":{"type":"string"}}}),
        strict: None,
        defer_loading: None,
    }]);
    let mut req = AiRequest::new("MiniMax-M2.7", messages);
    req.stream = StreamConfig {
        enabled: false,
        include_usage: false,
    };
    req.generation.max_tokens = Some(256);
    req.tools = tools;
    req.tool_choice = Some(stravia_runtime_contract::protocol::ir::ToolChoice::Required);
    req.meta.source_protocol = Some(OPEN_RESPONSES_2026_04_24);

    let (body, _) = AnthropicEncoder
        .encode_request(req)
        .expect("encode anthropic body");
    assert_eq!(
        body.get("tool_choice")
            .and_then(|v| v.get("type"))
            .and_then(|v| v.as_str()),
        Some("any")
    );
}
#[test]
fn anthropic_encoder_maps_function_tool_choice_to_tool_name() {
    let messages = vec![AiItem {
        role: IrRole::User,
        content: IrMessageContent::Text("hello".to_string().into()),
        tool_calls: None,
        tool_call_id: None,
        meta: None,
    }];
    let tools = Some(vec![ToolSpec {
        name: "exec_command".to_string(),
        description: Some("Execute command".to_string()),
        parameters: serde_json::json!({"type":"object","properties":{"command":{"type":"string"}}}),
        strict: None,
        defer_loading: None,
    }]);
    let mut req = AiRequest::new("MiniMax-M2.7", messages);
    req.stream = StreamConfig {
        enabled: false,
        include_usage: false,
    };
    req.generation.max_tokens = Some(256);
    req.tools = tools;
    req.tool_choice = Some(stravia_runtime_contract::protocol::ir::ToolChoice::Named {
        name: "exec_command".into(),
    });
    req.meta.source_protocol = Some(OPEN_RESPONSES_2026_04_24);

    let (body, _) = AnthropicEncoder
        .encode_request(req)
        .expect("encode anthropic body");
    assert_eq!(
        body.get("tool_choice")
            .and_then(|v| v.get("type"))
            .and_then(|v| v.as_str()),
        Some("tool")
    );
    assert_eq!(
        body.get("tool_choice")
            .and_then(|v| v.get("name"))
            .and_then(|v| v.as_str()),
        Some("exec_command")
    );
}
#[test]
fn anthropic_encoder_merges_consecutive_roles_and_drops_empty_text() {
    let messages = vec![
        AiItem {
            role: IrRole::User,
            content: IrMessageContent::Text("first".to_string().into()),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        },
        AiItem {
            role: IrRole::User,
            content: IrMessageContent::Text("second".to_string().into()),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        },
        AiItem {
            role: IrRole::Assistant,
            content: IrMessageContent::Text(String::new().into()),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        },
        AiItem {
            role: IrRole::Assistant,
            content: IrMessageContent::Text("tool".to_string().into()),
            tool_calls: Some(vec![ToolCall {
                id: ("call_1".to_string()).into(),
                name: "exec_command".to_string(),
                arguments: "{}".to_string(),
                format: Default::default(),
            }]),
            tool_call_id: None,
            meta: None,
        },
        AiItem {
            role: IrRole::Tool,
            content: IrMessageContent::Text("result".to_string().into()),
            tool_calls: None,
            tool_call_id: Some(("call_1".to_string()).into()),
            meta: None,
        },
    ];
    let mut req = AiRequest::new("MiniMax-M2.7", messages);
    req.stream = StreamConfig {
        enabled: false,
        include_usage: false,
    };
    req.generation.max_tokens = Some(256);
    req.meta.source_protocol = Some(OPEN_RESPONSES_2026_04_24);

    let (body, _) = AnthropicEncoder
        .encode_request(req)
        .expect("encode anthropic body");
    let msgs = body
        .get("messages")
        .and_then(|v| v.as_array())
        .expect("messages array");
    assert_eq!(msgs.len(), 3);
    assert_eq!(msgs[0].get("role").and_then(|v| v.as_str()), Some("user"));
    assert_eq!(
        msgs[1].get("role").and_then(|v| v.as_str()),
        Some("assistant")
    );
    assert_eq!(msgs[2].get("role").and_then(|v| v.as_str()), Some("user"));

    let first_blocks = msgs[0]
        .get("content")
        .and_then(|v| v.as_array())
        .expect("first content blocks");
    assert_eq!(first_blocks.len(), 2);
    assert_eq!(
        first_blocks[0].get("text").and_then(|v| v.as_str()),
        Some("first")
    );
    assert_eq!(
        first_blocks[1].get("text").and_then(|v| v.as_str()),
        Some("second")
    );
}
#[test]
fn anthropic_encoder_preserves_correlated_external_tool_ids() {
    let messages = vec![
        AiItem {
            role: IrRole::Assistant,
            content: IrMessageContent::Text(String::new().into()),
            tool_calls: Some(vec![ToolCall {
                id: ("call_function_abc_1".to_string()).into(),
                name: "glob".to_string(),
                arguments: "{}".to_string(),
                format: Default::default(),
            }]),
            tool_call_id: None,
            meta: None,
        },
        AiItem {
            role: IrRole::Tool,
            content: IrMessageContent::Blocks(vec![IrContentBlock::ToolResult {
                tool_use_id: "call_function_abc_1".into(),
                content: serde_json::json!({"ok": true}),
                content_kind: Some(
                    stravia_runtime_contract::protocol::ir::ToolResultContentKind::Json,
                ),
                is_error: None,
                cache_control: None,
            }]),
            tool_calls: None,
            tool_call_id: Some(("call_function_abc_1".to_string()).into()),
            meta: None,
        },
    ];
    let tools = Some(vec![ToolSpec {
        name: "glob".to_string(),
        description: None,
        parameters: serde_json::json!({"type":"object","properties":{}}),
        strict: None,
        defer_loading: None,
    }]);
    let mut req = AiRequest::new("MiniMax-M2.7", messages);
    req.stream = StreamConfig {
        enabled: false,
        include_usage: false,
    };
    req.generation.max_tokens = Some(256);
    req.tools = tools;
    req.meta.source_protocol = Some(GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA);

    let (body, _) = AnthropicEncoder
        .encode_request(req)
        .expect("encode anthropic body");
    let msgs = body
        .get("messages")
        .and_then(|v| v.as_array())
        .expect("messages");
    let tool_use_id = msgs[0]
        .get("content")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .and_then(|b| b.get("id"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let tool_result_id = msgs[1]
        .get("content")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .and_then(|b| b.get("tool_use_id"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    assert_eq!(tool_use_id, "call_function_abc_1");
    assert_eq!(tool_use_id, tool_result_id);
}
#[test]
fn openai_encoder_remaps_reused_tool_result_id_with_synthetic_adjacent_call() {
    let messages = vec![
        AiItem {
            role: IrRole::Assistant,
            content: IrMessageContent::Text(String::new().into()),
            tool_calls: Some(vec![ToolCall {
                id: ("call_same".to_string()).into(),
                name: "exec_command".to_string(),
                arguments: "{}".to_string(),
                format: Default::default(),
            }]),
            tool_call_id: None,
            meta: None,
        },
        AiItem {
            role: IrRole::Tool,
            content: IrMessageContent::Text("ok1".to_string().into()),
            tool_calls: None,
            tool_call_id: Some(("call_same".to_string()).into()),
            meta: None,
        },
        AiItem {
            role: IrRole::Assistant,
            content: IrMessageContent::Text("intermediate".to_string().into()),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        },
        AiItem {
            role: IrRole::Tool,
            content: IrMessageContent::Text("ok2".to_string().into()),
            tool_calls: None,
            tool_call_id: Some(("call_same".to_string()).into()),
            meta: None,
        },
    ];
    let tools = Some(vec![ToolSpec {
        name: "exec_command".to_string(),
        description: None,
        parameters: serde_json::json!({"type":"object","properties":{}}),
        strict: None,
        defer_loading: None,
    }]);
    let mut req = AiRequest::new("gpt-4o-mini", messages);
    req.stream = StreamConfig {
        enabled: false,
        include_usage: false,
    };
    req.tools = tools;
    req.meta.source_protocol = Some(OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1);

    let (body, _) = OpenAIEncoder.encode_request(req).expect("encode");
    let msgs = body
        .get("messages")
        .and_then(|v| v.as_array())
        .expect("messages");
    let mut tool_ids: Vec<String> = Vec::new();
    for msg in msgs {
        if msg.get("role").and_then(|v| v.as_str()) == Some("tool") {
            let id = msg
                .get("tool_call_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            assert!(!id.is_empty());
            tool_ids.push(id);
        }
    }
    assert_eq!(tool_ids.len(), 2);
    assert_ne!(tool_ids[0], tool_ids[1]);
}

#[test]
fn openai_encoder_drops_orphan_assistant_tool_calls_without_results() {
    let messages = vec![
        AiItem {
            role: IrRole::System,
            content: IrMessageContent::Text("sys".to_string().into()),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        },
        AiItem {
            role: IrRole::Assistant,
            content: IrMessageContent::Text(String::new().into()),
            tool_calls: Some(vec![
                ToolCall {
                    id: ("call_old_1".to_string()).into(),
                    name: String::new(),
                    arguments: "{}".to_string(),
                    format: Default::default(),
                },
                ToolCall {
                    id: ("call_old_2".to_string()).into(),
                    name: "list_directory".to_string(),
                    arguments: "{}".to_string(),
                    format: Default::default(),
                },
            ]),
            tool_call_id: None,
            meta: None,
        },
        AiItem {
            role: IrRole::Assistant,
            content: IrMessageContent::Text(String::new().into()),
            tool_calls: Some(vec![ToolCall {
                id: ("call_new".to_string()).into(),
                name: "glob".to_string(),
                arguments: "{}".to_string(),
                format: Default::default(),
            }]),
            tool_call_id: None,
            meta: None,
        },
        AiItem {
            role: IrRole::Tool,
            content: IrMessageContent::Text("{\"ok\":true}".to_string().into()),
            tool_calls: None,
            tool_call_id: Some(("call_new".to_string()).into()),
            meta: None,
        },
    ];
    let tools = Some(vec![ToolSpec {
        name: "glob".to_string(),
        description: None,
        parameters: serde_json::json!({"type":"object","properties":{}}),
        strict: None,
        defer_loading: None,
    }]);
    let mut req = AiRequest::new("MiniMax-M2.7", messages);
    req.stream = StreamConfig {
        enabled: false,
        include_usage: false,
    };
    req.tools = tools;
    req.meta.source_protocol = Some(GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA);

    let (body, _) = OpenAIEncoder.encode_request(req).expect("encode");
    let msgs = body
        .get("messages")
        .and_then(|v| v.as_array())
        .expect("messages");
    assert_eq!(msgs.len(), 3);
    assert_eq!(msgs[0].get("role").and_then(|v| v.as_str()), Some("system"));
    assert_eq!(
        msgs[1].get("role").and_then(|v| v.as_str()),
        Some("assistant")
    );
    assert_eq!(msgs[2].get("role").and_then(|v| v.as_str()), Some("tool"));
    let call_id = msgs[1]
        .get("tool_calls")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .and_then(|tc| tc.get("id"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    assert_eq!(call_id, "call_new");
}
#[test]
fn codex_parallel_calls_with_intermediate_text_anthropic_egress() {
    let body = serde_json::json!({
        "model": "deepseek-v4-flash",
        "input": [
            {"type": "message", "role": "user",
                "content": [{"type":"input_text","text":"do parallel work"}]},
            {"type": "function_call", "call_id": "call_00_A",
                "name": "exec_command", "arguments": "{\"cmd\":\"ls\"}"},
            {"type": "function_call", "call_id": "call_00_B",
                "name": "exec_command", "arguments": "{\"cmd\":\"pwd\"}"},
            {"type": "message", "role": "assistant",
                "content": [{"type":"output_text","text":"running both"}]},
            {"type": "function_call_output", "call_id": "call_00_A",
                "output": "{\"stdout\":\"a\"}"},
            {"type": "function_call_output", "call_id": "call_00_B",
                "output": "{\"stdout\":\"b\"}"},
        ]
    });
    let mut req: AiRequest = ResponsesDecoder.decode_request(body).expect("decode");
    normalize_request_tool_results(&mut req);

    let (encoded, _) = AnthropicEncoder
        .encode_request(req)
        .expect("encode anthropic body");
    let msgs = encoded
        .get("messages")
        .and_then(|v| v.as_array())
        .expect("messages array");

    for (i, m) in msgs.iter().enumerate() {
        if m.get("role").and_then(|v| v.as_str()) != Some("assistant") {
            continue;
        }
        let blocks = m
            .get("content")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let tool_use_ids: Vec<String> = blocks
            .iter()
            .filter(|b| b.get("type").and_then(|v| v.as_str()) == Some("tool_use"))
            .filter_map(|b| b.get("id").and_then(|v| v.as_str()).map(String::from))
            .collect();
        if tool_use_ids.is_empty() {
            continue;
        }

        assert_eq!(
            blocks
                .last()
                .and_then(|b| b.get("type"))
                .and_then(|v| v.as_str()),
            Some("tool_use"),
            "assistant message {i} must end with tool_use; got blocks={blocks:?}",
        );

        let next = msgs.get(i + 1).expect("must have next user msg");
        assert_eq!(next.get("role").and_then(|v| v.as_str()), Some("user"));
        let next_blocks = next
            .get("content")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let result_ids: Vec<String> = next_blocks
            .iter()
            .filter(|b| b.get("type").and_then(|v| v.as_str()) == Some("tool_result"))
            .filter_map(|b| {
                b.get("tool_use_id")
                    .and_then(|v| v.as_str())
                    .map(String::from)
            })
            .collect();
        for id in &tool_use_ids {
            assert!(
                result_ids.contains(id),
                "tool_use {id} has no matching tool_result in next user message; got {next_blocks:?}",
            );
        }
    }
}
#[test]
fn anthropic_inline_system_role_decodes_without_error() {
    let body = serde_json::json!({
        "model": "claude-opus-4-8",
        "max_tokens": 32000,
        "messages": [
            {
                "role": "user",
                "content": [
                    {"type": "text", "text": "帮我查下当前目录结构"}
                ]
            },
            {
                "role": "system",
                "content": "SessionStart hook additional context: you have superpowers."
            },
            {
                "role": "user",
                "content": "follow up question"
            }
        ]
    });

    let req = AnthropicDecoder
        .decode_request(body)
        .expect("should not fail on inline system role");

    // Inline system decoded to Role::System at original position (index 1).
    assert_eq!(req.items.len(), 3);
    assert_eq!(req.items[0].role, IrRole::User);
    assert_eq!(req.items[1].role, IrRole::System);
    assert_eq!(req.items[2].role, IrRole::User);

    // System content is preserved.
    let sys_text = req.items[1].content.to_text();
    assert!(
        sys_text.contains("superpowers"),
        "system content must be preserved, got: {sys_text}"
    );
}

#[test]
fn anthropic_instruction_projection_preserves_turns_and_tool_boundaries() {
    use stravia_runtime_contract::protocol::ir::instructions::project_instructions;

    let fixtures = inline_fixtures();
    let decode = |name: &str| {
        AnthropicDecoder
            .decode_request(fixtures[name].clone())
            .unwrap()
    };
    let tail = decode("tail");
    assert_eq!(tail.instructions.as_deref(), Some("base\npolicy"));
    let (leading, items) = project_instructions(&tail.items);
    assert!(leading.is_empty());
    let users: Vec<_> = items
        .map(|item| {
            let projected = item.unwrap();
            assert_eq!(projected.role, IrRole::User);
            projected.content.to_text()
        })
        .collect();
    assert_eq!(
        users,
        [
            "question",
            "<system-reminder>hook</system-reminder>",
            "<system-reminder>skill</system-reminder>"
        ]
    );
    assert_eq!(tail.items[1].role, IrRole::System);
    assert_eq!(tail.items[1].content.to_text(), "hook");

    let consecutive = decode("consecutive");
    let (_, items) = project_instructions(&consecutive.items);
    let users: Vec<_> = items.map(|item| item.unwrap().content.to_text()).collect();
    assert_eq!(
        users,
        [
            "first",
            "<system-reminder>context</system-reminder>",
            "second"
        ]
    );

    let result = decode("result");
    let (_, items) = project_instructions(&result.items);
    let roles: Vec<_> = items.map(|item| item.unwrap().role).collect();
    assert_eq!(
        roles,
        [IrRole::User, IrRole::Assistant, IrRole::Tool, IrRole::User]
    );
    for name in ["interrupted", "parallel_interrupted"] {
        let interrupted = decode(name);
        assert!(
            project_instructions(&interrupted.items)
                .1
                .any(|item| item.is_err()),
            "{name}"
        );
    }
    let parallel = decode("parallel_complete");
    let projected = project_instructions(&parallel.items)
        .1
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        projected.last().unwrap().content.to_text(),
        "<system-reminder>review</system-reminder>"
    );
}

/// Inline system with content blocks (cache_control present, mirroring the real log).
#[test]
fn anthropic_inline_system_role_with_blocks_decodes() {
    let body = serde_json::json!({
        "model": "claude-opus-4-8",
        "max_tokens": 32000,
        "messages": [
            {
                "role": "user",
                "content": [
                    {"type": "text", "text": "first question"},
                    {"type": "text", "text": "cached part", "cache_control": {"type": "ephemeral"}}
                ]
            },
            {
                "role": "system",
                "content": [
                    {"type": "text", "text": "injected system context from skill"}
                ]
            },
            {
                "role": "assistant",
                "content": "sure"
            }
        ]
    });

    let req = AnthropicDecoder
        .decode_request(body)
        .expect("should handle inline system with surrounding cache_control blocks");

    assert_eq!(req.items.len(), 3);
    assert_eq!(req.items[1].role, IrRole::System);
    let sys_text = req.items[1].content.to_text();
    assert!(sys_text.contains("injected system context"));
}

fn inline_fixtures() -> Value {
    serde_json::from_str(include_str!(
        "../../tests/fixtures/inline-instructions.json"
    ))
    .unwrap()
}

fn inline_pair(
    target: stravia_runtime_contract::protocol::ids::ProtocolEndpoint,
) -> crate::transform::ProtocolPair {
    ProtocolTransform::global()
        .bind(ANTHROPIC_MESSAGES_2023_06_01, target)
        .unwrap()
}

#[test]
fn inline_instruction_after_pruned_empty_chat_items_stays_in_anthropic_messages() {
    use stravia_runtime_contract::protocol::ids::MidConversationSystem;
    let pair = ProtocolTransform::global()
        .bind(
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            ANTHROPIC_MESSAGES_2023_06_01,
        )
        .unwrap();
    for empty_count in [1, 3] {
        let mut messages = vec![json!({"role":"user","content":[]})];
        messages.extend(std::iter::repeat_n(
            json!({"role":"system","content":[]}),
            empty_count,
        ));
        messages.extend([
            json!({"role":"system","content":"hook"}),
            json!({"role":"user","content":"next"}),
        ]);
        let mut request = pair
            .decode_request(json!({"model":"model","messages":messages}))
            .unwrap();
        crate::codec::anthropic::messages::encoder::apply_instruction_capability(
            &mut request,
            MidConversationSystem::UserReminder,
        )
        .unwrap();
        let body = pair.encode_request(request).unwrap().body;
        assert!(body.get("system").is_none(), "{body}");
        assert_eq!(
            body["messages"][0],
            json!({"role":"user","content":"<system-reminder>hook</system-reminder>"})
        );
        assert_eq!(body["messages"][1]["content"][0]["text"], "next");
    }
}

fn assert_inline_hook_after_pruned_chat_message(separator: Value) {
    use stravia_runtime_contract::protocol::ids::MidConversationSystem;
    let pair = ProtocolTransform::global()
        .bind(
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            ANTHROPIC_MESSAGES_2023_06_01,
        )
        .unwrap();
    let mut request = pair
        .decode_request(json!({"model":"model","messages":[
            {"role":"user","content":[]},
            {"role":"system","content":[]},
            separator,
            {"role":"system","content":"hook"},
            {"role":"user","content":"next"}
        ]}))
        .unwrap();
    crate::codec::anthropic::messages::encoder::apply_instruction_capability(
        &mut request,
        MidConversationSystem::UserReminder,
    )
    .unwrap();
    let body = pair.encode_request(request).unwrap().body;
    assert!(body.get("system").is_none(), "{body}");
    assert_eq!(
        body["messages"],
        json!([
            {"role":"user","content":"<system-reminder>hook</system-reminder>"},
            {"role":"user","content":[{"type":"text","text":"next"}]}
        ])
    );
    assert!(!body.to_string().contains("__stravia_inline_instruction"));
}

#[test]
fn inline_instruction_survives_pruned_chat_audio_user() {
    assert_inline_hook_after_pruned_chat_message(json!({
        "role":"user","content":[{"type":"input_audio","input_audio":{"data":"YWJj","format":"wav"}}]
    }));
}

#[test]
fn inline_instruction_survives_pruned_chat_empty_assistant_calls() {
    assert_inline_hook_after_pruned_chat_message(json!({
        "role":"assistant","content":[],"tool_calls":[]
    }));
}

#[test]
fn inline_instructions_keep_order_and_scope_across_host_codecs() {
    let fixtures = inline_fixtures();
    for name in [
        "tail",
        "turn_scoped",
        "history",
        "consecutive",
        "after_assistant",
    ] {
        let source = &fixtures[name];
        for (target, key, system_role) in [
            (ANTHROPIC_MESSAGES_2023_06_01, "messages", "system"),
            (OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1, "messages", "system"),
            (OPEN_RESPONSES_2026_04_24, "input", "developer"),
            (GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA, "contents", "user"),
        ] {
            let pair = inline_pair(target);
            let request = pair.decode_request(source.clone()).unwrap();
            let encoded = pair.encode_request(request.clone());
            if target == ANTHROPIC_MESSAGES_2023_06_01
                && matches!(name, "history" | "consecutive" | "after_assistant")
            {
                assert!(encoded.is_err(), "{name}");
                continue;
            }
            let encoded = encoded.unwrap();
            let body = encoded.body;
            let mut messages = body[key].as_array().unwrap().as_slice();
            if target == ANTHROPIC_MESSAGES_2023_06_01 {
                assert_eq!(body["system"], source["system"]);
                assert_eq!(messages[1], source["messages"][1]);
                if name == "turn_scoped" {
                    assert_eq!(
                        encoded.headers["anthropic-beta"],
                        "mid-conversation-system-clear-at-2026-08-21"
                    );
                } else {
                    assert!(!encoded.headers.contains_key("anthropic-beta"));
                }
            } else {
                assert!(!body.to_string().contains("clear_at"));
                if key == "input" {
                    assert_eq!(body["instructions"], json!(request.instructions));
                } else if key == "contents" {
                    assert_eq!(
                        body["systemInstruction"],
                        request
                            .instructions
                            .as_ref()
                            .map(|text| json!({"parts":[{"text":text}]}))
                            .unwrap_or(Value::Null)
                    );
                } else if let Some(text) = &request.instructions {
                    assert_eq!(messages[0], json!({"role":"system","content":text}));
                    messages = &messages[1..];
                }
            }
            assert_eq!(messages.len(), request.items.len(), "{name}: {body}");
            for (wire, item) in messages.iter().zip(&request.items) {
                let mut text = item.content.to_text();
                let role = match item.role {
                    IrRole::System => {
                        if key == "contents" {
                            text = format!("<system-reminder>{text}</system-reminder>");
                        }
                        system_role
                    }
                    IrRole::Assistant if key == "contents" => "model",
                    IrRole::Assistant => "assistant",
                    IrRole::User => "user",
                    _ => unreachable!(),
                };
                assert_eq!(wire["role"], role, "{name}: {body}");
                let content = if key == "contents" {
                    &wire["parts"]
                } else {
                    &wire["content"]
                };
                assert_eq!(
                    content
                        .as_str()
                        .unwrap_or_else(|| content[0]["text"].as_str().unwrap()),
                    text
                );
            }
        }
    }
}

#[test]
fn inline_instructions_follow_matching_tool_results_on_every_wire() {
    let fixtures = inline_fixtures();
    for (name, expected) in [
        ("result", &[("a", "ok")][..]),
        ("parallel_complete", &[("a", "first"), ("b", "second")][..]),
    ] {
        let encode = |target| {
            let pair = inline_pair(target);
            let request = pair.decode_request(fixtures[name].clone()).unwrap();
            pair.encode_request(request).unwrap().body
        };
        let native = &encode(ANTHROPIC_MESSAGES_2023_06_01)["messages"];
        let chat = &encode(OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1)["messages"];
        let responses = &encode(OPEN_RESPONSES_2026_04_24)["input"];
        let gemini = &encode(GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA)["contents"];
        for (i, &(id, text)) in expected.iter().enumerate() {
            assert_eq!(native[1]["content"][i]["id"], id);
            assert_eq!(
                native[2]["content"][i],
                json!({"type":"tool_result","tool_use_id":id,"content":text})
            );
            assert_eq!(chat[1]["tool_calls"][i]["id"], id);
            assert_eq!(chat[2 + i]["tool_call_id"], id);
            assert_eq!(chat[2 + i]["content"], text);
            assert_eq!(responses[1 + i]["call_id"], id);
            let result = &responses[1 + expected.len() + i];
            assert_eq!(result["call_id"], id);
            assert_eq!(result["output"], text);
            assert_eq!(gemini[1]["parts"][i]["functionCall"]["id"], id);
            assert_eq!(gemini[2]["parts"][i]["functionResponse"]["id"], id);
            assert_eq!(
                gemini[2]["parts"][i]["functionResponse"]["response"]["result"],
                text
            );
        }
        if name == "parallel_complete" {
            assert_eq!(native[2]["content"][2]["text"], "summarize");
            assert_eq!(chat[4]["content"], "summarize");
            assert_eq!(responses[5]["content"][0]["text"], "summarize");
            assert_eq!(gemini[3]["parts"][0]["text"], "summarize");
        }
        let offset = usize::from(name == "parallel_complete");
        assert_eq!(native[3], json!({"role":"system","content":"review"}));
        assert_eq!(
            chat[2 + expected.len() + offset],
            json!({"role":"system","content":"review"})
        );
        assert_eq!(
            responses[1 + expected.len() * 2 + offset]["role"],
            "developer"
        );
        assert_eq!(
            responses[1 + expected.len() * 2 + offset]["content"][0]["text"],
            "review"
        );
        assert_eq!(
            gemini[3 + offset],
            json!({"role":"user","parts":[{"text":"<system-reminder>review</system-reminder>"}]})
        );
    }
}

#[test]
fn anthropic_system_groups_require_a_user_or_paused_turn_and_an_assistant_or_end() {
    let pair = inline_pair(ANTHROPIC_MESSAGES_2023_06_01);
    let mut source = inline_fixtures()["tail"].take();
    let messages = source["messages"].as_array_mut().unwrap();
    messages.push(json!({"role":"assistant","content":"answer"}));
    let encode = |source: &Value| pair.encode_request(pair.decode_request(source.clone()).unwrap());
    assert_eq!(
        encode(&source).unwrap().body["messages"],
        source["messages"]
    );
    source["messages"][3]["role"] = json!("user");
    assert!(encode(&source).is_err());
    source["messages"][3]["role"] = json!("assistant");
    source["messages"].as_array_mut().unwrap().insert(
        1,
        json!({"role":"assistant","content":[
            {"type":"server_tool_use","id":"srv","name":"web_search","input":{}},
            {"type":"web_search_tool_result","tool_use_id":"srv","content":[]}
        ]}),
    );
    assert_eq!(
        encode(&source).unwrap().body["messages"],
        source["messages"]
    );
    source["messages"][1]["content"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"text","text":"done"}));
    assert!(encode(&source).is_err());
}

#[test]
fn inline_instructions_reject_invalid_native_positions_and_mixed_content() {
    let fixtures = inline_fixtures();
    let native = inline_pair(ANTHROPIC_MESSAGES_2023_06_01);
    assert!(
        native
            .decode_request(json!({"model":"source", "max_tokens":256,
        "messages":[{"role":"system","content":"first"}]}))
            .is_err()
    );
    let mut invalid_cache = fixtures["tail"].clone();
    invalid_cache["messages"][1]["clear_at"] = json!("next_user_message");
    assert!(native.decode_request(invalid_cache).is_err());
    let mut redacted = fixtures["mixed"].clone();
    redacted["messages"][1]["content"][1] = json!({"type":"redacted_thinking","data":"opaque"});
    let mut null_call = fixtures["parallel_interrupted"].clone();
    null_call["messages"][1]["content"][1]["input"] = Value::Null;
    for source in [
        &fixtures["interrupted"],
        &fixtures["parallel_interrupted"],
        &fixtures["mixed"],
        &redacted,
        &null_call,
    ] {
        let mut source = source.clone();
        for cached in [false, true] {
            if cached {
                source["messages"][0]["content"] =
                    json!([{"type":"text","text":"check","cache_control":{"type":"ephemeral"}}]);
            }
            for target in [
                ANTHROPIC_MESSAGES_2023_06_01,
                GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
            ] {
                let pair = inline_pair(target);
                let request = pair.decode_request(source.clone()).unwrap();
                assert!(pair.encode_request(request).is_err(), "{target}: {source}");
            }
        }
    }
    // 即使 canonical 中已没有调用，原生缓存快照仍须独立检查并行夹层。
    null_call["messages"][0]["content"] =
        json!([{"type":"text","text":"check","cache_control":{"type":"ephemeral"}}]);
    null_call["messages"].as_array_mut().unwrap().pop();
    let mut request = native.decode_request(null_call).unwrap();
    request.items = native
        .decode_request(fixtures["result"].clone())
        .unwrap()
        .items;
    assert!(native.encode_request(request).is_err());
}

#[test]
fn inline_developer_only_downgrades_for_targets_without_native_support() {
    let mut request = AnthropicDecoder
        .decode_request(inline_fixtures()["consecutive"].take())
        .unwrap();
    request.items[1].role = IrRole::Developer;
    let raw = json!({"parts":[{"text":"base"},{"text":"policy"}]});
    request
        .meta
        .vendor
        .ingress
        .insert("__google_raw_system_instruction".into(), raw.clone());
    let (native, _) = AnthropicEncoder.encode_request(request.clone()).unwrap();
    let (chat, _) = OpenAIEncoder.encode_request(request.clone()).unwrap();
    let (responses, _) = ResponsesEncoder.encode_request(request.clone()).unwrap();
    let (gemini, _) = GoogleEncoder.encode_request(request).unwrap();
    let reminder = "<system-reminder>context</system-reminder>";
    assert_eq!(
        native["messages"][1],
        json!({"role":"user","content":reminder})
    );
    assert_eq!(native["messages"][2]["content"][0]["text"], "second");
    assert_eq!(chat["messages"][1]["role"], "developer");
    assert_eq!(responses["input"][1]["role"], "developer");
    assert_eq!(gemini["systemInstruction"], raw);
    assert_eq!(
        gemini["contents"][1],
        json!({"role":"user","parts":[{"text":reminder}]})
    );
    assert_eq!(gemini["contents"][2]["parts"][0]["text"], "second");
}

/// Unknown roles (not system/user/assistant) still produce a hard error.
#[test]
fn anthropic_truly_unknown_role_still_errors() {
    let body = serde_json::json!({
        "model": "claude-opus-4-8",
        "max_tokens": 1024,
        "messages": [
            {"role": "user", "content": "hello"},
            {"role": "garbage_role", "content": "unexpected"}
        ]
    });

    let result = AnthropicDecoder.decode_request(body);
    assert!(
        result.is_err(),
        "truly unknown role must still be rejected with an error"
    );
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("unknown Anthropic role: garbage_role"),
        "error message must identify the bad role, got: {err}"
    );
}
#[test]
fn anthropic_to_openai_strips_tool_use_from_content_array() {
    // Regression for Anthropic Messages → OpenAI Chat Completions cross-protocol
    // conversion: the Anthropic decoder carries an assistant `tool_use` BOTH in
    // `content` blocks AND in `tool_calls`. The OpenAI encoder must NOT emit the
    // ToolUse block into the `content` array (OpenAI only accepts text/image/...
    // part types there) — otherwise strict upstreams reject with:
    //   400 "messages[N]: unknown variant `function`, expected `text`".
    // The tool call must instead live solely in the `tool_calls` array.
    let raw = serde_json::json!({
        "model": "deepseek-v4-flash",
        "max_tokens": 1024,
        "tools": [{
            "name": "Bash",
            "description": "run a shell command",
            "input_schema": {
                "type": "object",
                "properties": {"command": {"type": "string"}}
            }
        }],
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "list the project files"}]},
            {
                "role": "assistant",
                "content": [
                    {"type": "text", "text": "Sure, listing files."},
                    {"type": "tool_use", "id": "call_a", "name": "Bash", "input": {"command": "ls -la"}}
                ]
            },
            {
                "role": "user",
                "content": [
                    {"type": "tool_result", "tool_use_id": "call_a", "content": "file1\nfile2"}
                ]
            }
        ]
    });

    let ir = AnthropicDecoder
        .decode_request(raw)
        .expect("decode anthropic request");

    let (body, _) = OpenAIEncoder
        .encode_request(ir)
        .expect("encode openai body");

    let msgs = body
        .get("messages")
        .and_then(|v| v.as_array())
        .expect("messages array");

    // (a) No assistant content part may carry type:"function" (the bug).
    for (i, m) in msgs.iter().enumerate() {
        if m.get("role").and_then(|v| v.as_str()) != Some("assistant") {
            continue;
        }
        if let Some(arr) = m.get("content").and_then(|v| v.as_array()) {
            for part in arr {
                let ty = part.get("type").and_then(|v| v.as_str()).unwrap_or("");
                assert_ne!(
                    ty, "function",
                    "assistant[{i}] content leaked a `function` part into content array: {part:?}"
                );
            }
        }
    }

    // (b) The tool call survives intact in tool_calls (id / name / arguments).
    let call = msgs
        .iter()
        .filter_map(|m| m.get("tool_calls").and_then(|v| v.as_array()))
        .flatten()
        .find(|tc| tc.get("id").and_then(|v| v.as_str()) == Some("call_a"))
        .expect("tool_call call_a must be preserved in tool_calls");
    assert_eq!(call.get("type").and_then(|v| v.as_str()), Some("function"));
    assert_eq!(
        call.get("function")
            .and_then(|f| f.get("name"))
            .and_then(|v| v.as_str()),
        Some("Bash")
    );
    let args = call
        .get("function")
        .and_then(|f| f.get("arguments"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    assert!(
        args.contains("ls -la"),
        "tool call arguments must survive, got: {args}"
    );

    // (c) tool_result message is correlated back to the same id.
    let tool_msg = msgs
        .iter()
        .find(|m| m.get("role").and_then(|v| v.as_str()) == Some("tool"))
        .expect("tool message present");
    assert_eq!(
        tool_msg.get("tool_call_id").and_then(|v| v.as_str()),
        Some("call_a")
    );

    // (d) tool definitions survive.
    let tools = body
        .get("tools")
        .and_then(|v| v.as_array())
        .expect("tools array");
    assert_eq!(
        tools[0].get("type").and_then(|v| v.as_str()),
        Some("function")
    );
    assert_eq!(
        tools[0]
            .get("function")
            .and_then(|f| f.get("name"))
            .and_then(|v| v.as_str()),
        Some("Bash")
    );
}

// The dated contract rejects malformed function calls instead of preserving
// undocumented vendor quirks in the canonical graph.
