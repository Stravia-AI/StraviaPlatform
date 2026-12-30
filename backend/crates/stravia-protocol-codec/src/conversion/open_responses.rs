use super::*;

#[test]
fn openai_to_responses_reasoning_and_function_call_items() {
    let mut resp = IrAiResponse::new("resp_1", "minimax-m2.7");
    resp.push_reasoning("chain", None);
    resp.extend_tool_calls(vec![ToolCall {
        id: ("call_123".to_string()).into(),
        name: "ls".to_string(),
        arguments: "{\"path\":\".\"}".to_string(),
        format: Default::default(),
    }]);
    resp.push_output_text("done");
    resp.stop_reason = Some("stop".to_string());

    let out = ResponsesResponseFormatter.format_response(&resp);
    let output = out
        .get("output")
        .and_then(|v| v.as_array())
        .expect("output should be array");
    assert!(
        output
            .iter()
            .any(|item| item.get("type").and_then(|v| v.as_str()) == Some("reasoning"))
    );
    assert!(
        output
            .iter()
            .any(|item| item.get("type").and_then(|v| v.as_str()) == Some("function_call"))
    );
    assert!(
        output
            .iter()
            .any(|item| item.get("type").and_then(|v| v.as_str()) == Some("message"))
    );
}
#[test]
fn responses_decoder_ignores_empty_message_content_item() {
    let body = serde_json::json!({
        "model": "MiniMax-M2.7-Code-Claude",
        "input": [
            { "type": "message", "role": "user", "content": [] },
            {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": "帮我查看当前目录下有哪些文件" }]
            }
        ]
    });

    let req = ResponsesDecoder
        .decode_request(body)
        .expect("decode request should succeed");
    assert_eq!(req.items.len(), 1);
    assert_eq!(req.items[0].role, IrRole::User);
    assert_eq!(
        req.items[0].content.to_text(),
        "帮我查看当前目录下有哪些文件"
    );
}
#[test]
fn responses_encoder_targets_slash_v1_responses_and_preserves_stream_choice() {
    let req = responses_request(
        vec![AiItem {
            role: IrRole::User,
            content: IrMessageContent::Text("hello".to_string().into()),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }],
        false,
    );

    let (body, _) = ResponsesEncoder.encode_request(req).expect("encode");
    assert_eq!(body.get("stream").and_then(|v| v.as_bool()), Some(false));
    assert_eq!(
        body.get("store").and_then(|v| v.as_bool()),
        Some(false),
        "an omitted store is never an implicit upstream persistence request"
    );
    assert_eq!(
        ResponsesEncoder.egress_path("gpt-5.4", false),
        "/v1/responses"
    );
}
#[test]
fn responses_encoder_keeps_instructions_distinct_from_system_messages() {
    let req = ResponsesDecoder
        .decode_request(json!({
            "model": "gpt-5.4",
            "instructions": "request instructions",
            "input": [
                {"role": "system", "content": "system context"},
                {"role": "developer", "content": "existing developer"},
                {"role": "user", "content": [
                    {"type": "input_text", "text": "hi"},
                    {"type": "input_image", "image_url": "https://example.com/image.png", "detail": "high"}
                ]},
                {"role": "assistant", "content": "ack"},
                {"role": "system", "content": "later system context"},
                {"role": "user", "content": "continue"}
            ]
        }))
        .expect("decode mixed instruction history");

    let (body, _) = ResponsesEncoder.encode_request(req).expect("encode");
    assert_eq!(
        body.get("instructions").and_then(|v| v.as_str()),
        Some("request instructions")
    );
    let input = body.get("input").and_then(|v| v.as_array()).expect("input");
    assert_eq!(
        input
            .iter()
            .map(|item| item["role"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "developer",
            "developer",
            "user",
            "assistant",
            "developer",
            "user"
        ]
    );
    assert_eq!(
        input
            .iter()
            .map(|item| item["content"][0]["text"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "system context",
            "existing developer",
            "hi",
            "ack",
            "later system context",
            "continue"
        ]
    );
    assert_eq!(
        input[2]["content"],
        json!([
            {"type": "input_text", "text": "hi"},
            {"type": "input_image", "image_url": "https://example.com/image.png", "detail": "high"}
        ])
    );
}
#[test]
fn responses_encoder_emits_function_call_and_function_call_output_items() {
    let req = responses_request(
        vec![
            AiItem {
                role: IrRole::Assistant,
                content: IrMessageContent::Text(String::new().into()),
                tool_calls: Some(vec![ToolCall {
                    id: ("call_abc".to_string()).into(),
                    name: "list_dir".to_string(),
                    arguments: "{\"path\":\".\"}".to_string(),
                    format: Default::default(),
                }]),
                tool_call_id: None,
                meta: None,
            },
            AiItem {
                role: IrRole::Tool,
                content: IrMessageContent::Text("file1\nfile2".to_string().into()),
                tool_calls: None,
                tool_call_id: Some(("call_abc".to_string()).into()),
                meta: None,
            },
        ],
        false,
    );

    let (body, _) = ResponsesEncoder.encode_request(req).expect("encode");
    let input = body.get("input").and_then(|v| v.as_array()).expect("input");
    assert_eq!(
        input.len(),
        2,
        "one function_call + one function_call_output"
    );

    assert_eq!(
        input[0].get("type").and_then(|v| v.as_str()),
        Some("function_call")
    );
    assert_eq!(
        input[0].get("call_id").and_then(|v| v.as_str()),
        Some("call_abc")
    );
    assert_eq!(
        input[0].get("name").and_then(|v| v.as_str()),
        Some("list_dir")
    );
    assert_eq!(
        input[0].get("arguments").and_then(|v| v.as_str()),
        Some("{\"path\":\".\"}"),
    );

    assert_eq!(
        input[1].get("type").and_then(|v| v.as_str()),
        Some("function_call_output")
    );
    assert_eq!(
        input[1].get("call_id").and_then(|v| v.as_str()),
        Some("call_abc")
    );
    assert_eq!(
        input[1].get("output").and_then(|v| v.as_str()),
        Some("file1\nfile2")
    );
}
#[test]
fn responses_encoder_preserves_max_output_tokens() {
    let mut req = responses_request(
        vec![AiItem {
            role: IrRole::User,
            content: IrMessageContent::Text("hi".to_string().into()),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }],
        false,
    );
    req.generation.max_tokens = Some(128);

    let (body, _) = ResponsesEncoder.encode_request(req).expect("encode");
    assert_eq!(
        body.get("max_output_tokens")
            .and_then(|value| value.as_u64()),
        Some(128)
    );
}
#[test]
fn responses_stream_parser_extracts_text_and_usage() {
    let output_item = json!({
        "id": "msg_1",
        "type": "message",
        "status": "completed",
        "role": "assistant",
        "content": [{"type": "output_text", "text": "Hello", "annotations": []}]
    });
    let created = crate::codec::open_responses::formatter::response_resource_snapshot(
        "resp_1",
        "gpt-5.4",
        "in_progress",
        Vec::new(),
        Value::Null,
        Value::Null,
        Value::Null,
    );
    let completed = crate::codec::open_responses::formatter::response_resource_snapshot(
        "resp_1",
        "gpt-5.4",
        "completed",
        vec![output_item.clone()],
        Value::Null,
        Value::Null,
        json!({
            "input_tokens": 7,
            "output_tokens": 2,
            "total_tokens": 9,
            "input_tokens_details": {"cached_tokens": 0},
            "output_tokens_details": {"reasoning_tokens": 0}
        }),
    );
    let sse = [
        responses_sse_event("response.created", 0, json!({"response": created})),
        responses_sse_event(
            "response.output_item.added",
            1,
            json!({"output_index": 0, "item": {"id": "msg_1", "type": "message", "status": "in_progress", "role": "assistant", "content": []}}),
        ),
        responses_sse_event(
            "response.content_part.added",
            2,
            json!({"output_index": 0, "item_id": "msg_1", "content_index": 0, "part": {"type": "output_text", "text": "", "annotations": [], "logprobs": []}}),
        ),
        responses_sse_event(
            "response.output_text.delta",
            3,
            json!({"output_index": 0, "item_id": "msg_1", "content_index": 0, "delta": "Hel"}),
        ),
        responses_sse_event(
            "response.output_text.delta",
            4,
            json!({"output_index": 0, "item_id": "msg_1", "content_index": 0, "delta": "lo"}),
        ),
        responses_sse_event(
            "response.content_part.done",
            5,
            json!({"output_index": 0, "item_id": "msg_1", "content_index": 0, "part": {"type": "output_text", "text": "Hello", "annotations": [], "logprobs": []}}),
        ),
        responses_sse_event(
            "response.output_item.done",
            6,
            json!({"output_index": 0, "item": output_item}),
        ),
        responses_sse_event(
            "response.completed",
            7,
            json!({"response": completed}),
        ),
    ]
    .concat();

    let mut parser = ResponsesStreamParser::new();
    let deltas = parser.parse_chunk(&sse).expect("parse");

    let mut saw_start = false;
    let mut text_concat = String::new();
    let mut usage_input = 0;
    let mut usage_output = 0;
    let mut done_reason: Option<String> = None;

    for delta in &deltas {
        match delta {
            IrStreamDelta::MessageStart { id, model } => {
                saw_start = true;
                assert_eq!(id, "resp_1");
                assert_eq!(model, "gpt-5.4");
            }
            IrStreamDelta::TextDelta(t) => text_concat.push_str(t),
            IrStreamDelta::TextDeltaWithMetadata { text, .. } => {
                text_concat.push_str(text);
            }
            IrStreamDelta::Usage(u) => {
                usage_input = u.prompt_tokens;
                usage_output = u.completion_tokens;
            }
            IrStreamDelta::Done { stop_reason } => done_reason = Some(stop_reason.clone()),
            _ => {}
        }
    }

    assert!(saw_start);
    assert_eq!(text_concat, "Hello");
    assert_eq!(usage_input, 7);
    assert_eq!(usage_output, 2);
    assert_eq!(done_reason.as_deref(), Some("stop"));
}
#[test]
fn responses_stream_parser_extracts_function_call() {
    let output_item = json!({
        "id": "fc_1",
        "type": "function_call",
        "status": "completed",
        "call_id": "call_xyz",
        "name": "ls",
        "arguments": "{\"a\":1}"
    });
    let created = crate::codec::open_responses::formatter::response_resource_snapshot(
        "resp_1",
        "gpt-5.4",
        "in_progress",
        Vec::new(),
        Value::Null,
        Value::Null,
        Value::Null,
    );
    let completed = crate::codec::open_responses::formatter::response_resource_snapshot(
        "resp_1",
        "gpt-5.4",
        "completed",
        vec![output_item.clone()],
        Value::Null,
        Value::Null,
        Value::Null,
    );
    let sse = [
        responses_sse_event("response.created", 0, json!({"response": created})),
        responses_sse_event(
            "response.output_item.added",
            1,
            json!({"output_index": 0, "item": {"id": "fc_1", "type": "function_call", "status": "in_progress", "call_id": "call_xyz", "name": "ls", "arguments": ""}}),
        ),
        responses_sse_event(
            "response.function_call_arguments.delta",
            2,
            json!({"output_index": 0, "item_id": "fc_1", "delta": "{\"a\":1"}),
        ),
        responses_sse_event(
            "response.function_call_arguments.delta",
            3,
            json!({"output_index": 0, "item_id": "fc_1", "delta": "}"}),
        ),
        responses_sse_event(
            "response.output_item.done",
            4,
            json!({"output_index": 0, "item": output_item}),
        ),
        responses_sse_event(
            "response.completed",
            5,
            json!({"response": completed}),
        ),
    ]
    .concat();

    let mut parser = ResponsesStreamParser::new();
    let deltas = parser.parse_chunk(&sse).expect("parse");

    let mut got_start = false;
    let mut arg_concat = String::new();
    for delta in &deltas {
        match delta {
            IrStreamDelta::ToolCallStart { id, name, .. } => {
                got_start = true;
                assert_eq!(id, "call_xyz");
                assert_eq!(name, "ls");
            }
            IrStreamDelta::ToolCallDelta { arguments, .. } => arg_concat.push_str(arguments),
            _ => {}
        }
    }
    assert!(got_start);
    assert_eq!(arg_concat, "{\"a\":1}");
}
#[test]
fn responses_response_parser_extracts_text_tool_calls_and_usage() {
    let body = serde_json::json!({
        "id": "resp_42",
        "object": "response",
        "created_at": 1,
        "completed_at": 2,
        "model": "gpt-5.4",
        "status": "completed",
        "incomplete_details": null,
        "previous_response_id": null,
        "instructions": null,
        "output": [
            {
                "id": "msg_1",
                "type": "message",
                "status": "completed",
                "role": "assistant",
                "content": [
                    {"type": "output_text", "text": "Hi ", "annotations": []},
                    {"type": "output_text", "text": "there", "annotations": []}
                ]
            },
            {
                "id": "fc_1",
                "type": "function_call",
                "status": "completed",
                "call_id": "call_1",
                "name": "search",
                "arguments": "{\"q\":\"rust\"}"
            }
        ],
        "error": null,
        "tools": [],
        "tool_choice": "auto",
        "truncation": "disabled",
        "parallel_tool_calls": true,
        "text": {"format": {"type": "text"}},
        "top_p": null,
        "presence_penalty": null,
        "frequency_penalty": null,
        "top_logprobs": null,
        "temperature": null,
        "reasoning": null,
        "usage": {
            "input_tokens": 11,
            "output_tokens": 3,
            "total_tokens": 14,
            "input_tokens_details": {"cached_tokens": 0},
            "output_tokens_details": {"reasoning_tokens": 0}
        },
        "max_output_tokens": null,
        "max_tool_calls": null,
        "store": false,
        "background": false,
        "service_tier": "default",
        "metadata": {},
        "safety_identifier": null,
        "prompt_cache_key": null
    });

    let resp = ResponsesResponseParser.parse_response(body).expect("parse");

    assert_eq!(resp.id, "resp_42");
    assert_eq!(resp.model, "gpt-5.4");
    assert_eq!(resp.output_text(), "Hi there");
    assert_eq!(resp.stop_reason.as_deref(), Some("tool_calls"));
    assert_eq!(resp.usage.prompt_tokens, 11);
    assert_eq!(resp.usage.completion_tokens, 3);
    assert_eq!(resp.tool_calls().count(), 1);
    let call = resp.tool_calls().next().expect("function call");
    assert_eq!(call.id, "call_1");
    assert_eq!(call.name, "search");
    assert_eq!(call.arguments, "{\"q\":\"rust\"}");
}
#[test]
fn responses_decoder_rejects_empty_function_call_names() {
    let error = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "gpt-5.4",
            "input": [{
                "type": "function_call",
                "call_id": "call_aec52c641b094ce0aae3ce3cc526068c",
                "name": "",
                "arguments": "{\"cmd\":\"git status --short\"}"
            }]
        }))
        .expect_err("dated protocol requires a non-empty function name");

    assert!(error.to_string().contains("non-empty call_id and name"));
}

fn tool_search_history(execution: &str) -> Vec<serde_json::Value> {
    vec![
        serde_json::json!({"type":"tool_search_call","id":"ts_1","call_id":"pair","execution":execution,"status":"completed","arguments":{"query":"weather","future":[1,null]}}),
        serde_json::json!({"type":"tool_search_output","id":"ts_2","call_id":"pair","execution":execution,"tools":[{"type":"function","name":"forecast","future":{"flag":true}}]}),
    ]
}

#[test]
fn tool_search_client_history_preserves_order_and_payload() {
    let history = tool_search_history("client");
    let request = ResponsesDecoder
        .decode_request(serde_json::json!({"model":"model","input":history}))
        .unwrap();
    let (encoded, _) = ResponsesEncoder.encode_request(request).unwrap();
    assert_eq!(encoded["input"], serde_json::json!(history));
}

#[test]
fn tool_search_null_id_and_missing_id_share_call_identity() {
    let created = crate::codec::open_responses::formatter::response_resource_snapshot(
        "resp_test",
        "model",
        "in_progress",
        vec![],
        Value::Null,
        Value::Null,
        Value::Null,
    );
    for kind in ["tool_search_call", "tool_search_output"] {
        let mut parser = ResponsesStreamParser::new();
        parser
            .parse_websocket_event(
                &json!({"type":"response.created","sequence_number":0,"response":created}),
            )
            .unwrap();
        parser.parse_websocket_event(&json!({"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":kind,"id":null,"call_id":"c1"}})).unwrap();
        let item = json!({"type":kind,"call_id":"c1"});
        let deltas = parser.parse_websocket_event(&json!({"type":"response.output_item.done","sequence_number":2,"output_index":0,"item":item})).unwrap();
        assert!(deltas.iter().any(|delta| matches!(delta, IrStreamDelta::ItemDone { item: done, .. } if done.tool_search_payload()==Some(&item))));
    }
}

#[test]
fn tool_search_native_outputs_match_across_transports() {
    use crate::codec::open_responses::{
        formatter::response_resource_snapshot, stream::ResponsesStreamFormatter,
    };
    for execution in ["client", "server"] {
        let mut output = tool_search_history(execution);
        if execution == "client" {
            output.truncate(1);
        }
        let resource = |status, items| {
            response_resource_snapshot(
                "resp_test",
                "model",
                status,
                items,
                Value::Null,
                Value::Null,
                Value::Null,
            )
        };
        let completed = resource("completed", output.clone());
        let parsed = ResponsesResponseParser
            .parse_response(completed.clone())
            .unwrap();
        assert_eq!(
            ResponsesResponseFormatter.format_response(&parsed)["output"],
            json!(output)
        );
        let mut events =
            vec![json!({"type":"response.created","response":resource("in_progress",vec![])})];
        for (index, item) in output.iter().enumerate() {
            for event in ["response.output_item.added", "response.output_item.done"] {
                events.push(json!({"type":event,"output_index":index,"item":item}));
            }
        }
        events.push(json!({"type":"response.completed","response":completed}));
        for (seq, event) in events.iter_mut().enumerate() {
            event["sequence_number"] = json!(seq);
        }
        for ws in [false, true] {
            let mut parser = ResponsesStreamParser::new();
            let mut formatter = ResponsesStreamFormatter::new();
            let mut accumulator = crate::accumulator::StreamResponseAccumulator::default();
            let mut emitted = vec![];
            let mut terminal_seen = false;
            for event in &events {
                let deltas = if ws {
                    parser.parse_websocket_event(event)
                } else {
                    parser.parse_chunk(&format!(
                        "event: {}\ndata: {event}\n\n",
                        event["type"].as_str().unwrap()
                    ))
                }
                .unwrap();
                accumulator.apply_all(&deltas);
                for frame in formatter.format_deltas(&deltas) {
                    let wire: Value = serde_json::from_str(&frame.data).unwrap();
                    assert_ne!(wire.get("item"), Some(&Value::Null));
                    if wire["type"] == "response.output_item.done" {
                        emitted.push(wire["item"].clone());
                    }
                    if wire["type"] == "response.completed" {
                        terminal_seen = true;
                        assert_eq!(wire["response"]["output"], json!(output));
                    }
                }
            }
            assert!(terminal_seen);
            assert_eq!(emitted, output);
            assert_eq!(
                ResponsesResponseFormatter.format_response(&accumulator.into_ai_response())["output"],
                json!(output)
            );
        }
        let mut mismatch = events[2].clone();
        mismatch["item"]["call_id"] = json!("changed");
        let mut parser = ResponsesStreamParser::new();
        for event in &events[..2] {
            parser.parse_websocket_event(event).unwrap();
        }
        assert!(parser.parse_websocket_event(&mismatch).is_err());
        let mut parser = ResponsesStreamParser::new();
        let mut terminal = events.pop().unwrap();
        for event in events {
            parser.parse_websocket_event(&event).unwrap();
        }
        terminal["response"]["output"][0]["call_id"] = json!("changed");
        assert!(parser.parse_websocket_event(&terminal).is_err());
    }
}

#[test]
fn unknown_bare_output_item_is_a_protocol_error() {
    let response = crate::codec::open_responses::formatter::response_resource_snapshot(
        "resp_test",
        "model",
        "completed",
        vec![json!({"type":"future_unknown_call","id":"test"})],
        Value::Null,
        Value::Null,
        Value::Null,
    );
    let pair = ProtocolTransform::global()
        .bind(OPEN_RESPONSES_2026_04_24, OPEN_RESPONSES_2026_04_24)
        .unwrap();
    assert!(matches!(
        pair.decode_response(response),
        Err(crate::transform::TransformError::Protocol { .. })
    ));
}

#[test]
fn tool_search_is_omitted_without_breaking_regular_tool_history() {
    let [call, result] = tool_search_history("server").try_into().unwrap();
    let request = ResponsesDecoder.decode_request(json!({"model":"model","input":[{"role":"user","content":"hello"},call,result,{"type":"function_call","name":"lookup","call_id":"regular","arguments":"{}"},{"type":"function_call_output","call_id":"regular","output":"sunny"}]})).unwrap();
    for target in [
        ANTHROPIC_MESSAGES_2023_06_01,
        OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
    ] {
        let body = ProtocolTransform::global()
            .bind(OPEN_RESPONSES_2026_04_24, target)
            .unwrap()
            .encode_request(request.clone())
            .unwrap()
            .body
            .to_string();
        assert!(!body.contains("tool_search") && !body.contains("weather"));
        for text in ["hello", "lookup", "sunny"] {
            assert!(body.contains(text), "{body}");
        }
    }
}

#[test]
fn responses_configuration_update_round_trips_in_place_preserving_prefix() {
    let payload = serde_json::json!({
        "model": "gpt-6.3-astra",
        "previous_response_id": "EmployOutStayMovingNineMapsDock",
        "store": false,
        "stream": true,
        "reasoning": { "effort": "low", "summary": "auto" },
        "input": [
            {
                "type": "configuration_update",
                "reasoning": { "effort": "xhigh" }
            },
            {
                "role": "user",
                "content": [{ "type": "input_text", "text": "Switch to xhigh." }]
            }
        ]
    });

    let decoded = ResponsesDecoder.decode_request(payload).expect("decode");
    assert_eq!(
        decoded.reasoning.level,
        Some(stravia_runtime_contract::thinking::ThinkingLevel::Low)
    );
    assert_eq!(decoded.items.len(), 2);
    let update = decoded.items[0]
        .configuration_update_ref()
        .expect("configuration_update item");
    assert_eq!(
        update.reasoning.as_ref().and_then(|r| r.level),
        Some(stravia_runtime_contract::thinking::ThinkingLevel::Xhigh)
    );
    assert_eq!(update.reasoning.as_ref().and_then(|r| r.summary), None);

    let (encoded, _) = ResponsesEncoder.encode_request(decoded).expect("encode");
    assert_eq!(encoded["reasoning"]["effort"], "low");
    assert_eq!(encoded["reasoning"]["summary"], "auto");
    assert_eq!(
        encoded["previous_response_id"],
        "EmployOutStayMovingNineMapsDock"
    );
    assert_eq!(
        encoded["input"][0],
        serde_json::json!({
            "type": "configuration_update",
            "reasoning": { "effort": "xhigh" }
        })
    );
    assert_eq!(encoded["input"][1]["role"], "user");
}

#[test]
fn responses_configuration_update_enables_encrypted_content_when_top_level_is_off() {
    let payload = serde_json::json!({
        "model": "gpt-6.3-astra",
        "store": false,
        "reasoning": { "effort": "none" },
        "input": [
            { "role": "user", "content": [{ "type": "input_text", "text": "turn 1" }] },
            { "type": "configuration_update", "reasoning": { "effort": "high" } },
            { "role": "user", "content": [{ "type": "input_text", "text": "turn 2" }] }
        ]
    });
    let decoded = ResponsesDecoder.decode_request(payload).expect("decode");
    let (encoded, _) = ResponsesEncoder.encode_request(decoded).expect("encode");
    let include = encoded["include"].as_array().expect("include array");
    assert!(include.iter().any(|v| v == "reasoning.encrypted_content"));
}

#[test]
fn responses_configuration_update_rejects_empty_and_invalid_fields() {
    for bad in [
        serde_json::json!({"type": "configuration_update"}),
        serde_json::json!({"type": "configuration_update", "reasoning": {}}),
        serde_json::json!({"type": "configuration_update", "reasoning": {"effort": "bogus"}}),
        serde_json::json!({"type": "configuration_update", "text": {"verbosity": "extreme"}}),
        serde_json::json!({"type": "configuration_update", "id": "", "reasoning": {"effort": "high"}}),
    ] {
        let err = ResponsesDecoder
            .decode_request(serde_json::json!({
                "model": "gpt-6.3-astra",
                "input": [
                    bad,
                    { "role": "user", "content": [{ "type": "input_text", "text": "hi" }] }
                ]
            }))
            .expect_err("invalid configuration_update must fail");
        assert!(!err.to_string().is_empty());
    }
}

#[test]
fn responses_configuration_update_folds_for_non_responses_targets() {
    use crate::transform::ProtocolTransform;
    use stravia_runtime_contract::protocol::ids::{
        ANTHROPIC_MESSAGES_2023_06_01, OPEN_RESPONSES_2026_04_24,
        OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
    };

    let payload = serde_json::json!({
        "model": "claude-sonnet-4-6",
        "reasoning": { "effort": "low" },
        "input": [
            { "role": "user", "content": [{ "type": "input_text", "text": "turn 1" }] },
            { "role": "assistant", "content": [{ "type": "output_text", "text": "ok" }] },
            {
                "type": "configuration_update",
                "reasoning": { "effort": "high" },
                "text": { "verbosity": "low" }
            },
            { "role": "user", "content": [{ "type": "input_text", "text": "turn 2" }] }
        ]
    });
    let decoded = ResponsesDecoder.decode_request(payload).expect("decode");

    // 1. OpenResponses -> OpenResponses preserves inline configuration_update
    let same_pair = ProtocolTransform::global()
        .bind(OPEN_RESPONSES_2026_04_24, OPEN_RESPONSES_2026_04_24)
        .expect("bind same");
    let resp_body = same_pair
        .encode_request(decoded.clone())
        .expect("same protocol")
        .body;
    assert_eq!(resp_body["reasoning"]["effort"], "low");
    assert_eq!(resp_body["input"][2]["type"], "configuration_update");
    assert_eq!(resp_body["input"][2]["reasoning"]["effort"], "high");

    // 2. OpenResponses -> OpenAICompatible folds effort=high and strips item
    let chat_pair = ProtocolTransform::global()
        .bind(
            OPEN_RESPONSES_2026_04_24,
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        )
        .expect("bind chat");
    let chat_body = chat_pair
        .encode_request(decoded.clone())
        .expect("chat protocol")
        .body;
    assert_eq!(chat_body["reasoning_effort"], "high");
    assert_eq!(chat_body["messages"].as_array().unwrap().len(), 3);

    // 3. OpenResponses -> AnthropicMessages strips item and folds reasoning
    let anthropic_pair = ProtocolTransform::global()
        .bind(OPEN_RESPONSES_2026_04_24, ANTHROPIC_MESSAGES_2023_06_01)
        .expect("bind anthropic");
    let anth_body = anthropic_pair
        .encode_request(decoded)
        .expect("anthropic protocol")
        .body;
    assert_eq!(anth_body["messages"].as_array().unwrap().len(), 3);
    assert!(anth_body.get("thinking").is_some());
}

#[test]
fn responses_compaction_stream_accepts_trailing_configuration_update() {
    let created = serde_json::json!({
        "type": "response.created",
        "sequence_number": 0,
        "response": {
            "id": "resp_cmp", "object": "response", "created_at": 1790129800,
            "completed_at": null, "status": "in_progress", "model": "gpt-6.3-astra",
            "incomplete_details": null, "previous_response_id": null, "instructions": null,
            "output": [], "error": null, "tools": [], "tool_choice": "auto",
            "truncation": "disabled", "parallel_tool_calls": true,
            "text": {"format": {"type": "text"}}, "top_p": null,
            "presence_penalty": null, "frequency_penalty": null, "top_logprobs": null,
            "temperature": null, "reasoning": {"effort": "low", "summary": "auto"},
            "usage": null, "max_output_tokens": null, "max_tool_calls": null,
            "store": false, "background": false, "service_tier": "default",
            "metadata": {}, "safety_identifier": null, "prompt_cache_key": null
        }
    });
    let compaction = serde_json::json!({"type": "compaction", "id": "cmp_1", "encrypted_content": "enc_payload_v2"});
    let config_update =
        serde_json::json!({"type": "configuration_update", "reasoning": {"effort": "xhigh"}});
    let completed = serde_json::json!({
        "type": "response.completed",
        "sequence_number": 5,
        "response": {
            "id": "resp_cmp", "object": "response", "created_at": 1790129800,
            "completed_at": 1790129810, "status": "completed", "model": "gpt-6.3-astra",
            "incomplete_details": null, "previous_response_id": null, "instructions": null,
            "output": [compaction, config_update],
            "error": null, "tools": [], "tool_choice": "auto",
            "truncation": "disabled", "parallel_tool_calls": true,
            "text": {"format": {"type": "text"}}, "top_p": null,
            "presence_penalty": null, "frequency_penalty": null, "top_logprobs": null,
            "temperature": null, "reasoning": {"effort": "low", "summary": "auto"},
            "usage": {
                "input_tokens": 100, "output_tokens": 20, "total_tokens": 120,
                "input_tokens_details": {"cached_tokens": 0},
                "output_tokens_details": {"reasoning_tokens": 0}
            },
            "max_output_tokens": null, "max_tool_calls": null,
            "store": false, "background": false, "service_tier": "default",
            "metadata": {}, "safety_identifier": null, "prompt_cache_key": null
        }
    });
    let sse = format!(
        "event: response.created\ndata: {created}\n\n\
         event: response.output_item.added\ndata: {{\"type\":\"response.output_item.added\",\"sequence_number\":1,\"output_index\":0,\"item\":{{\"type\":\"compaction\",\"id\":\"cmp_1\"}}}}\n\n\
         event: response.output_item.done\ndata: {{\"type\":\"response.output_item.done\",\"sequence_number\":2,\"output_index\":0,\"item\":{compaction}}}\n\n\
         event: response.output_item.added\ndata: {{\"type\":\"response.output_item.added\",\"sequence_number\":3,\"output_index\":1,\"item\":{{\"type\":\"configuration_update\"}}}}\n\n\
         event: response.output_item.done\ndata: {{\"type\":\"response.output_item.done\",\"sequence_number\":4,\"output_index\":1,\"item\":{config_update}}}\n\n\
         event: response.completed\ndata: {completed}\n\n\
         data: [DONE]\n\n"
    );

    let parsed = crate::codec::compaction::parse_responses_compaction_stream(sse.as_bytes())
        .expect("compaction stream with trailing configuration_update");
    assert_eq!(parsed.items.len(), 2);
    assert!(parsed.items[0].is_compaction());
    assert!(parsed.items[1].is_configuration_update());
    assert_eq!(
        parsed.items[1]
            .configuration_update_ref()
            .and_then(|u| u.reasoning.as_ref())
            .and_then(|r| r.level),
        Some(stravia_runtime_contract::thinking::ThinkingLevel::Xhigh)
    );
}

#[test]
fn responses_parser_and_formatter_round_trip_configuration_update_output_item() {
    let body = serde_json::json!({
        "id": "resp_cfg",
        "object": "response",
        "created_at": 1_710_000_000,
        "completed_at": 1_710_000_001,
        "status": "completed",
        "model": "gpt-6.3-astra",
        "incomplete_details": null,
        "previous_response_id": null,
        "instructions": null,
        "output": [
            {
                "type": "configuration_update",
                "reasoning": { "effort": "xhigh" }
            },
            {
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [{ "type": "output_text", "text": "Done", "annotations": [] }]
            }
        ],
        "error": null,
        "tools": [],
        "tool_choice": "auto",
        "truncation": "disabled",
        "parallel_tool_calls": true,
        "text": {"format": {"type": "text"}},
        "top_p": null,
        "presence_penalty": null,
        "frequency_penalty": null,
        "top_logprobs": null,
        "temperature": null,
        "reasoning": null,
        "usage": {
            "input_tokens": 10,
            "output_tokens": 2,
            "total_tokens": 12,
            "input_tokens_details": {"cached_tokens": 0},
            "output_tokens_details": {"reasoning_tokens": 0}
        },
        "max_output_tokens": null,
        "max_tool_calls": null,
        "store": false,
        "background": false,
        "service_tier": "default",
        "metadata": {},
        "safety_identifier": null,
        "prompt_cache_key": null
    });

    let parsed = ResponsesResponseParser.parse_response(body).expect("parse");
    assert_eq!(parsed.items.len(), 2);
    assert!(parsed.items[0].is_configuration_update());

    let formatted = crate::codec::open_responses::formatter::ResponsesResponseFormatter
        .format_response(&parsed);
    assert_eq!(
        formatted["output"][0],
        serde_json::json!({
            "type": "configuration_update",
            "reasoning": { "effort": "xhigh" }
        })
    );
}
