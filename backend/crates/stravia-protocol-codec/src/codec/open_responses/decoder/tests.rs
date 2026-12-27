use super::*;

#[test]
fn message_text_fidelity_survives_plain_and_media_content() {
    let text = ["first\n", "", "🙂\tlast"];
    for with_image in [false, true] {
        let mut content: Vec<Value> = text
            .iter()
            .map(|text| serde_json::json!({"type": "input_text", "text": text}))
            .collect();
        if with_image {
            content.insert(
                1,
                serde_json::json!({
                    "type": "input_image",
                    "image_url": "data:image/png;base64,YQ=="
                }),
            );
        }
        let item = decode_input_item(&serde_json::json!({
            "type": "message", "role": "user", "content": content
        }))
        .unwrap()
        .unwrap();
        match item.content {
            MessageContent::Text(actual) => {
                assert!(!with_image);
                assert_eq!(actual.as_str(), text.concat());
            }
            MessageContent::Blocks(blocks) => {
                assert!(with_image);
                assert!(matches!(&blocks[1], ContentBlock::Image { .. }));
                let actual: Vec<&str> = blocks
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect();
                assert_eq!(actual, text);
            }
        }
    }
}

#[test]
fn accepts_codex_rolling_request_extensions() {
    let request = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "logical-model",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "hello"}]
            }],
            "tools": [
                {
                    "type": "function",
                    "name": "shell_command",
                    "description": "Run a command",
                    "parameters": {"type": "object"}
                },
                {
                    "type": "namespace",
                    "name": "multi_agent_v1",
                    "tools": [{
                        "type": "function",
                        "name": "spawn_agent",
                        "parameters": {"type": "object"}
                    }]
                },
                {"type": "web_search"}
            ],
            "tool_choice": "auto",
            "reasoning": {"effort": "high", "summary": "auto"},
            "include": ["reasoning.encrypted_content"],
            "client_metadata": {
                "session_id": "session",
                "turn_id": "turn"
            },
            "stream": true
        }))
        .expect("Codex rolling Responses extensions should be accepted");

    assert_eq!(
        request.reasoning.level,
        Some(stravia_runtime_contract::thinking::ThinkingLevel::High)
    );
    assert_eq!(request.parameters.session.id.as_deref(), Some("session"));
    assert_eq!(request.parameters.session.turn_id.as_deref(), Some("turn"));
    assert_eq!(request.parameters.native_tools.len(), 2);
    assert_eq!(
        request
            .tools
            .as_ref()
            .expect("function tools")
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        vec!["shell_command"]
    );
}

#[test]
fn rolling_tools_are_preserved_and_client_function_names_remain_independent() {
    for tool_type in ["web_search", "web_search_2025_08_26", "web_search_preview"] {
        let parsed = parse_tools(Some(&serde_json::json!([{"type": tool_type}])))
            .expect("rolling hosted tool");
        assert!(matches!(parsed.native_tools[0], NativeTool::WebSearch(_)));
    }
    assert!(
        parse_tools(Some(&serde_json::json!([{"type": "vendor:unknown"}])))
            .expect("unsupported tools are dropped")
            .native_tools
            .is_empty()
    );

    let ParsedTools {
        tools,
        native_tools,
    } = parse_tools(Some(&serde_json::json!([
        { "type": "web_search" },
        {
            "type": "function",
            "name": "web_search",
            "parameters": { "type": "object" }
        }
    ])))
    .expect("client function and Provider-native tool");
    assert_eq!(tools.expect("function tools")[0].name, "web_search");
    assert!(matches!(native_tools[0], NativeTool::WebSearch(_)));
}

#[test]
fn response_input_message_preserves_inline_images_in_stable_order() {
    let request = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "parent",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "inspect"},
                    {
                        "type": "input_image",
                        "image_url": "data:image/png;base64,aW1hZ2U=",
                        "detail": "high"
                    }
                ]
            }]
        }))
        .expect("Responses request");

    assert!(matches!(
        request.items.as_slice(),
        [AiItem {
            content: MessageContent::Blocks(blocks),
            ..
        }] if matches!(
            blocks.as_slice(),
            [
                stravia_runtime_contract::protocol::ir::ContentBlock::Text { text, .. },
                stravia_runtime_contract::protocol::ir::ContentBlock::Image {
                    source: stravia_runtime_contract::protocol::ir::MediaSource::Base64 { media_type, data },
                    detail: Some(detail),
                    ..
                }
            ] if text.as_str() == "inspect" && media_type == "image/png" && data == "aW1hZ2U=" && detail == "high"
        )
    ));
}

#[test]
fn top_level_instructions_are_not_inserted_into_message_history() {
    let request = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "logical-model",
            "instructions": "Follow the request-level contract.",
            "input": "hello"
        }))
        .expect("Open Responses request");

    assert_eq!(
        request.instructions.as_deref(),
        Some("Follow the request-level contract.")
    );
    assert!(!request.parameters.resets(ParameterReset::Instructions));
    for instructions in [serde_json::json!(""), serde_json::Value::Null] {
        let cleared = ResponsesDecoder
            .decode_request(serde_json::json!({
                "previous_response_id": "resp_previous",
                "instructions": instructions,
                "input": "continue"
            }))
            .expect("explicit reset");
        assert!(cleared.parameters.resets(ParameterReset::Instructions));
    }
    assert_eq!(request.items.len(), 1);
    assert_eq!(request.items[0].role, Role::User);
}

#[test]
fn developer_role_remains_distinct_in_canonical_messages() {
    let request = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "logical-model",
            "input": [{
                "type": "message",
                "role": "developer",
                "content": "Prefer repository conventions."
            }]
        }))
        .expect("Open Responses request");

    assert_eq!(request.items[0].role, Role::Developer);
}

#[test]
fn continuation_may_omit_model_and_input() {
    let request = ResponsesDecoder
        .decode_request(serde_json::json!({
            "previous_response_id": "resp_parent",
            "model": null,
            "input": null
        }))
        .expect("continuation request");

    assert!(request.model.is_empty());
    assert!(request.items.is_empty());
    assert_eq!(
        request
            .parameters
            .continuation
            .as_ref()
            .and_then(Continuation::previous_response_id),
        Some("resp_parent")
    );
}

#[test]
fn resolves_item_references_from_the_current_request_graph() {
    let request = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "logical-model",
            "input": [
                {
                    "type": "message",
                    "id": "msg_local",
                    "role": "user",
                    "content": "repeat me"
                },
                {"type": "item_reference", "id": "msg_local"}
            ]
        }))
        .expect("current item reference");

    assert_eq!(request.items.len(), 2);
    assert_eq!(request.items[0].content.to_text(), "repeat me");
    assert_eq!(request.items[1].content.to_text(), "repeat me");
    assert_eq!(request.items[1].id_ref(), Some("msg_local"));
}

#[test]
fn forward_references_use_the_last_named_item_without_replacing_earlier_messages() {
    let request = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "logical-model",
            "input": [
                {"id": "msg"},
                {"id": "msg", "role": "user", "content": "first"},
                {"role": "user", "content": "middle"},
                {"id": "msg", "role": "assistant", "content": "last"},
                {"type": "item_reference", "id": "msg"}
            ]
        }))
        .unwrap();
    let text: Vec<_> = request.items.iter().map(|i| i.content.to_text()).collect();
    assert_eq!(text, ["last", "first", "middle", "last", "last"]);
    assert_eq!(request.items[0].role, Role::Assistant);
    assert_eq!(request.items[1].role, Role::User);
}

#[test]
fn preserves_fields_added_after_the_dated_protocol() {
    let request = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "logical-model",
            "input": "hello",
            "conversation": "conv_123"
        }))
        .expect("rolling provider field");

    assert_eq!(
        request.parameters.continuation,
        Some(Continuation::Conversation("conv_123".into()))
    );
}

#[test]
fn rejects_mistyped_known_request_fields() {
    for (field, value) in [
        ("stream", serde_json::json!("false")),
        ("store", serde_json::json!("false")),
        ("temperature", serde_json::json!("cold")),
        ("max_output_tokens", serde_json::json!(-1)),
        ("instructions", serde_json::json!(["not", "text"])),
        ("metadata", serde_json::json!("not-an-object")),
        ("include", serde_json::json!("not-an-array")),
    ] {
        let mut body = serde_json::json!({
            "model": "logical-model",
            "input": "hello"
        });
        body[field] = value;
        let error = ResponsesDecoder
            .decode_request(body)
            .expect_err("mistyped known field must fail");
        assert!(
            error.to_string().contains(field),
            "error did not identify {field}: {error}"
        );
    }
}
#[test]
fn accepts_nullable_dated_integer_controls() {
    let request = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "logical-model",
            "input": "hello",
            "max_output_tokens": null,
            "max_tool_calls": null,
            "top_logprobs": null
        }))
        .expect("nullable integer controls");

    assert_eq!(request.generation.max_tokens, None);
    assert_eq!(request.parameters.max_tool_calls, None);
    assert_eq!(request.parameters.logprobs, None);
    for reset in [
        ParameterReset::MaxTokens,
        ParameterReset::MaxToolCalls,
        ParameterReset::Logprobs,
    ] {
        assert!(request.parameters.resets(reset));
    }
}

#[test]
fn unsupported_controls_are_dropped_without_rejecting_supported_intent() {
    let request = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "gpt", "input": "hello",
            "service_tier": "scale",
            "prompt_cache_retention": "vendor-specific",
            "truncation": "vendor-specific",
            "include": ["file_search_call.results"],
            "tools": [{"type": "file_search"}, {"type": "mcp"}, {"type": "computer"}],
            "tool_choice": {"type": "file_search"},
            "metadata": {"tenant": "acme", "nested": {"private": true}},
        }))
        .unwrap();
    assert!(request.parameters.service_tier.is_none());
    assert!(request.parameters.cache.retention.is_none());
    assert!(request.parameters.truncation.is_none());
    assert!(request.parameters.native_tools.is_empty());
    assert!(request.tool_choice.is_none());
    assert_eq!(
        request.parameters.metadata,
        Some([("tenant".into(), "acme".into())].into())
    );
}

#[test]
fn rejects_integer_fields_that_exceed_canonical_width() {
    for field in ["max_output_tokens", "max_tool_calls", "top_logprobs"] {
        let mut body = serde_json::json!({
            "model": "logical-model",
            "input": "hello",
        });
        body[field] = serde_json::json!(u64::from(u32::MAX) + 1);
        let error = ResponsesDecoder
            .decode_request(body)
            .expect_err("oversized integer must fail");
        assert!(
            error.to_string().contains(field),
            "error did not identify {field}: {error}"
        );
    }
}

#[test]
fn explicit_empty_tools_remains_an_override() {
    let request = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "logical-model",
            "input": "hello",
            "tools": [],
        }))
        .expect("request with explicit empty tools");

    assert_eq!(request.tools, Some(Vec::new()));
    assert!(request.parameters.resets(ParameterReset::NativeTools));
}

#[test]
fn decodes_dated_named_and_allowed_tool_choices() {
    let named = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "logical-model",
            "input": "hello",
            "tool_choice": {"type": "function", "name": "lookup"},
        }))
        .expect("dated named tool choice");
    assert!(matches!(
        named.tool_choice,
        Some(ToolChoice::Named { ref name }) if name == "lookup"
    ));

    let allowed_value = serde_json::json!({
        "type": "allowed_tools",
        "mode": "required",
        "tools": [{"type": "function", "name": "lookup"}],
    });
    let allowed = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "logical-model",
            "input": "hello",
            "tool_choice": allowed_value.clone(),
        }))
        .expect("dated allowed_tools choice");
    assert!(matches!(
        allowed.tool_choice,
        Some(ToolChoice::Allowed { ref names, required: true }) if names == &["lookup".to_owned()]
    ));

    ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "logical-model",
            "input": "hello",
            "tool_choice": {"type": "function", "function": {"name": "lookup"}},
        }))
        .expect("unsupported choice shape is dropped");
}

#[test]
fn rejects_ambiguous_or_unsupported_input_audio() {
    use serde_json::json;
    for part in [
        json!({"type":"input_audio"}),
        json!({"type":"input_audio","file_id":" "}),
        json!({"type":"input_audio","file_id":123}),
        json!({"type":"input_audio","audio_url":"https://example.test/audio.wav"}),
        json!({"type":"input_audio","audio_url":"data:audio/wav;base64,"}),
        json!({"type":"input_audio","audio_url":"data:image/png;base64,YQ=="}),
        json!({"type":"input_audio","audio_url":"data:audio/wav;base64,YQ==","file_id":"file-a"}),
        json!({"type":"input_audio","input_audio":{"format":"wav","data":"YQ=="}}),
    ] {
        let error = decode_input_item(&json!({"role":"user","content":[part]})).unwrap_err();
        assert!(error.to_string().contains("input_audio"), "{error}");
    }
}

#[test]
fn rejects_input_video_in_message_content() {
    let error = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "logical-model",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_video",
                    "video_url": "data:video/mp4;base64,AA==",
                }],
            }],
        }))
        .expect_err("dated message content union excludes input_video");

    assert!(error.to_string().contains("input_video"));
}

#[test]
fn ignores_unknown_nested_fields() {
    ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "logical-model",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": "hello",
                    "content_extension": true
                }],
                "item_extension": true
            }],
            "reasoning": {"effort": "high", "reasoning_extension": true},
            "stream_options": {
                "include_obfuscation": true,
                "stream_extension": true
            },
            "text": {
                "format": {"type": "text", "format_extension": true},
                "text_extension": true
            },
            "tools": [{
                "type": "function",
                "name": "lookup",
                "tool_extension": true
            }]
        }))
        .expect("unknown fields must be ignored");
}

#[test]
fn rejects_invalid_known_function_tool_fields() {
    ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "logical-model",
            "input": "hello",
            "tools": [{
                "type": "function",
                "name": "lookup",
                "strict": "yes"
            }]
        }))
        .expect_err("invalid known field must fail");
}

#[test]
fn reasoning_input_ignores_only_empty_or_missing_encrypted_content() {
    for (wire, expected) in [
        (None, None),
        (Some(""), None),
        (Some("opaque"), Some("opaque")),
    ] {
        let mut item = serde_json::json!({"type":"reasoning", "summary":[]});
        if let Some(value) = wire {
            item["encrypted_content"] = value.into();
        }
        let decoded = super::decode_input_item(&item).unwrap().unwrap();
        assert_eq!(decoded.reasoning_ref().unwrap().2, expected, "{wire:?}");
    }
}

#[test]
fn preserves_reasoning_as_an_ordered_graph_item() {
    let request = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "logical-model",
            "input": [
                {
                    "type": "reasoning",
                    "id": "rs_1",
                    "summary": [{"type": "summary_text", "text": "private reasoning"}],
                    "content": [{"type": "reasoning_text", "text": "full reasoning"}],
                    "encrypted_content": "opaque"
                },
                {
                    "type": "message",
                    "role": "developer",
                    "content": [{"type": "input_text", "text": "new instruction"}]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "answer"}]
                }
            ]
        }))
        .expect("dated request");

    let (summary, content, encrypted) = request.items[0]
        .reasoning_ref()
        .expect("typed reasoning item");
    assert_eq!(summary, ["private reasoning"]);
    assert_eq!(content, ["full reasoning"]);
    assert_eq!(encrypted, Some("opaque"));
    assert_eq!(request.items[0].id_ref(), Some("rs_1"));
    assert_eq!(request.items[1].role, Role::Developer);
    assert_eq!(request.items[2].role, Role::Assistant);
    let (encoded, _) = super::super::encoder::ResponsesEncoder
        .encode_request(request)
        .expect("encode dated request");
    assert_eq!(
        encoded["input"][0]["summary"][0]["text"],
        "private reasoning"
    );
    assert_eq!(encoded["input"][0]["encrypted_content"], "opaque");
    assert_eq!(encoded["input"][0]["content"], serde_json::json!([]));
    assert_eq!(encoded["input"][1]["role"], "assistant");
    assert_eq!(
        encoded["input"][1]["content"],
        serde_json::json!([
            {"type":"output_text","text":"full reasoning"}
        ])
    );
    assert_eq!(encoded["input"][2]["role"], "developer");
    assert_eq!(encoded["input"][2]["content"][0]["text"], "new instruction");
    assert_eq!(encoded["input"][3]["content"][0]["text"], "answer");
}
#[test]
fn input_image_null_detail_is_treated_as_omitted() {
    let request = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "logical-model",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_image",
                    "image_url": "https://example.test/image.png",
                    "detail": null
                }]
            }]
        }))
        .expect("schema-valid null detail");
    let MessageContent::Blocks(blocks) = &request.items[0].content else {
        panic!("image block");
    };
    assert!(matches!(
        &blocks[0],
        ContentBlock::Image { detail: None, .. }
    ));
}

#[test]
fn rejects_message_content_without_a_type_discriminator() {
    ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "logical-model",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{"text": "ambiguous"}]
            }]
        }))
        .expect_err("untyped message content must fail");
}

#[test]
fn rejects_malformed_dated_text_blocks() {
    for block in [
        serde_json::json!({"type": "input_text"}),
        serde_json::json!({"type": "input_text", "text": 42}),
    ] {
        ResponsesDecoder
            .decode_request(serde_json::json!({
                "model": "logical-model",
                "input": [{
                    "type": "message",
                    "role": "user",
                    "content": [block]
                }]
            }))
            .expect_err("malformed dated text block must fail");
    }
}

#[test]
fn client_function_call_arguments_pass_through_verbatim_even_when_not_json() {
    // 客户端入参是逐字字节：平台已下发的字节必须原样往返，
    // 不补全、不拒绝。
    let request = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "logical-model",
            "input": [
                {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "run the probe"}]
                },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "local_probe",
                    "arguments": "{\"path\":\"/tmp/x\""
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "done"
                }
            ]
        }))
        .expect("client tool arguments are opaque and must pass through verbatim");

    let arguments = request
        .items
        .iter()
        .flat_map(|item| item.tool_calls.iter().flatten())
        .map(|call| call.arguments.as_str())
        .collect::<Vec<_>>();
    assert_eq!(arguments, ["{\"path\":\"/tmp/x\""]);
}

#[test]
fn drops_empty_companion_page_standalone_outputs_when_other_items_exist() {
    let request = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "function_call_output",
                    "id": "fco_open",
                    "name": "codex_apps_open_page",
                    "namespace": "agent",
                    "output": "{\"page_id\":null}",
                    "internal_chat_message_metadata_passthrough": {}
                },
                {
                    "type": "function_call_output",
                    "id": "fco_sel",
                    "name": "codex_apps_selected_page_part_9f2a",
                    "namespace": "agent",
                    "output": "{\"page_id\":null,\"document_view\":null}"
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "second turn prompt"}]
                }
            ]
        }))
        .expect("empty companion page snapshots should not fail decode");

    assert_eq!(request.items.len(), 1);
    assert_eq!(request.items[0].role, Role::User);
    assert_eq!(request.items[0].content.to_text(), "second turn prompt");
}

#[test]
fn folds_standalone_unpaired_tool_output_into_untrusted_user_context_without_leaking_wire_fields() {
    let request = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "function_call_output",
                    "id": "fco_goal",
                    "name": "goal_objective",
                    "namespace": "agent",
                    "internal_chat_message_metadata_passthrough": {"origin": "desktop"},
                    "output": "Ship Problem 1 and Problem 2 cleanly."
                },
                {
                    "type": "custom_tool_call_output",
                    "name": "create_thread",
                    "output": "<codex_delegation>Run tests</codex_delegation>"
                }
            ]
        }))
        .expect("named standalone tool outputs should fold into user context");

    assert_eq!(request.items.len(), 2);

    assert_eq!(request.items[0].role, Role::User);
    assert!(request.items[0].tool_call_id.is_none());
    assert!(request.items[0].id_ref().is_none());
    assert!(
        request.items[0]
            .meta
            .as_ref()
            .and_then(|meta| meta.get("__open_responses_item_fields"))
            .is_none(),
        "raw function_call_output wire fields must not leak onto folded user message"
    );
    assert_eq!(
        request.items[0].content.to_text(),
        "<external_tool_context namespace=\"agent\" name=\"goal_objective\">\nShip Problem 1 and Problem 2 cleanly.\n</external_tool_context>"
    );

    assert_eq!(request.items[1].role, Role::User);
    assert_eq!(
        request.items[1].content.to_text(),
        "<external_tool_context name=\"create_thread\">\n<codex_delegation>Run tests</codex_delegation>\n</external_tool_context>"
    );
}

#[test]
fn standalone_tool_output_preserves_multimodal_blocks_and_sole_empty_page_fallback() {
    let multimodal = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "function_call_output",
                    "name": "codex_apps_open_page",
                    "namespace": "agent",
                    "output": [
                        {"type": "input_text", "text": "Current page preview"},
                        {"type": "input_image", "image_url": "data:image/png;base64,iVBORw0KGgo="}
                    ]
                }
            ]
        }))
        .expect("multimodal standalone output should preserve image blocks");

    assert_eq!(multimodal.items.len(), 1);
    assert_eq!(multimodal.items[0].role, Role::User);
    let MessageContent::Blocks(blocks) = &multimodal.items[0].content else {
        panic!("expected multimodal blocks");
    };
    assert_eq!(blocks.len(), 4);
    assert!(matches!(
        &blocks[0],
        ContentBlock::Text { text, .. }
            if text.as_str() == "<external_tool_context namespace=\"agent\" name=\"codex_apps_open_page\">"
    ));
    assert!(matches!(
        &blocks[1],
        ContentBlock::Text { text, .. } if text.as_str() == "Current page preview"
    ));
    assert!(matches!(&blocks[2], ContentBlock::Image { .. }));
    assert!(matches!(
        &blocks[3],
        ContentBlock::Text { text, .. } if text.as_str() == "</external_tool_context>"
    ));

    // Sole empty companion page must fold rather than failing with empty input.
    let sole = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "function_call_output",
                    "name": "codex_apps_open_page",
                    "namespace": "agent",
                    "output": "{\"page_id\":null}"
                }
            ]
        }))
        .expect("sole empty companion page should fold instead of rejecting empty input");
    assert_eq!(sole.items.len(), 1);
    assert_eq!(sole.items[0].role, Role::User);
}

#[test]
fn anonymous_function_call_output_without_call_id_or_name_still_fails_closed() {
    let err = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "function_call_output",
                    "id": "fco_not_a_call_id",
                    "output": "orphan"
                }
            ]
        }))
        .expect_err("anonymous function_call_output without call_id must fail closed");
    assert!(
        err.to_string().contains("call_id"),
        "unexpected error: {err}"
    );
}

#[test]
fn input_image_detail_original_is_accepted_and_preserved() {
    let req = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "gpt-5.4",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [
                    {
                        "type": "input_image",
                        "image_url": "data:image/png;base64,aW1hZ2U=",
                        "detail": "original"
                    }
                ]
            }]
        }))
        .expect("detail=original should decode");
    let MessageContent::Blocks(blocks) = &req.items[0].content else {
        panic!("expected blocks");
    };
    assert!(matches!(
        &blocks[0],
        ContentBlock::Image {
            detail: Some(detail),
            ..
        } if detail == "original"
    ));
}

#[test]
fn paired_custom_tool_call_and_output_decode_with_custom_marker() {
    let patch = "*** Begin Patch\n*** Update File: lib.rs\n@@\n-old\n+new\n*** End Patch";
    let req = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "custom_tool_call",
                    "call_id": "call_patch_42",
                    "name": "apply_patch",
                    "input": patch
                },
                {
                    "type": "custom_tool_call_output",
                    "call_id": "call_patch_42",
                    "output": "Success. Updated 1 file."
                }
            ]
        }))
        .expect("paired custom_tool_call and custom_tool_call_output should decode");

    assert_eq!(req.items.len(), 2);
    assert!(req.items[0].is_custom_tool_item());
    let call = req.items[0]
        .function_call_ref()
        .expect("custom_tool_call decoded as function_call item");
    assert_eq!(call.id.as_str(), "call_patch_42");
    assert_eq!(call.name, "apply_patch");
    assert_eq!(call.arguments, patch);

    assert!(req.items[1].is_custom_tool_item());
    assert_eq!(req.items[1].role, Role::Tool);
    assert_eq!(req.items[1].tool_call_id.as_deref(), Some("call_patch_42"));
    assert_eq!(req.items[1].content.to_text(), "Success. Updated 1 file.");
}

#[test]
fn additional_tools_history_item_yields_to_top_level_tools_on_model_switch() {
    use crate::codec::namespace_tools::NamespaceToolProjection;

    let mut req = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "gemini-4-carbon",
            "tools": [
                {
                    "type": "function",
                    "name": "exec_command",
                    "description": "new shell tool",
                    "parameters": {"type": "object"}
                },
                {
                    "type": "namespace",
                    "name": "collaboration",
                    "description": "current collaboration",
                    "tools": [{
                        "type": "function",
                        "name": "spawn_agent",
                        "description": "current model list",
                        "parameters": {"type": "object"}
                    }]
                },
                {"type": "web_search", "external_web_access": true}
            ],
            "input": [
                {
                    "type": "additional_tools",
                    "id": "at_01a239eb-10ac-7c33-a5a4-f5a203d00042",
                    "role": "developer",
                    "tools": [
                        {
                            "type": "namespace",
                            "name": "functions",
                            "description": "",
                            "tools": [{
                                "type": "custom",
                                "name": "exec",
                                "description": "old freeform shell"
                            }]
                        },
                        {
                            "type": "namespace",
                            "name": "clock",
                            "description": "old clock",
                            "tools": [{
                                "type": "function",
                                "name": "sleep",
                                "parameters": {"type": "object"}
                            }]
                        },
                        {
                            "type": "namespace",
                            "name": "collaboration",
                            "description": "stale collaboration",
                            "tools": [{
                                "type": "function",
                                "name": "spawn_agent",
                                "description": "stale model list",
                                "parameters": {"type": "object"}
                            }]
                        }
                    ]
                },
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "continue"}]},
                {"type": "custom_tool_call", "call_id": "call_1", "name": "exec", "input": "echo hi"},
                {"type": "custom_tool_call_output", "call_id": "call_1", "output": "hi"}
            ]
        }))
        .expect("historical additional_tools item should decode cleanly");

    // additional_tools must not emit a message item.
    assert_eq!(req.items.len(), 3);
    let tool_names: Vec<&str> = req
        .tools
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert_eq!(tool_names, vec!["exec_command"]);

    // Top-level collaboration definition wins; stale clock/functions declarations are not leaked.
    let namespaces: Vec<(&str, &str)> = req
        .parameters
        .native_tools
        .iter()
        .filter_map(|tool| match tool {
            NativeTool::Namespace(ns) => Some((
                ns.name.as_str(),
                ns.description.as_deref().unwrap_or_default(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(namespaces, vec![("collaboration", "current collaboration")]);

    // Flattening for non-Responses upstreams succeeds with no collision and wraps historical custom calls.
    NamespaceToolProjection::flatten_request(&mut req)
        .expect("flattened projection should succeed without namespace collision");
    let flat_names: Vec<&str> = req
        .tools
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert!(flat_names.contains(&"exec_command"));
    assert!(flat_names.contains(&"collaboration__spawn_agent"));
    assert!(!flat_names.contains(&"clock__sleep"));
    assert!(!flat_names.contains(&"exec"));
}

#[test]
fn additional_tools_extracts_and_overrides_when_top_level_has_only_hosted_tools() {
    use stravia_runtime_contract::protocol::ir::NamespaceMember;

    let req = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "gpt-6.2-sol",
            "tools": [{"type": "web_search", "external_web_access": true}],
            "input": [
                {
                    "type": "additional_tools",
                    "id": "at_1",
                    "role": "developer",
                    "tools": [
                        {
                            "type": "namespace",
                            "name": "functions",
                            "description": "",
                            "tools": [
                                {"type": "function", "name": "wait", "description": "v1", "parameters": {"type": "object"}},
                                {"type": "custom", "name": "exec", "description": "shell v1"}
                            ]
                        },
                        {
                            "type": "namespace",
                            "name": "clock",
                            "description": "clock v1",
                            "tools": [
                                {"type": "function", "name": "sleep", "description": "sleep v1", "parameters": {"type": "object"}}
                            ]
                        }
                    ]
                },
                {
                    "type": "additional_tools",
                    "id": "at_2",
                    "role": "developer",
                    "tools": [
                        {
                            "type": "namespace",
                            "name": "functions",
                            "description": "",
                            "tools": [
                                {"type": "function", "name": "wait", "description": "v2", "parameters": {"type": "object"}}
                            ]
                        },
                        {
                            "type": "namespace",
                            "name": "clock",
                            "description": "clock v2",
                            "tools": [
                                {"type": "function", "name": "sleep", "description": "sleep v2", "parameters": {"type": "object"}},
                                {"type": "function", "name": "now", "description": "now v1", "parameters": {"type": "object"}}
                            ]
                        }
                    ]
                },
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hello"}]}
            ]
        }))
        .expect("Responses Lite additional_tools request should decode");

    assert_eq!(req.items.len(), 1);
    assert!(!req.parameters.resets(ParameterReset::NativeTools));

    // Default "functions" namespace unpacks to top-level ToolSpec + NativeTool::Custom with later override.
    let tools = req.tools.as_deref().expect("unpacked functions tools");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "wait");
    assert_eq!(tools[0].description.as_deref(), Some("v2"));

    assert!(
        req.parameters
            .native_tools
            .iter()
            .any(|tool| matches!(tool, NativeTool::WebSearch(_)))
    );
    assert!(
        req.parameters
            .native_tools
            .iter()
            .any(|tool| matches!(tool, NativeTool::Custom(custom) if custom.name == "exec"))
    );
    assert!(
        !req.parameters
            .native_tools
            .iter()
            .any(|tool| matches!(tool, NativeTool::Namespace(ns) if ns.name == "functions"))
    );

    let clock = req
        .parameters
        .native_tools
        .iter()
        .find_map(|tool| match tool {
            NativeTool::Namespace(ns) if ns.name == "clock" => Some(ns),
            _ => None,
        })
        .expect("clock namespace preserved");
    assert_eq!(clock.description.as_deref(), Some("clock v2"));
    assert_eq!(clock.tools.len(), 2);
    assert!(matches!(
        &clock.tools[0],
        NamespaceMember::Function(spec) if spec.name == "sleep" && spec.description.as_deref() == Some("sleep v2")
    ));
    assert!(matches!(
        &clock.tools[1],
        NamespaceMember::Function(spec) if spec.name == "now"
    ));
}

#[test]
fn additional_tools_with_empty_top_level_tools_does_not_mark_native_tools_reset() {
    let req = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "gpt-6.2-sol",
            "tools": [],
            "input": [
                {
                    "type": "additional_tools",
                    "tools": [{
                        "type": "function",
                        "name": "read_file",
                        "parameters": {"type": "object"}
                    }]
                },
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hello"}]}
            ]
        }))
        .expect("empty top-level tools with additional_tools should decode");

    assert!(!req.parameters.resets(ParameterReset::NativeTools));
    assert_eq!(
        req.tools.as_deref().map(|t| t[0].name.as_str()),
        Some("read_file")
    );
}

#[test]
fn additional_tools_rejects_missing_or_invalid_tools_array_and_empty_input() {
    let bad = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "gpt-6.2-sol",
            "input": [
                {"type": "additional_tools", "id": "at_bad", "tools": "not-an-array"},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}
            ]
        }))
        .expect_err("non-array additional_tools.tools must fail");
    assert!(bad.to_string().contains("additional_tools"));

    let only_tools = ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "gpt-6.2-sol",
            "input": [
                {"type": "additional_tools", "tools": [{"type": "function", "name": "ping", "parameters": {"type": "object"}}]}
            ]
        }))
        .expect_err("input containing only additional_tools must still require messages");
    assert!(
        only_tools
            .to_string()
            .contains("no messages found in input")
    );
}
