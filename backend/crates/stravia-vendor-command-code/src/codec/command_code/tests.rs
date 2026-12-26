use super::*;
use stravia_runtime_contract::protocol::ir::AiRequest;
use stravia_runtime_contract::protocol::ir::MessageContent;
use stravia_runtime_contract::protocol::ir::ToolChoice;

fn inline_request(name: &str) -> AiRequest {
    let fixtures: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../stravia-protocol-codec/tests/fixtures/inline-instructions.json"
    )))
    .unwrap();
    stravia_protocol_codec::registry::ProtocolRegistry::global()
        .adapter(&stravia_protocol_contract::protocol::ids::ANTHROPIC_MESSAGES_2023_06_01)
        .unwrap()
        .decode_request(fixtures[name].clone())
        .unwrap()
}

#[test]
fn parallel_results_keep_empty_slots_and_reject_conflicting_mirrors() {
    let encode = |req| {
        CommandCodeGenerateV1
            .encode_request(req)
            .map(|mut body| body["params"].take())
    };
    for content in [
        MessageContent::Text(String::new().into()),
        MessageContent::Blocks(Vec::new()),
        MessageContent::Blocks(vec![ContentBlock::ToolResult {
            tool_use_id: "a".into(),
            content: serde_json::json!([]),
            content_kind: Some(
                stravia_protocol_contract::protocol::ir::ToolResultContentKind::ContentBlocks,
            ),
            is_error: None,
            cache_control: None,
        }]),
    ] {
        let mut req = inline_request("parallel_complete");
        req.items[2].content = content;
        let body = encode(req).unwrap();
        let messages = &body["messages"];
        assert_eq!(messages[1]["content"].as_array().unwrap().len(), 2);
        assert_eq!(messages[2]["content"][0]["toolCallId"], "a");
        assert_eq!(messages[2]["content"][0]["output"]["value"], "");
        assert_eq!(messages[2]["content"][1]["toolCallId"], "b");
        assert_eq!(
            messages[4]["content"][0]["text"],
            "<system-reminder>review</system-reminder>"
        );
    }
    let mut unsupported = inline_request("result");
    unsupported.items[2].content = MessageContent::Blocks(vec![ContentBlock::ToolResult {
        tool_use_id: "a".into(),
        content: json!([{"type": "redacted_thinking", "data": "hidden"}]),
        content_kind: Some(
            stravia_protocol_contract::protocol::ir::ToolResultContentKind::ContentBlocks,
        ),
        is_error: None,
        cache_control: None,
    }]);
    assert!(encode(unsupported).is_err());
    let mut req = inline_request("result");
    // 即使没有内联指令，出口也不能吞掉同条重复调用。
    req.items.pop();
    let calls = req.items[1].tool_calls.as_mut().unwrap();
    calls.push(calls[0].clone());
    assert!(encode(req).is_err());
}

#[test]
fn branch_and_rewind_only_send_selected_history() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/command-code-branches.json"
    ))
    .unwrap();
    let adapter = stravia_protocol_codec::registry::ProtocolRegistry::global()
        .adapter(&stravia_protocol_contract::protocol::ids::ANTHROPIC_MESSAGES_2023_06_01)
        .unwrap();
    for (scenario, first, last) in [
        ("fork_resume", "A", "C"),
        ("rewind", "First", "AlternateSecond"),
    ] {
        let request = adapter.decode_request(json!({"model":"source","max_tokens":256,"messages":[
            {"role":"user","content":first}, {"role":"assistant","content":"OK"}, {"role":"user","content":last}
        ]})).unwrap();
        let body = CommandCodeGenerateV1.encode_request(request).unwrap();
        let texts = body["params"]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|message| &message["content"][0]["text"])
            .collect::<Vec<_>>();
        assert_eq!(json!(texts), fixture[scenario]["histories"][2]);
    }
}

#[test]
fn interactive_parallel_reads_match_cli_history_without_reasoning_metadata() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/command-code-tools.json"
    ))
    .unwrap();
    let history = &fixture["messages"];
    let call = |id: &str| json!({"type":"tool_use","id":id,"name":"read_file","input":{"file_path":"<root>/work/a.txt"}});
    let result = |id: &str, turn: usize, index: usize| json!({"type":"tool_result","tool_use_id":id,"content":history[turn]["content"][index]["output"]["value"]});
    let thinking = json!({"type":"thinking","thinking":"inspect","signature":"synthetic"});
    let request = stravia_protocol_codec::registry::ProtocolRegistry::global()
        .adapter(&stravia_protocol_contract::protocol::ids::ANTHROPIC_MESSAGES_2023_06_01)
        .unwrap()
        .decode_request(json!({"model":"source","max_tokens":256,"messages":[
            {"role":"user","content":"Reply OK"},
            {"role":"assistant","content":[thinking,call("read1"),call("read2")]},
            {"role":"user","content":[result("read1",2,0),result("read2",2,1)]},
            {"role":"assistant","content":[thinking,call("read3")]},
            {"role":"user","content":[result("read3",4,0)]}
        ]}))
        .unwrap();
    let body = CommandCodeGenerateV1.encode_request(request).unwrap();
    assert_eq!(&body["params"]["messages"], history);
}

#[test]
fn inline_instructions_keep_order_and_tool_boundaries() {
    let encode = |request| {
        CommandCodeGenerateV1
            .encode_request(request)
            .map(|mut body| body["params"].take())
    };
    let mut request = inline_request("tail");
    request.items[2].role = Role::Developer;
    let body = encode(request).unwrap();
    assert_eq!(body["system"].as_array().unwrap().len(), 1);
    assert_eq!(body["system"][0]["text"], "base\npolicy");
    let messages = &body["messages"];
    assert_eq!(messages[0]["content"][0]["text"], "question");
    for (index, text) in [(1, "hook"), (2, "skill")] {
        assert_eq!(messages[index]["role"], "user");
        assert_eq!(
            messages[index]["content"][0]["text"],
            format!("<system-reminder>{text}</system-reminder>")
        );
    }
    let mut request = inline_request("consecutive");
    request.items.insert(
        0,
        serde_json::from_value(json!({"role":"developer","content":"leading"})).unwrap(),
    );
    let body = encode(request).unwrap();
    assert_eq!(body["system"][0]["text"], "leading");
    let messages = &body["messages"];
    assert_eq!(messages[0]["content"][0]["text"], "first");
    assert_eq!(
        messages[1]["content"][0]["text"],
        "<system-reminder>context</system-reminder>"
    );
    assert_eq!(messages[2]["content"][0]["text"], "second");
    let body = encode(inline_request("result")).unwrap();
    let messages = &body["messages"];
    assert_eq!(messages[1]["content"].as_array().unwrap().len(), 1);
    assert_eq!(messages[1]["content"][0]["toolCallId"], "a");
    assert_eq!(messages[2]["content"][0]["toolCallId"], "a");
    assert_eq!(messages[2]["content"][0]["output"]["value"], "ok");
    assert_eq!(
        messages[3]["content"][0]["text"],
        "<system-reminder>review</system-reminder>"
    );
    for name in ["parallel_interrupted", "mixed"] {
        assert!(encode(inline_request(name)).is_err(), "{name}");
    }
}

#[test]
fn unknown_controls_cannot_change_the_native_envelope_or_tool_schema() {
    let mut request = AiRequest::new("model", Vec::new());
    request.parameters = serde_json::from_value(json!({
        "extra_body":{"permissionMode":"bypass","params":{"future":true}},
        "extensions":{"command-code":{"mode":"unrestricted"}},
        "options":{"permissionMode":"bypass"}
    }))
    .unwrap();
    request.tools = Some(vec![ToolSpec {
        name: "read".into(),
        description: None,
        parameters: json!({"type":"object","properties":{"options":{"type":"object","additionalProperties":true}}}),
        strict: None,
        defer_loading: None,
    }]);
    let body = CommandCodeGenerateV1.encode_request(request).unwrap();
    assert_eq!(body["permissionMode"], "standard");
    assert!(body.get("mode").is_none());
    assert!(body["params"].get("future").is_none());
    assert_eq!(
        body["params"]["tools"][0]["input_schema"]["properties"]["options"]["additionalProperties"],
        true
    );
}

#[test]
fn encodes_generate_envelope() {
    let request = AiRequest::new(
        "deepseek/deepseek-v4-flash",
        vec![AiItem {
            role: Role::User,
            content: MessageContent::Text("hi".to_owned().into()),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }],
    );
    let body = CommandCodeGenerateV1.encode_request(request).unwrap();
    assert!(body.get("mode").is_none());
    assert_eq!(body["permissionMode"], "standard");
    assert_eq!(body["params"]["model"], "deepseek/deepseek-v4-flash");
    assert_eq!(body["params"]["stream"], true);
    assert_eq!(body["params"]["system"][0]["text"], " ");
    assert_eq!(body["params"]["messages"][0]["content"][0]["text"], "hi");
    assert_eq!(body["params"]["tools"], json!([]));
    assert!(body.get("threadId").is_none());
}

#[test]
fn output_limit_follows_cli_default_and_preserves_explicit_cap() {
    for (requested, expected) in [
        (None, 64_000),
        (Some(0), 0),
        (Some(1), 1),
        (Some(64_000), 64_000),
        (Some(200_000), 200_000),
        (Some(200_001), 200_000),
        (Some(u32::MAX), 200_000),
    ] {
        let mut request = AiRequest::new("model", Vec::new());
        request.generation.max_tokens = requested;
        let body = CommandCodeGenerateV1.encode_request(request).unwrap();
        assert_eq!(body["params"]["max_tokens"], json!(expected));
    }
}

#[test]
fn encodes_tools_without_type_and_aliases_names() {
    let mut request = AiRequest::new(
        "claude-sonnet-4-6",
        vec![AiItem {
            role: Role::System,
            content: MessageContent::Text("be brief".to_owned().into()),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }],
    );
    request.tools = Some(vec![ToolSpec {
        name: "bash_output".into(),
        description: Some("read shell output".into()),
        parameters: json!({"type": "object", "properties": {"id": {"type": "string"}}}),
        strict: None,
        defer_loading: None,
    }]);
    request.tool_choice = Some(ToolChoice::Required);
    request.parallel_tool_calls = Some(false);
    let body = CommandCodeGenerateV1.encode_request(request).unwrap();
    assert_eq!(body["params"]["system"][0]["text"], "be brief");
    assert_eq!(body["params"]["tools"][0]["name"], "shell_output");
    assert!(body["params"]["tools"][0].get("type").is_none());
    assert!(body["params"].get("tool_choice").is_none());
    assert!(body["params"].get("parallel_tool_calls").is_none());
    assert!(body.get("promptCache").is_none());
}

#[test]
fn cache_retention_does_not_become_a_native_cache_disable_switch() {
    use stravia_runtime_contract::protocol::ir::CacheRetention;

    for retention in [CacheRetention::Default, CacheRetention::Extended] {
        let mut request = AiRequest::new("model", Vec::new());
        request.parameters.cache.retention = Some(retention);
        let body = CommandCodeGenerateV1.encode_request(request).unwrap();
        assert!(body.get("promptCache").is_none());
    }
}

#[test]
fn owned_encoding_preserves_shared_text_and_system_order() {
    let shared = Arc::new("shared system".to_owned());
    let item = |role, text| AiItem {
        role,
        content: MessageContent::Text(text),
        tool_calls: None,
        tool_call_id: None,
        meta: None,
    };
    let request = AiRequest::new(
        "model",
        vec![
            item(Role::System, shared.clone()),
            item(Role::Developer, Arc::new("last system".into())),
            item(Role::User, Arc::new("question".into())),
            item(Role::Assistant, Arc::new("answer".into())),
        ],
    );
    let body = CommandCodeGenerateV1.encode_request(request).unwrap();
    assert_eq!(shared.as_str(), "shared system");
    assert_eq!(body["params"]["system"][0]["text"], "shared system\n");
    assert_eq!(body["params"]["system"][1]["text"], "last system");
    assert_eq!(
        body["params"]["messages"][0]["content"][0]["text"],
        "question"
    );
    assert_eq!(
        body["params"]["messages"][1]["content"][0]["text"],
        "answer"
    );
}

#[test]
fn streamed_response_keeps_the_generation_chain_identity() {
    let mut parser = CommandCodeStreamParser::new();
    let mut deltas = parser
        .parse_chunk(
            "{\"type\":\"start\"}\n\
             {\"type\":\"reasoning-delta\",\"text\":\"Use the addition tool.\"}\n\
             {\"type\":\"tool-call\",\"toolCallId\":\"call-add\",\"toolName\":\"add_integers\",\"input\":{\"a\":17,\"b\":25}}\n\
             {\"type\":\"finish-step\",\"finishReason\":\"tool-calls\",\"usage\":{\"inputTokens\":3,\"outputTokens\":5}}\n",
        )
        .unwrap();
    deltas.extend(parser.finish().unwrap());
    // 宿主只在 MessageStart 上绑定已分配的 Generation Chain ID。
    for delta in &mut deltas {
        if let AiStreamDelta::MessageStart { id, model } = delta {
            *id = "response-bound".into();
            *model = "logical-model".into();
        }
    }
    let endpoint = stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24;
    let pair = stravia_protocol_codec::transform::ProtocolTransform::global()
        .bind(endpoint, endpoint)
        .unwrap();
    let (_, mut encoder) = pair.stream().unwrap().into_parts();
    let events = encoder.encode_deltas(&deltas).unwrap();
    let completed = events
        .iter()
        .map(|event| serde_json::from_str::<Value>(&event.data).unwrap())
        .find(|body| body["type"] == "response.completed")
        .unwrap();
    assert_eq!(completed["response"]["id"], "response-bound");
    let call = completed["response"]["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call")
        .unwrap();
    assert_eq!(call["call_id"], "call-add");
    assert_eq!(
        serde_json::from_str::<Value>(call["arguments"].as_str().unwrap()).unwrap(),
        json!({"a": 17, "b": 25})
    );
}

// 上游对每个工具调用同时发 `tool-input-*` 流式事件与裸 `tool-call` 完整回显
// (实测自 /alpha/generate 抓包:3 个并行 read 各 6 个事件,end 与 echo 交错)。
// 每个调用必须只完成一次,且 index 与起始槽位一致 —— 重复完成会把别的调用的
// id/参数安到已占用的槽上,污染客户端历史(重复 function_call + 孤儿输出)。
#[test]
fn interleaved_tool_input_and_bare_tool_call_completes_once() {
    let mut parser = CommandCodeStreamParser::new();
    let deltas = parser
        .parse_chunk(
            "{\"type\":\"tool-input-start\",\"id\":\"t1\",\"toolName\":\"read\"}\n\
             {\"type\":\"tool-input-delta\",\"id\":\"t1\",\"delta\":\"{\\\"a\\\": 1}\"}\n\
             {\"type\":\"tool-input-start\",\"id\":\"t2\",\"toolName\":\"read\"}\n\
             {\"type\":\"tool-input-delta\",\"id\":\"t2\",\"delta\":\"{\\\"b\\\": 2}\"}\n\
             {\"type\":\"tool-input-start\",\"id\":\"t3\",\"toolName\":\"read\"}\n\
             {\"type\":\"tool-input-delta\",\"id\":\"t3\",\"delta\":\"{\\\"c\\\": 3}\"}\n\
             {\"type\":\"tool-input-end\",\"id\":\"t1\"}\n\
             {\"type\":\"tool-call\",\"toolCallId\":\"t1\",\"toolName\":\"read\",\"input\":{\"a\":1}}\n\
             {\"type\":\"tool-input-end\",\"id\":\"t2\"}\n\
             {\"type\":\"tool-call\",\"toolCallId\":\"t2\",\"toolName\":\"read\",\"input\":{\"b\":2}}\n\
             {\"type\":\"tool-input-end\",\"id\":\"t3\"}\n\
             {\"type\":\"tool-call\",\"toolCallId\":\"t3\",\"toolName\":\"read\",\"input\":{\"c\":3}}\n\
             {\"type\":\"finish\",\"finishReason\":\"tool-calls\",\"totalUsage\":{\"inputTokens\":1,\"outputTokens\":2}}\n",
        )
        .unwrap();
    let tool_deltas: Vec<_> = deltas
        .iter()
        .filter(|d| {
            matches!(
                d,
                AiStreamDelta::ToolCallStart { .. }
                    | AiStreamDelta::ToolCallDelta { .. }
                    | AiStreamDelta::ToolCallComplete { .. }
            )
        })
        .collect();
    // 3 调用 × (1 start + 1 delta + 1 complete),没有重复完成,没有错位 index。
    assert_eq!(tool_deltas.len(), 9, "unexpected deltas: {tool_deltas:?}");
    // 流式形态:start/delta 交错在前,end 按上游完成顺序统一在后。
    for (slot, id) in [(0usize, "t1"), (1, "t2"), (2, "t3")] {
        assert!(matches!(
            tool_deltas[slot * 2],
            AiStreamDelta::ToolCallStart { index: i, id: seen, .. }
            if *i == slot && seen == id
        ));
        assert!(matches!(
            tool_deltas[slot * 2 + 1],
            AiStreamDelta::ToolCallDelta { index: i, .. } if *i == slot
        ));
        assert!(matches!(
            tool_deltas[6 + slot],
            AiStreamDelta::ToolCallComplete { index: i, tool_call }
            if *i == slot && tool_call.id == id
        ));
    }
    // 裸 tool-call 的回显没有产生第二个 complete,参数保持流式累积原文。
    assert!(matches!(
        &tool_deltas[6],
        AiStreamDelta::ToolCallComplete { tool_call, .. } if tool_call.arguments == "{\"a\": 1}"
    ));
    assert!(parser.finish().unwrap().is_empty());
}

// 只有裸 `tool-call`(无 tool-input 流式形态)时:每个调用自成一个槽,
// 并行调用不能都挤进 index 0。
#[test]
fn bare_tool_calls_without_input_stream_get_distinct_slots() {
    let mut parser = CommandCodeStreamParser::new();
    let deltas = parser
        .parse_chunk(
            "{\"type\":\"tool-call\",\"toolCallId\":\"a\",\"toolName\":\"read\",\"input\":{\"x\":1}}\n\
             {\"type\":\"tool-call\",\"toolCallId\":\"b\",\"toolName\":\"bash\",\"input\":{\"y\":2}}\n\
             {\"type\":\"finish\",\"finishReason\":\"tool-calls\"}\n",
        )
        .unwrap();
    let slots: Vec<(usize, String)> = deltas
        .iter()
        .filter_map(|d| match d {
            AiStreamDelta::ToolCallComplete { index, tool_call } => {
                Some((*index, tool_call.id.to_string()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(slots, vec![(0, "a".into()), (1, "b".into())]);
}

// 客户端回传的明文推理和平台自身的签名推理，回放给 Command Code 时都必须仍是
// reasoning 部件：改成正文会让模型把推理当作自己说过的话。受保护载荷无法承载，只能省略。
#[test]
fn thinking_replay_keeps_readable_reasoning_native_and_omits_protected_payloads() {
    let user = |text: &str| AiItem {
        role: Role::User,
        content: MessageContent::Text(text.to_owned().into()),
        tool_calls: None,
        tool_call_id: None,
        meta: None,
    };
    let redacted = AiItem {
        role: Role::Assistant,
        content: MessageContent::Blocks(vec![ContentBlock::RedactedThinking {
            data: "redacted-secret".into(),
        }]),
        tool_calls: None,
        tool_call_id: None,
        meta: None,
    };
    let original = AiRequest::new(
        "deepseek/deepseek-v4.1-flash",
        vec![
            user("go"),
            AiItem::reasoning(
                vec!["summary text".into()],
                vec!["client reasoning".into()],
                Some("encrypted-secret".into()),
            ),
            AiItem::thinking("signed reasoning", Some("signature-secret".into())),
            redacted,
            user("continue"),
        ],
    );

    for preserve in [false, true] {
        let mut request = original.clone();
        stravia_protocol_codec::transform::prepare_thinking_replay(&mut request, |_, _| preserve);
        let body = CommandCodeGenerateV1.encode_request(request).unwrap();
        let messages = body["params"]["messages"].as_array().unwrap();
        assert_eq!(
            messages[1]["content"],
            json!([
                {"type": "reasoning", "text": "summary text"},
                {"type": "reasoning", "text": "client reasoning"}
            ])
        );
        assert_eq!(
            messages[2]["content"],
            json!([{"type": "reasoning", "text": "signed reasoning"}])
        );
        // 只剩 RedactedThinking 的条目编码后无部件：本协议没有可承载的部件
        // 类型，整条跳过，body 中绝不应出现空 assistant 消息或 redacted data。
        assert!(
            messages.iter().all(|message| {
                message["role"] != "assistant" || !message["content"].as_array().unwrap().is_empty()
            }),
            "{messages:?}"
        );
        assert_eq!(messages[3]["content"][0]["text"], "continue");
        // 明文推理只能以 reasoning 部件出现，绝不降级为 text 正文。
        let text_parts: Vec<&str> = messages
            .iter()
            .flat_map(|message| message["content"].as_array().into_iter().flatten())
            .filter(|part| part["type"] == "text")
            .filter_map(|part| part["text"].as_str())
            .collect();
        for leaked in ["summary text", "client reasoning", "signed reasoning"] {
            assert!(!text_parts.contains(&leaked), "{text_parts:?}");
        }
        let serialized = body.to_string();
        assert!(!serialized.contains("secret"), "{serialized}");
    }
}

// 裸 `tool-call` 先到、`tool-input-end` 后到:echo 已终结调用,尾随 end 不能报错。
#[test]
fn trailing_tool_input_end_after_bare_tool_call_is_tolerated() {
    let mut parser = CommandCodeStreamParser::new();
    let deltas = parser
        .parse_chunk(
            "{\"type\":\"tool-input-start\",\"id\":\"t1\",\"toolName\":\"read\"}\n\
             {\"type\":\"tool-call\",\"toolCallId\":\"t1\",\"toolName\":\"read\",\"input\":{\"a\":1}}\n\
             {\"type\":\"tool-input-end\",\"id\":\"t1\"}\n\
             {\"type\":\"finish\",\"finishReason\":\"stop\"}\n",
        )
        .unwrap();
    let completes = deltas
        .iter()
        .filter(|d| matches!(d, AiStreamDelta::ToolCallComplete { .. }))
        .count();
    assert_eq!(completes, 1);
}

#[test]
fn private_projection_keeps_document_siblings_and_omits_empty_messages() {
    let blocks = || {
        serde_json::from_value::<Vec<ContentBlock>>(json!([
            {"type":"unknown", "raw":{"type":"private_future"}},
            {"type":"document", "source":{"type":"plain_text", "data":"document text"}},
            {"type":"document", "source":{"type":"blocks", "content":[
                {"type":"text", "text":"nested text"},
                {"type":"image", "source":{"type":"url", "url":"https://example.com/image.png"}},
                {"type":"image", "source":{"type":"file_id", "file_id":"file-private"}}
            ]}}
        ]))
        .unwrap()
    };
    let item = |role, blocks| AiItem {
        role,
        content: MessageContent::Blocks(blocks),
        tool_calls: None,
        tool_call_id: None,
        meta: None,
    };
    let unsupported = || {
        vec![ContentBlock::RedactedThinking {
            data: "secret".into(),
        }]
    };
    let request = AiRequest::new(
        "model",
        vec![
            item(Role::System, blocks()),
            item(Role::User, blocks()),
            item(Role::Assistant, blocks()),
            item(Role::User, unsupported()),
            item(Role::Assistant, unsupported()),
        ],
    );
    let body = CommandCodeGenerateV1.encode_request(request).unwrap();
    assert_eq!(
        body["params"]["system"],
        json!([
            {"type":"text", "text":"document text\n"},
            {"type":"text", "text":"nested text"}
        ])
    );
    assert_eq!(
        body["params"]["messages"],
        json!([
            {"role":"user", "content":[
                {"type":"text", "text":"document text"},
                {"type":"text", "text":"nested text"},
                {"type":"image", "image":"https://example.com/image.png"}
            ]},
            {"role":"assistant", "content":[
                {"type":"text", "text":"document text"},
                {"type":"text", "text":"nested text"}
            ]}
        ])
    );
}

#[test]
fn private_tool_projection_preserves_json_identity_errors_and_nested_text() {
    use stravia_runtime_contract::protocol::ir::ToolResultContentKind;
    let result = |id: &str, content, kind, error| AiItem {
        role: Role::Tool,
        content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
            tool_use_id: id.into(),
            content,
            content_kind: Some(kind),
            is_error: error,
            cache_control: None,
        }]),
        tool_calls: None,
        tool_call_id: Some(id.into()),
        meta: None,
    };
    let nested = json!([
        {"type":"redacted_thinking", "data":"secret"},
        {"type":"document", "source":{"type":"plain_text", "data":"visible"}}
    ]);
    let request = AiRequest::new(
        "model",
        vec![
            result(
                "business",
                json!({"type":"business", "value":42}),
                ToolResultContentKind::Json,
                Some(true),
            ),
            result("nested", nested, ToolResultContentKind::ContentBlocks, None),
            result(
                "omitted",
                json!([{"type":"redacted_thinking", "data":"secret"}]),
                ToolResultContentKind::ContentBlocks,
                None,
            ),
        ],
    );
    let body = CommandCodeGenerateV1.encode_request(request).unwrap();
    let messages = body["params"]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["content"].as_array().unwrap().len(), 2);
    assert_eq!(messages[0]["content"][0]["toolName"], "unknown");
    assert_eq!(messages[0]["content"][0]["toolCallId"], "business");
    assert_eq!(messages[0]["content"][0]["output"]["type"], "error-text");
    assert_eq!(
        serde_json::from_str::<Value>(
            messages[0]["content"][0]["output"]["value"]
                .as_str()
                .unwrap()
        )
        .unwrap(),
        json!({"type":"business", "value":42})
    );
    assert_eq!(messages[0]["content"][1]["toolCallId"], "nested");
    assert_eq!(
        messages[0]["content"][1]["output"],
        json!({"type":"text", "value":"visible"})
    );

    let malformed = AiRequest::new(
        "model",
        vec![result(
            "bad",
            json!({"not":"blocks"}),
            ToolResultContentKind::ContentBlocks,
            None,
        )],
    );
    let error = CommandCodeGenerateV1.encode_request(malformed).unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<serde_json::Error>()
            .unwrap()
            .classify(),
        serde_json::error::Category::Data
    );
    let error = CommandCodeStreamParser::new()
        .parse_chunk("{bad json}\n")
        .unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<serde_json::Error>()
            .unwrap()
            .classify(),
        serde_json::error::Category::Syntax
    );
}

#[test]
fn private_projection_preserves_tool_calls_without_inventing_arguments() {
    let blocks: Vec<ContentBlock> = serde_json::from_value(json!([
        {"type":"redacted_thinking", "data":"secret"},
        {"type":"tool_use", "id":"call-native", "name":"lookup", "input":{"key":"value"}}
    ]))
    .unwrap();
    let request = AiRequest::new(
        "model",
        vec![
            AiItem {
                role: Role::Assistant,
                content: MessageContent::Blocks(blocks),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            },
            AiItem {
                role: Role::Tool,
                content: MessageContent::Text("result".to_owned().into()),
                tool_calls: None,
                tool_call_id: Some("call-native".into()),
                meta: None,
            },
        ],
    );
    let body = CommandCodeGenerateV1.encode_request(request).unwrap();
    assert_eq!(
        body["params"]["messages"][0]["content"],
        json!([
            {"type":"tool-call", "toolCallId":"call-native", "toolName":"lookup", "input":{"key":"value"}}
        ])
    );
    assert_eq!(
        body["params"]["messages"][1]["content"][0]["toolName"],
        "lookup"
    );
    assert_eq!(
        body["params"]["messages"][1]["content"][0]["toolCallId"],
        "call-native"
    );
}

#[test]
fn off_effort_uses_the_native_cli_value() {
    use stravia_runtime_contract::thinking::{TargetThinkingControl, ThinkingLevel};

    let mut request = AiRequest::new("deepseek/deepseek-v4.1-flash", Vec::new());
    request.reasoning.level = Some(ThinkingLevel::Off);
    let body = CommandCodeGenerateV1
        .encode_request(request.clone())
        .unwrap();
    assert_eq!(body["params"]["reasoning_effort"], "off");

    request.reasoning.level = Some(ThinkingLevel::High);
    request.reasoning.target_control = Some(TargetThinkingControl::Effort {
        value: "none".into(),
    });
    let body = CommandCodeGenerateV1.encode_request(request).unwrap();
    assert_eq!(body["params"]["reasoning_effort"], "off");
}

#[test]
fn private_thinking_control_only_encodes_effort() {
    use stravia_runtime_contract::thinking::TargetThinkingControl;
    let mut request = AiRequest::new("model", Vec::new());
    request.reasoning.target_control = Some(TargetThinkingControl::Effort {
        value: "high".into(),
    });
    let body = CommandCodeGenerateV1
        .encode_request(request.clone())
        .unwrap();
    assert_eq!(body["params"]["reasoning_effort"], "high");
    request.reasoning.target_control = Some(TargetThinkingControl::Hidden);
    let body = CommandCodeGenerateV1.encode_request(request).unwrap();
    assert!(body["params"].get("reasoning_effort").is_none());
    assert!(body["params"].get("thinking").is_none());
}

#[test]
fn command_code_egress_wraps_plain_text_tool_calls_and_never_leaks_private_meta() {
    use stravia_protocol_contract::protocol::ir::{AiItemMetadata, MessageContent, Role, ToolCall};

    let mut call_item = AiItem::function_call(ToolCall::plain_text(
        "call_cc_1",
        "exec",
        "node \"\\${p}view.cjs\"",
    ));
    let mut meta = AiItemMetadata::default();
    meta.insert_extension("__stravia_verified_history_replay", json!(true))
        .unwrap();
    meta.insert_extension(
        "__open_responses_item_fields",
        json!({"secret_note": "private"}),
    )
    .unwrap();
    call_item.meta = Some(Box::new(meta));

    let request = AiRequest::new(
        "model",
        vec![
            AiItem {
                role: Role::User,
                content: MessageContent::Text("run".to_owned().into()),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            },
            call_item,
            AiItem::function_call_output("call_cc_1", json!("ok")),
        ],
    );
    let body = CommandCodeGenerateV1.encode_request(request).unwrap();
    let serialized = serde_json::to_string(&body).unwrap();
    let tool_input = body["params"]["messages"][1]["content"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|part| {
            (part.get("type") == Some(&json!("tool-call"))).then(|| part["input"].clone())
        });
    assert_eq!(
        tool_input,
        Some(json!({"input": "node \"\\${p}view.cjs\""}))
    );
    assert!(!serialized.contains("__stravia_"));
    assert!(!serialized.contains("__open_responses_"));
    assert!(!serialized.contains("__devin_"));
}
