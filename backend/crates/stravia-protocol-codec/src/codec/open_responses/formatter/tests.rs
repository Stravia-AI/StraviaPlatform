use super::*;
use stravia_runtime_contract::protocol::ir::Usage;

#[test]
fn responses_native_items_are_never_split_as_assistant_content() {
    for wire in [
        serde_json::json!({"type":"configuration_update","text":{"verbosity":"low"}}),
        serde_json::json!({"type":"agent_message","content":[{"type":"input_text","text":"hi"}]}),
        serde_json::json!({"type":"compaction","encrypted_content":"opaque"}),
        serde_json::json!({"type":"compaction_trigger"}),
        serde_json::json!({"type":"item_reference","id":"msg_saved"}),
    ] {
        let mut item = crate::codec::open_responses::decoder::decode_input_item(&wire)
            .unwrap()
            .unwrap();
        item.role = Role::Assistant;
        assert!(split_assistant_output(&item).is_none(), "{wire}");
    }
}

#[test]
fn chat_reasoning_presence_does_not_become_a_responses_item_or_resource_field() {
    use stravia_runtime_contract::protocol::ir::vendor_ext::CHAT_REASONING_FIELD_META;

    for value in [serde_json::json!(""), serde_json::Value::Null] {
        let mut response = AiResponse::new("resp_presence", "model");
        response
            .vendor
            .ingress
            .insert(CHAT_REASONING_FIELD_META.into(), value.clone());
        response.vendor.ingress.insert(
            "__open_responses_response_profile".into(),
            serde_json::json!({"temperature": 0.4, CHAT_REASONING_FIELD_META: value}),
        );
        response.items.push(AiItem::output_text("answer"));

        let formatted = ResponsesResponseFormatter.format_response(&response);
        assert!(formatted.get(CHAT_REASONING_FIELD_META).is_none());
        assert_eq!(formatted["temperature"], 0.4);
        let output = formatted["output"].as_array().unwrap();
        assert_eq!(output.len(), 1);
        assert_eq!(output[0]["type"], "message");
        assert_eq!(output[0]["content"][0]["text"], "answer");
    }
}

#[test]
fn chat_reasoning_presence_keeps_real_reasoning_and_opaque_items() {
    use stravia_runtime_contract::protocol::ir::vendor_ext::CHAT_REASONING_FIELD_META;

    let mut response = AiResponse::new("resp_real_reasoning", "model");
    response
        .vendor
        .ingress
        .insert(CHAT_REASONING_FIELD_META.into(), Value::Null);
    response.items = vec![
        AiItem::reasoning(
            vec!["real summary".into()],
            vec!["real thought".into()],
            Some("opaque-signature".into()),
        ),
        AiItem::unknown(serde_json::json!({"type": "stravia:agent_result", "result": "kept"})),
    ];

    let formatted = ResponsesResponseFormatter.format_response(&response);
    assert!(formatted.get(CHAT_REASONING_FIELD_META).is_none());
    let output = formatted["output"].as_array().unwrap();
    assert_eq!(output.len(), 2);
    assert_eq!(output[0]["type"], "reasoning");
    assert_eq!(output[0]["summary"][0]["text"], "real summary");
    assert_eq!(output[0]["content"][0]["text"], "real thought");
    assert_eq!(output[0]["encrypted_content"], "opaque-signature");
    assert_eq!(output[1]["type"], "stravia:agent_result");
    assert_eq!(output[1]["result"], "kept");
}

#[test]
fn tool_outputs_omit_unsupported_payloads_and_keep_supported_parts() {
    let content_blocks = |call_id: &str, content| AiItem {
        role: stravia_runtime_contract::protocol::ir::Role::Tool,
        content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
            tool_use_id: call_id.into(),
            content,
            content_kind: Some(
                stravia_runtime_contract::protocol::ir::ToolResultContentKind::ContentBlocks,
            ),
            is_error: None,
            cache_control: None,
        }]),
        tool_calls: None,
        tool_call_id: Some(call_id.into()),
        meta: None,
    };
    let mut response = AiResponse::new("resp_tools", "model");
    response.items = vec![
        AiItem::function_call_output("business", serde_json::json!({"rows": 2})),
        content_blocks(
            "dropped",
            serde_json::json!([{"type": "input_audio", "data": "aGk="}]),
        ),
        content_blocks(
            "mixed",
            serde_json::json!([
                {"type": "input_text", "text": "kept"},
                {"type": "input_audio", "data": "aGk="},
                {"type": "input_image", "image_url": "https://example.test/img.png", "detail": "auto"},
                {"type": "input_file", "file_url": "https://example.test/file.pdf"}
            ]),
        ),
        AiItem::function_call_output("empty_string", serde_json::json!("")),
    ];
    let formatted = ResponsesResponseFormatter.format_response(&response);
    let output = formatted["output"].as_array().unwrap();
    assert_eq!(output.len(), 3);
    assert_eq!(output[0]["call_id"], "business");
    assert_eq!(
        serde_json::from_str::<Value>(output[0]["output"].as_str().unwrap()).unwrap(),
        serde_json::json!({"rows": 2})
    );
    assert_eq!(output[1]["call_id"], "mixed");
    assert_eq!(
        output[1]["output"],
        serde_json::json!([
            {"type": "input_text", "text": "kept"},
            {"type": "input_image", "image_url": "https://example.test/img.png", "detail": "auto"},
            {"type": "input_file", "file_url": "https://example.test/file.pdf"}
        ])
    );
    assert_eq!(output[2]["call_id"], "empty_string");
    assert_eq!(output[2]["output"], "");
}

#[test]
fn mixed_assistant_response_keeps_text_when_media_is_unsupported() {
    let mut item = AiItem::output_text("unused");
    item.content = MessageContent::Blocks(vec![
        ContentBlock::Image {
            source: stravia_runtime_contract::protocol::ir::MediaSource::Url(
                "https://example.test/img.png".into(),
            ),
            detail: None,
            cache_control: None,
        },
        ContentBlock::Text {
            text: std::sync::Arc::new("kept".into()),
            cache_control: None,
        },
    ]);
    let mut response = AiResponse::new("resp_mixed", "model");
    response.items = vec![item];
    let formatted = ResponsesResponseFormatter.format_response(&response);
    assert_eq!(formatted["output"].as_array().unwrap().len(), 1);
    assert_eq!(
        formatted["output"][0]["content"].as_array().unwrap().len(),
        1
    );
    assert_eq!(formatted["output"][0]["content"][0]["text"], "kept");
}

#[test]
fn mixed_assistant_response_preserves_reasoning_text_and_all_unique_calls() {
    let mut item = AiItem::reasoning(
        vec!["summary".into()],
        vec!["thought".into()],
        Some("cipher".into()),
    );
    let MessageContent::Blocks(blocks) = &mut item.content else {
        unreachable!()
    };
    blocks.push(ContentBlock::Text {
        text: std::sync::Arc::new("answer".into()),
        cache_control: None,
    });
    blocks.push(ContentBlock::ToolUse {
        id: "first".into(),
        name: "lookup".into(),
        input: serde_json::json!({"q": "x"}),
        cache_control: None,
    });
    item.tool_calls = Some(vec![
        stravia_runtime_contract::protocol::ir::ToolCall {
            id: "first".into(),
            name: "lookup".into(),
            arguments: "{}".into(),
            format: Default::default(),
        },
        stravia_runtime_contract::protocol::ir::ToolCall {
            id: "second".into(),
            name: "read".into(),
            arguments: "{}".into(),
            format: Default::default(),
        },
    ]);
    let mut response = AiResponse::new("resp_mixed_native", "model");
    response.items.push(item);
    let formatted = ResponsesResponseFormatter.format_response(&response);
    let output = formatted["output"].as_array().unwrap();
    assert_eq!(output.len(), 4);
    assert_eq!(output[0]["type"], "reasoning");
    assert_eq!(output[0]["content"][0]["text"], "thought");
    assert_eq!(output[0]["encrypted_content"], "cipher");
    assert_eq!(output[1]["type"], "message");
    assert_eq!(output[1]["content"][0]["text"], "answer");
    assert_eq!(output[2]["call_id"], "first");
    assert_eq!(output[3]["call_id"], "second");
    assert_eq!(
        serde_json::from_str::<Value>(output[2]["arguments"].as_str().unwrap()).unwrap(),
        serde_json::json!({"q": "x"})
    );
    for (index, item) in output.iter().enumerate() {
        assert!(
            !output[..index]
                .iter()
                .any(|previous| previous["id"] == item["id"])
        );
    }
    let stamped = stamp_output_graph_ids(&response);
    assert_eq!(stamped.len(), 4);
    assert!(stamped.iter().all(|item| item.id_ref().is_some()));
}

#[test]
fn formats_optional_usage_as_unknown_or_explicit_zero() {
    #[derive(serde::Deserialize)]
    #[allow(dead_code)]
    struct TypedUsage {
        input_tokens: i64,
        output_tokens: i64,
        total_tokens: i64,
        input_tokens_details: InputDetails,
        output_tokens_details: OutputDetails,
    }
    #[derive(serde::Deserialize)]
    #[allow(dead_code)]
    struct InputDetails {
        cached_tokens: i64,
        cache_write_tokens: Option<i64>,
    }
    #[derive(serde::Deserialize)]
    #[allow(dead_code)]
    struct OutputDetails {
        reasoning_tokens: i64,
    }

    for (known, cached, reasoning, cache_write, expected) in [
        (false, Some(4), Some(2), Some(5), serde_json::json!(null)),
        (
            true,
            None,
            None,
            None,
            serde_json::json!({
                "input_tokens": 12, "output_tokens": 3, "total_tokens": 15,
                "input_tokens_details": {"cached_tokens": 0},
                "output_tokens_details": {"reasoning_tokens": 0}
            }),
        ),
        (
            true,
            None,
            Some(2),
            Some(5),
            serde_json::json!({
                "input_tokens": 12, "output_tokens": 3, "total_tokens": 15,
                "input_tokens_details": {"cached_tokens": 0, "cache_write_tokens": 5},
                "output_tokens_details": {"reasoning_tokens": 2}
            }),
        ),
        (
            true,
            Some(4),
            None,
            Some(5),
            serde_json::json!({
                "input_tokens": 12, "output_tokens": 3, "total_tokens": 15,
                "input_tokens_details": {"cached_tokens": 4, "cache_write_tokens": 5},
                "output_tokens_details": {"reasoning_tokens": 0}
            }),
        ),
        (
            true,
            Some(0),
            Some(0),
            None,
            serde_json::json!({
                "input_tokens": 12, "output_tokens": 3, "total_tokens": 15,
                "input_tokens_details": {"cached_tokens": 0},
                "output_tokens_details": {"reasoning_tokens": 0}
            }),
        ),
        (
            true,
            Some(0),
            Some(0),
            Some(0),
            serde_json::json!({
                "input_tokens": 12, "output_tokens": 3, "total_tokens": 15,
                "input_tokens_details": {"cached_tokens": 0, "cache_write_tokens": 0},
                "output_tokens_details": {"reasoning_tokens": 0}
            }),
        ),
        (
            true,
            Some(4),
            Some(2),
            Some(5),
            serde_json::json!({
                "input_tokens": 12, "output_tokens": 3, "total_tokens": 15,
                "input_tokens_details": {"cached_tokens": 4, "cache_write_tokens": 5},
                "output_tokens_details": {"reasoning_tokens": 2}
            }),
        ),
    ] {
        let mut response = AiResponse::new("resp_optional_usage", "model");
        response.usage = Usage {
            prompt_tokens: 12,
            completion_tokens: 3,
            total_tokens: 15,
            required_components_known: known,
            cache_read_tokens: cached,
            cache_creation_tokens: cache_write,
            reasoning_tokens: reasoning,
            ..Usage::default()
        };

        let formatted = ResponsesResponseFormatter.format_response(&response);
        assert_eq!(formatted["usage"], expected);
        serde_json::from_value::<Option<TypedUsage>>(formatted["usage"].clone())
            .expect("usage must deserialize with integer detail counts");
    }
}

#[test]
fn formats_cache_write_tokens_when_known() {
    let mut response = AiResponse::new("resp_usage", "model");
    response.usage = Usage {
        prompt_tokens: 12,
        completion_tokens: 3,
        total_tokens: 15,
        required_components_known: true,
        cache_read_tokens: Some(4),
        cache_creation_tokens: Some(5),
        reasoning_tokens: Some(2),
        ..Usage::default()
    };

    let formatted = ResponsesResponseFormatter.format_response(&response);
    assert_eq!(
        formatted["usage"]["input_tokens_details"],
        serde_json::json!({"cached_tokens": 4, "cache_write_tokens": 5})
    );
}

#[test]
fn preserves_platform_owned_response_items() {
    let mut response = AiResponse::new("response-1", "model-1");
    response.items = vec![
        stravia_runtime_contract::protocol::ir::AiItem::unknown(serde_json::json!({
            "type": "stravia:agent_result",
            "path": "stravia://turns/aaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        })),
        stravia_runtime_contract::protocol::ir::AiItem::output_text("done"),
    ];

    let formatted = ResponsesResponseFormatter.format_response(&response);

    assert_eq!(formatted["output"][0]["type"], "stravia:agent_result");
    assert_eq!(
        formatted["output"][0]["path"],
        "stravia://turns/aaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    );
    assert_eq!(formatted["output"][1]["content"][0]["text"], "done");
}

#[test]
fn response_resource_has_dated_required_keys_and_effective_defaults() {
    let response = AiResponse::new("resp_gateway", "logical-model");
    let formatted = ResponsesResponseFormatter.format_response(&response);

    for key in [
        "id",
        "object",
        "created_at",
        "completed_at",
        "status",
        "incomplete_details",
        "model",
        "previous_response_id",
        "instructions",
        "output",
        "error",
        "tools",
        "tool_choice",
        "truncation",
        "parallel_tool_calls",
        "text",
        "top_p",
        "presence_penalty",
        "frequency_penalty",
        "top_logprobs",
        "temperature",
        "reasoning",
        "usage",
        "max_output_tokens",
        "max_tool_calls",
        "store",
        "background",
        "service_tier",
        "metadata",
        "safety_identifier",
        "prompt_cache_key",
    ] {
        assert!(formatted.get(key).is_some(), "missing required key {key}");
    }
    assert!(formatted.get("output_text").is_none());
    assert_eq!(formatted["id"], "resp_gateway");
    assert_eq!(formatted["model"], "logical-model");
    assert_eq!(formatted["temperature"], 1.0);
    assert_eq!(formatted["top_p"], 1.0);
    assert_eq!(formatted["presence_penalty"], 0.0);
    assert_eq!(formatted["frequency_penalty"], 0.0);
    assert_eq!(formatted["top_logprobs"], 0);
    assert_eq!(formatted["parallel_tool_calls"], true);
    assert_eq!(formatted["truncation"], "disabled");
    assert_eq!(formatted["service_tier"], "default");
    assert_eq!(formatted["tool_choice"], "auto");
    assert_eq!(
        formatted["text"],
        serde_json::json!({"format": {"type": "text"}})
    );
    assert_eq!(formatted["tools"], serde_json::json!([]));
    assert_eq!(formatted["metadata"], serde_json::json!({}));
    assert_eq!(formatted["store"], false);
    assert_eq!(formatted["background"], false);
    assert!(formatted["usage"].is_null());
}

#[test]
fn response_resource_echoes_effective_request_and_incomplete_status() {
    let mut response = AiResponse::new("resp_gateway", "logical-model");
    response.stop_reason = Some("length".into());
    response.vendor.ingress.insert(
        "__open_responses_effective_request".into(),
        serde_json::json!({
            "previous_response_id": "resp_parent",
            "instructions": "Be concise.",
            "temperature": 0.2,
            "store": false,
            "metadata": {"tenant": "acme"},
            "safety_identifier": "safe-user"
        }),
    );

    let formatted = ResponsesResponseFormatter.format_response(&response);

    assert_eq!(formatted["status"], "incomplete");
    assert_eq!(formatted["previous_response_id"], "resp_parent");
    assert_eq!(formatted["instructions"], "Be concise.");
    assert_eq!(formatted["temperature"], 0.2);
    assert_eq!(formatted["store"], false);
    assert_eq!(formatted["metadata"]["tenant"], "acme");
    assert_eq!(formatted["safety_identifier"], "safe-user");
}

#[test]
fn response_resource_preserves_failed_terminal_state_without_raw_provider_error() {
    let mut response = AiResponse::new("resp_gateway", "logical-model");
    response.vendor.egress.insert(
        "__open_responses_terminal".into(),
        serde_json::json!({
            "status": "failed",
            "error": {"message": "secret provider payload"}
        }),
    );

    let formatted = ResponsesResponseFormatter.format_response(&response);

    assert_eq!(formatted["status"], "failed");
    assert_eq!(formatted["error"]["code"], "upstream_response_failed");
    assert_eq!(
        formatted["error"]["message"],
        "The selected Provider failed the response."
    );
    assert!(!formatted.to_string().contains("secret provider payload"));
}
#[test]
fn clears_text_metadata_when_canonical_text_changes() {
    let mut response = AiResponse::new("resp_gateway", "logical-model");
    response.items = vec![stravia_runtime_contract::protocol::ir::AiItem {
        role: Role::Assistant,
        content: MessageContent::Blocks(vec![ContentBlock::Text {
            text: "after".to_owned().into(),
            cache_control: None,
        }]),
        tool_calls: None,
        tool_call_id: None,
        meta: Some(
            stravia_runtime_contract::protocol::ir::AiItemMetadata::boxed(serde_json::json!({
                "id": "msg_provider",
                "status": "completed",
                "phase": "final_answer",
                "__open_responses_content": [{
                    "type": "output_text",
                    "text": "before",
                    "annotations": [{"type": "url_citation", "url": "https://example.test"}],
                    "logprobs": [{"token": "before", "logprob": -0.1}]
                }]
            })),
        ),
    }];

    let formatted = ResponsesResponseFormatter.format_response(&response);

    assert_eq!(formatted["output"][0]["id"], "msg_provider");
    assert_eq!(formatted["output"][0]["phase"], "final_answer");
    assert_eq!(formatted["output"][0]["content"][0]["text"], "after");
    assert_eq!(
        formatted["output"][0]["content"][0]["annotations"],
        serde_json::json!([])
    );
    assert_eq!(
        formatted["output"][0]["content"][0]["logprobs"],
        serde_json::json!([])
    );
}

#[test]
fn anthropic_signed_thinking_response_keeps_public_reasoning_without_ciphertext() {
    use crate::transform::ProtocolTransform;
    use stravia_runtime_contract::protocol::ids::{
        ANTHROPIC_MESSAGES_2023_06_01, OPEN_RESPONSES_2026_04_24,
    };

    let pair = ProtocolTransform::global()
        .bind(OPEN_RESPONSES_2026_04_24, ANTHROPIC_MESSAGES_2023_06_01)
        .expect("registered protocol pair");
    let response = pair
        .decode_response(serde_json::json!({
            "id": "msg_signed", "type": "message", "role": "assistant",
            "model": "claude-model",
            "content": [
                {"type": "thinking", "thinking": "Inspect the fixture.", "signature": "ClaudeSig"},
                {"type": "text", "text": "The answer."}
            ],
            "stop_reason": "end_turn", "stop_sequence": null,
            "usage": {"input_tokens": 8, "output_tokens": 5}
        }))
        .expect("decode Anthropic signed thinking response");
    let formatted = pair
        .encode_response(&response)
        .expect("encode Responses output");
    let output = formatted["output"].as_array().expect("output items");
    assert_eq!(
        output
            .iter()
            .map(|item| item["type"].as_str())
            .collect::<Vec<_>>(),
        [Some("reasoning"), Some("message")]
    );
    assert_eq!(
        output[0]["content"],
        serde_json::json!([
            {"type": "reasoning_text", "text": "Inspect the fixture."}
        ])
    );
    assert!(output[0].get("encrypted_content").is_none());
    assert_eq!(output[1]["content"][0]["text"], "The answer.");
}

#[test]
fn preserves_canonical_item_order_without_collapsing_messages() {
    let mut response = AiResponse::new("resp_gateway", "logical-model");
    response.items = vec![
        stravia_runtime_contract::protocol::ir::AiItem::output_text("answer"),
        stravia_runtime_contract::protocol::ir::AiItem::function_call(
            stravia_runtime_contract::protocol::ir::ToolCall {
                id: "call_1".into(),
                name: "lookup".into(),
                arguments: "{}".into(),
                format: Default::default(),
            },
        ),
        stravia_runtime_contract::protocol::ir::AiItem::thinking(
            "reasoning",
            Some("opaque".into()),
        ),
    ];

    let formatted = ResponsesResponseFormatter.format_response(&response);
    let types = formatted["output"]
        .as_array()
        .expect("output")
        .iter()
        .map(|item| item["type"].as_str().expect("type"))
        .collect::<Vec<_>>();

    assert_eq!(types, ["message", "function_call", "reasoning"]);
    assert_eq!(formatted["output"][2]["content"][0]["text"], "reasoning");
    assert!(formatted["output"][2].get("encrypted_content").is_none());
}
#[test]
fn encodes_function_output_arrays_with_dated_content_shapes() {
    let mut response = AiResponse::new("resp_gateway", "logical-model");
    response.items = vec![stravia_runtime_contract::protocol::ir::AiItem {
        role: Role::Tool,
        content: MessageContent::Blocks(vec![
            ContentBlock::Text {
                text: "tool text".to_owned().into(),
                cache_control: None,
            },
            ContentBlock::Image {
                source: stravia_runtime_contract::protocol::ir::MediaSource::Url(
                    "https://example.test/image.png".into(),
                ),
                detail: Some("high".into()),
                cache_control: None,
            },
        ]),
        tool_calls: None,
        tool_call_id: Some("call_1".into()),
        meta: None,
    }];

    let formatted = ResponsesResponseFormatter.format_response(&response);

    assert_eq!(
        formatted["output"][0]["output"][0],
        serde_json::json!({"type": "input_text", "text": "tool text"})
    );
    assert_eq!(
        formatted["output"][0]["output"][1],
        serde_json::json!({
            "type": "input_image",
            "image_url": "https://example.test/image.png",
            "detail": "high"
        })
    );
}

#[test]
fn recovers_response_ids_from_function_call_output_item_ids() {
    assert_eq!(
        response_id_from_gateway_item_id("fco_responseid_3"),
        Some("responseid".into())
    );
}

#[test]
fn preserves_nonterminal_dated_response_states() {
    for status in ["queued", "in_progress"] {
        let mut response = AiResponse::new("resp_gateway", "logical-model");
        response.vendor.egress.insert(
            "__open_responses_terminal".into(),
            serde_json::json!({
                "status": status,
                "incomplete_details": null
            }),
        );

        let formatted = ResponsesResponseFormatter.format_response(&response);
        assert_eq!(formatted["status"], status);
        assert_eq!(formatted["completed_at"], Value::Null);
    }
}
