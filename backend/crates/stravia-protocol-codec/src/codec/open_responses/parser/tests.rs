use super::*;
use stravia_runtime_contract::protocol::ir::AiStreamDelta;

fn sse_event(event: &str, data: &str) -> String {
    let mut payload: Value = serde_json::from_str(data).expect("SSE fixture JSON");
    if let Some(partial) = payload.get("response").cloned() {
        let id = partial
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("response");
        let model = partial
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("model");
        let status = partial
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("in_progress");
        let mut response = super::super::formatter::response_resource_snapshot(
            id,
            model,
            status,
            Vec::new(),
            Value::Null,
            Value::Null,
            Value::Null,
        );

        response
            .as_object_mut()
            .expect("response object")
            .extend(partial.as_object().expect("partial response").clone());
        payload["response"] = response;
    }
    format!("event: {event}\ndata: {payload}\n\n")
}

fn dated_response(partial: Value) -> Value {
    let mut response = super::super::formatter::response_resource_snapshot(
        "response",
        "model",
        "completed",
        Vec::new(),
        Value::Null,
        Value::Null,
        Value::Null,
    );
    response
        .as_object_mut()
        .expect("response object")
        .extend(partial.as_object().expect("partial object").clone());
    response
}

fn sse_data(data: &str) -> String {
    format!("data: {data}\n\n")
}

fn json_schema_response(description: Value) -> Value {
    dated_response(serde_json::json!({
        "text": {"format": {
            "type": "json_schema",
            "name": "result",
            "description": description,
            "schema": {
                "type": "object",
                "properties": {"ok": {"type": "boolean"}},
                "required": ["ok"],
                "additionalProperties": false
            },
            "strict": true
        }},
        "output": [{
            "type": "message",
            "id": "msg_result",
            "status": "completed",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "{\"ok\":true}", "annotations": []}]
        }]
    }))
}

#[test]
fn json_schema_response_accepts_null_description() {
    let response = ResponsesResponseParser
        .parse_response(json_schema_response(Value::Null))
        .expect("response descriptions may be null");

    assert_eq!(response.output_text(), r#"{"ok":true}"#);
    assert_eq!(response.stop_reason.as_deref(), Some("stop"));
}

#[test]
fn json_schema_stream_accepts_null_description_at_each_response_stage() {
    for null_stage in 0..3 {
        let mut parser = ResponsesStreamParser::new();
        let mut deltas = Vec::new();
        for (stage, event) in [
            "response.created",
            "response.in_progress",
            "response.completed",
        ]
        .into_iter()
        .enumerate()
        {
            let description = if stage == null_stage {
                Value::Null
            } else {
                Value::String("Boolean result".into())
            };
            let mut response = json_schema_response(description);
            if stage < 2 {
                response["status"] = Value::String("in_progress".into());
                response["output"] = serde_json::json!([]);
            } else {
                let mut item = response["output"][0].clone();
                item["status"] = Value::String("in_progress".into());
                item["content"] = serde_json::json!([]);
                deltas.extend(
                    parser
                        .parse_chunk(&sse_event(
                            "response.output_item.added",
                            &serde_json::json!({
                                "type": "response.output_item.added",
                                "sequence_number": 2,
                                "output_index": 0,
                                "item": item
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                );
                deltas.extend(
                    parser
                        .parse_chunk(&sse_event(
                            "response.output_item.done",
                            &serde_json::json!({
                                "type": "response.output_item.done",
                                "sequence_number": 3,
                                "output_index": 0,
                                "item": response["output"][0]
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                );
            }
            deltas.extend(
                parser
                    .parse_chunk(&sse_event(
                        event,
                        &serde_json::json!({
                            "type": event,
                            "sequence_number": if stage == 2 { 4 } else { stage },
                            "response": response
                        })
                        .to_string(),
                    ))
                    .expect("nullable description must not abort a response stage"),
            );
        }
        deltas.extend(parser.finish().unwrap());
        assert!(deltas.iter().any(|delta| matches!(
            delta,
            AiStreamDelta::Done { stop_reason } if stop_reason == "stop"
        )));
        let mut response = AiResponse::new("response", "model");
        response.items = deltas
            .into_iter()
            .filter_map(|delta| match delta {
                AiStreamDelta::ItemDone { item, .. } => Some(item),
                _ => None,
            })
            .collect();
        assert_eq!(response.output_text(), r#"{"ok":true}"#);
    }
}

#[test]
fn json_schema_response_rejects_non_string_non_null_descriptions() {
    for description in [
        serde_json::json!(42),
        serde_json::json!(true),
        serde_json::json!([]),
        serde_json::json!({}),
    ] {
        let mut response = json_schema_response(description);
        response["output"] = serde_json::json!([]);
        assert!(
            ResponsesResponseParser
                .parse_response(response.clone())
                .is_err()
        );
        let mut parser = ResponsesStreamParser::new();
        let mut created = json_schema_response(Value::String("Boolean result".into()));
        created["status"] = Value::String("in_progress".into());
        created["output"] = serde_json::json!([]);
        parser
            .parse_chunk(&sse_event(
                "response.created",
                &serde_json::json!({
                    "type": "response.created",
                    "sequence_number": 0,
                    "response": created
                })
                .to_string(),
            ))
            .unwrap();
        assert!(
            parser
                .parse_chunk(&sse_event(
                    "response.completed",
                    &serde_json::json!({
                        "type": "response.completed",
                        "sequence_number": 1,
                        "response": response
                    })
                    .to_string(),
                ))
                .is_err()
        );
    }
}

#[test]
fn json_schema_request_still_rejects_null_description() {
    let response = json_schema_response(Value::Null);
    assert!(
        super::super::decoder::ResponsesDecoder
            .decode_request(serde_json::json!({
                "model": "model",
                "input": "Return a JSON result.",
                "text": response["text"]
            }))
            .is_err()
    );
}

#[test]
fn native_compaction_history_replays_identity_and_unknown_item_fields() {
    let native = serde_json::json!({
        "type": "compaction", "id": "cmp_original", "encrypted_content": "opaque-state",
        "created_at": 1730000000, "rolling_state": {"version": 2, "scope": "account"}
    });
    let wire = serde_json::json!({
        "output": [
            {"type": "message", "role": "user", "content": "retained", "retained_context": {"scope": "window"}},
            native.clone(),
            {"type": "function_call", "call_id": "call_1", "name": "read", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "call_1", "output": "done"}
        ]
    });
    let request = super::super::decoder::ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "codex", "input": wire["output"],
            "context_management": []
        }))
        .unwrap();
    let (replay, _) = super::super::encoder::ResponsesEncoder
        .encode_request(request)
        .unwrap();
    assert_eq!(
        replay["input"][0]["retained_context"],
        wire["output"][0]["retained_context"]
    );
    assert_eq!(replay["input"][1], native);
    assert_eq!(replay["input"][2]["call_id"], "call_1");
    assert_eq!(replay["input"][3]["output"], "done");
    assert!(replay.get("context_management").is_none());
}

#[test]
fn codex_native_trigger_is_a_control_not_thinking_or_unknown() {
    let request = super::super::decoder::ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "codex", "input": [{"type": "compaction_trigger"}],
            "context_management": null
        }))
        .unwrap();
    assert!(request.items[0].is_compaction_trigger());
    assert!(request.items[0].thinking_ref().is_none());
    assert!(request.items[0].unknown_ref().is_none());
    let (replay, _) = super::super::encoder::ResponsesEncoder
        .encode_request(request)
        .unwrap();
    assert_eq!(
        replay["input"],
        serde_json::json!([{"type": "compaction_trigger"}])
    );
    assert!(replay.get("context_management").is_none());
    assert!(
        super::super::decoder::ResponsesDecoder
            .decode_request(serde_json::json!({
                "model": "codex", "input": [{"type": "unregistered_native_state"}]
            }))
            .is_err()
    );
}

#[test]
fn native_stream_publishes_state_only_as_complete_typed_item() {
    let native = serde_json::json!({"type": "compaction", "encrypted_content": "opaque", "rolling": {"v": 2}});
    let mut parser = ResponsesStreamParser::new();
    parser.parse_chunk(&sse_event("response.created", &serde_json::json!({
        "type": "response.created", "response": {"id": "r", "model": "codex", "status": "in_progress"}
    }).to_string())).unwrap();
    let added = parser
        .parse_chunk(&sse_event(
            "response.output_item.added",
            &serde_json::json!({
                "type": "response.output_item.added", "output_index": 0,
                "item": {"type": "compaction"}
            })
            .to_string(),
        ))
        .unwrap();
    assert!(!added.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::Unknown { .. } | AiStreamDelta::ItemDone { .. }
    )));
    let done = parser
        .parse_chunk(&sse_event(
            "response.output_item.done",
            &serde_json::json!({
                "type": "response.output_item.done", "output_index": 0, "item": native.clone()
            })
            .to_string(),
        ))
        .unwrap();
    let item = done
        .iter()
        .find_map(|delta| match delta {
            AiStreamDelta::ItemDone { item, .. } => Some(item),
            _ => None,
        })
        .unwrap();
    let mut response = AiResponse::new("r", "codex");
    response.items.push(item.clone());
    assert_eq!(
        super::super::formatter::ResponsesResponseFormatter.format_response(&response)["output"][0],
        native
    );
    let altered = serde_json::json!({"type": "compaction", "encrypted_content": "changed"});
    assert!(parser.parse_chunk(&sse_event("response.completed", &serde_json::json!({
        "type": "response.completed", "response": {"id": "r", "model": "codex", "status": "completed", "output": [altered]}
    }).to_string())).is_err());
}

#[test]
fn native_stream_keeps_completed_state_when_terminal_output_omits_it() {
    let native = serde_json::json!({
        "type": "compaction", "id": "cmp_native", "encrypted_content": "opaque-state",
        "metadata": {"turn_id": "turn_native"}
    });
    let mut parser = ResponsesStreamParser::new();
    let mut deltas = Vec::new();
    for (event, payload) in [
        (
            "response.created",
            serde_json::json!({
                "type": "response.created",
                "response": {"id": "r", "model": "codex", "status": "in_progress"}
            }),
        ),
        (
            "response.output_item.added",
            serde_json::json!({
                "type": "response.output_item.added", "output_index": 0,
                "item": {"type": "compaction", "id": "cmp_native"}
            }),
        ),
        (
            "response.output_item.done",
            serde_json::json!({
                "type": "response.output_item.done", "output_index": 0, "item": native
            }),
        ),
        (
            "response.completed",
            serde_json::json!({
                "type": "response.completed",
                "response": {"id": "r", "model": "codex", "status": "completed", "output": []}
            }),
        ),
    ] {
        deltas.extend(
            parser
                .parse_chunk(&sse_event(event, &payload.to_string()))
                .expect("completed item remains authoritative when terminal output omits it"),
        );
    }
    deltas.extend(parser.finish().unwrap());
    let mut response = AiResponse::new("r", "codex");
    response.items = deltas
        .iter()
        .filter_map(|delta| match delta {
            AiStreamDelta::ItemDone { item, .. } => Some(item.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        super::super::formatter::ResponsesResponseFormatter.format_response(&response)["output"],
        serde_json::json!([native])
    );
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::Done { stop_reason } if stop_reason == "stop"
    )));
}

#[test]
fn stream_rejects_partial_response_resource_snapshots() {
    let error = ResponsesStreamParser::new()
            .parse_chunk(
                "event: response.created\ndata: {\"type\":\"response.created\",\"sequence_number\":0,\"response\":{\"id\":\"resp_1\",\"model\":\"model\",\"status\":\"in_progress\"}}\n\n",
            )
            .expect_err("partial response resource");

    assert!(
        error.to_string().contains("missing required field"),
        "unexpected error: {error}"
    );
}

#[test]
fn stream_error_preserves_upstream_status() {
    let deltas = ResponsesStreamParser::new()
            .parse_chunk(
                "event: error\ndata: {\"type\":\"error\",\"status\":400,\"error\":{\"type\":\"server_error\",\"message\":\"Request rejected\"}}\n\n",
            )
            .expect("error event");

    assert!(deltas.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::StreamError { error }
            if !error.is_retryable()
    )));
}

#[test]
fn websocket_policy_code_overrides_generic_request_error() {
    for status in [None, Some(400)] {
        let deltas = ResponsesStreamParser::new().parse_websocket_event(&serde_json::json!({
            "type": "error",
            "status": status,
            "error": {"type": "invalid_request", "code": "cyber_policy", "message": "Policy rejection"}
        })).unwrap();
        assert!(
            matches!(deltas.as_slice(), [AiStreamDelta::StreamError { error }]
            if error.is_request_error() && !error.is_retryable() && error.status_code == status)
        );
    }
}

#[test]
fn stream_error_classification_prevents_permanent_replays() {
    use stravia_runtime_contract::protocol::ir::AiErrorKind;

    for (error_type, code, expected_kind, retryable) in [
        (
            "invalid_request_error",
            "invalid_request",
            AiErrorKind::InvalidRequest,
            false,
        ),
        (
            "rate_limit_error",
            "insufficient_quota",
            AiErrorKind::QuotaExceeded,
            false,
        ),
        (
            "rate_limit_error",
            "rate_limit_error",
            AiErrorKind::RateLimitError,
            true,
        ),
        (
            "server_error",
            "server_error",
            AiErrorKind::ServerError,
            true,
        ),
        (
            "invalid_request",
            "cyber_policy",
            AiErrorKind::ContentFiltered,
            false,
        ),
        (
            "invalid_request_error",
            "content_policy_violation",
            AiErrorKind::ContentFiltered,
            false,
        ),
        (
            "server_error",
            "content_filter",
            AiErrorKind::ContentFiltered,
            false,
        ),
        ("unclassified", "unclassified", AiErrorKind::Unknown, false),
    ] {
        let payload = serde_json::json!({
            "type": "error",
            "sequence_number": 0,
            "error": {
                "type": error_type,
                "code": code,
                "message": "upstream failure",
                "param": null,
            },
        });
        let deltas = ResponsesStreamParser::new()
            .parse_chunk(&format!("event: error\ndata: {payload}\n\n"))
            .expect("upstream error event");
        let error = deltas
            .iter()
            .find_map(|delta| match delta {
                AiStreamDelta::StreamError { error } => Some(error),
                _ => None,
            })
            .expect("canonical stream failure");
        assert_eq!(error.kind, expected_kind);
        assert_eq!(error.is_retryable(), retryable);
    }
}

#[test]
fn usage_limit_reached_is_quota_exhaustion_with_top_level_status() {
    use stravia_runtime_contract::protocol::ir::AiErrorKind;

    // Codex 把 HTTP 拒绝放进流内错误帧：状态码在顶层，与 error 平级。
    let frames = [
        (
            serde_json::json!({
                "type": "error",
                "status_code": 429,
                "error": {
                    "type": "usage_limit_reached",
                    "message": "The usage limit has been reached",
                    "resets_at": 1797493573,
                    "resets_in_seconds": 446985
                }
            }),
            Some(429),
        ),
        (
            serde_json::json!({
                "type": "error", "status": null, "status_code": 65536,
                "error": {"status": "failed", "status_code": 429,
                    "type": "rate_limit_error", "code": "usage_limit_reached"}
            }),
            Some(429),
        ),
        (
            serde_json::json!({
                "type": "error",
                "error": {"code": "usage_limit_reached", "message": "The usage limit has been reached"}
            }),
            None,
        ),
    ];
    for (frame, expected_status) in frames {
        let deltas = ResponsesStreamParser::new()
            .parse_chunk(&format!("event: error\ndata: {frame}\n\n"))
            .expect("upstream usage limit event");
        let error = deltas
            .iter()
            .find_map(|delta| match delta {
                AiStreamDelta::StreamError { error } => Some(error),
                _ => None,
            })
            .expect("canonical stream failure");
        assert_eq!(error.kind, AiErrorKind::QuotaExceeded);
        assert_eq!(error.status_code, expected_status);
        assert_eq!(error.retry_after, None);
        assert_eq!(
            error.raw,
            Some(serde_json::json!({ "error": frame["error"] }))
        );
        assert!(!error.is_retryable());
    }
}

#[test]
fn stream_errors_preserve_case_insensitive_retry_after_without_leaking_headers() {
    for event in ["error", "response.failed"] {
        for header_name in ["Retry-After", "retry-after"] {
            let upstream_error = serde_json::json!({
                "type": "usage_limit_reached",
                "message": "The usage limit has been reached",
            });
            let mut payload = serde_json::json!({
                "type": event,
                "status_code": 503,
                "headers": {
                    header_name: "900",
                    "X-Private-Upstream-Header": "must not reach the client",
                },
            });
            let mut parser = ResponsesStreamParser::new();
            if event == "response.failed" {
                parser
                    .parse_chunk(&sse_event(
                        "response.created",
                        &serde_json::json!({
                            "type": "response.created",
                            "response": { "id": "resp_quota", "model": "model" },
                        })
                        .to_string(),
                    ))
                    .expect("created event");
                payload["response"] = serde_json::json!({
                    "id": "resp_quota",
                    "model": "model",
                    "status": "failed",
                    "error": upstream_error,
                    "usage": { "input_tokens": 12, "output_tokens": 3, "total_tokens": 15 },
                });
            } else {
                payload["error"] = upstream_error.clone();
            }
            let deltas = parser
                .parse_chunk(&sse_event(event, &payload.to_string()))
                .expect("upstream quota failure");
            let error = if event == "response.failed" {
                let [
                    AiStreamDelta::Usage(usage),
                    AiStreamDelta::StreamError { error },
                ] = deltas.as_slice()
                else {
                    panic!("failed response must emit usage before its error: {deltas:?}");
                };
                assert_eq!(usage.prompt_tokens, 12);
                assert_eq!(usage.completion_tokens, 3);
                assert_eq!(usage.total_tokens, 15);
                error
            } else {
                let [AiStreamDelta::StreamError { error }] = deltas.as_slice() else {
                    panic!("expected one stream error: {deltas:?}");
                };
                error
            };
            assert_eq!(error.kind, AiErrorKind::QuotaExceeded);
            assert_eq!(error.status_code, Some(503));
            assert_eq!(error.retry_after.as_deref(), Some("900"));
            assert_eq!(
                error.raw,
                Some(serde_json::json!({ "error": upstream_error }))
            );
            assert!(!error.is_retryable());
        }
    }
}

#[test]
fn stream_errors_ignore_non_string_retry_after_headers() {
    for header_value in [
        Value::Null,
        serde_json::json!(900),
        serde_json::json!(true),
        serde_json::json!(["900"]),
        serde_json::json!({ "value": "900" }),
    ] {
        let upstream_error = serde_json::json!({
            "type": "usage_limit_reached",
            "message": "The usage limit has been reached",
        });
        let payload = serde_json::json!({
            "type": "error",
            "status_code": 503,
            "headers": {
                "Retry-After": header_value,
                "X-Private-Upstream-Header": "must not reach the client",
            },
            "error": upstream_error,
        });
        let deltas = ResponsesStreamParser::new()
            .parse_chunk(&sse_event("error", &payload.to_string()))
            .expect("upstream error with non-string retry header");
        let [AiStreamDelta::StreamError { error }] = deltas.as_slice() else {
            panic!("expected one stream error: {deltas:?}");
        };
        assert_eq!(error.kind, AiErrorKind::QuotaExceeded);
        assert_eq!(error.status_code, Some(503));
        assert_eq!(error.retry_after, None);
        assert_eq!(
            error.raw,
            Some(serde_json::json!({ "error": upstream_error }))
        );
    }
}

#[test]
fn stream_accepts_known_codex_response_resource_extensions() {
    let response = dated_response(serde_json::json!({
        "id": "resp_codex",
        "model": "gpt-5.4",
        "status": "in_progress",
        "moderation": null,
        "prompt_cache_retention": "24h",
        "tool_usage": {"web_search": {"num_requests": 0}},
        "user": null,
        "reasoning": {
            "effort": "none",
            "summary": null,
            "context": "current_turn",
            "mode": "standard"
        }
    }));
    let event = serde_json::json!({
        "type": "response.created",
        "sequence_number": 0,
        "response": response
    });

    ResponsesStreamParser::new()
        .parse_chunk(&format!("event: response.created\ndata: {event}\n\n"))
        .expect("known Codex response extensions");
}

#[test]
fn stream_accepts_gpt56_prompt_cache_options() {
    let response = dated_response(serde_json::json!({
        "id": "resp_gpt56",
        "model": "gpt-5.6-luna",
        "status": "in_progress",
        "prompt_cache_options": {
            "mode": "implicit",
            "ttl": "30m"
        }
    }));
    let event = serde_json::json!({
        "type": "response.created",
        "sequence_number": 0,
        "response": response
    });

    ResponsesStreamParser::new()
        .parse_chunk(&format!("event: response.created\ndata: {event}\n\n"))
        .expect("GPT-5.6 prompt cache options");
}

#[test]
fn stream_omits_provider_function_output_schema() {
    let response = dated_response(serde_json::json!({
        "id": "resp_gpt56",
        "model": "gpt-5.6-luna",
        "status": "in_progress",
        "tools": [{
            "type": "function",
            "name": "web_search",
            "description": "Search the public web.",
            "parameters": {"type": "object"},
            "output_schema": {"type": "object"}
        }]
    }));
    let event = serde_json::json!({
        "type": "response.created",
        "sequence_number": 0,
        "response": response
    });

    let deltas = ResponsesStreamParser::new()
        .parse_chunk(&format!("event: response.created\ndata: {event}\n\n"))
        .expect("provider function output schema is response metadata");

    let metadata = deltas
        .iter()
        .find_map(|delta| match delta {
            AiStreamDelta::ResponseMetadata { metadata } => Some(metadata),
            _ => None,
        })
        .expect("response metadata");
    assert!(metadata["tools"][0].get("output_schema").is_none());
}

#[test]
fn stream_accepts_openai_responses_events_without_sequence_numbers() {
    let response = dated_response(serde_json::json!({
        "id": "resp_openai",
        "model": "gpt-5.4-mini",
        "status": "in_progress"
    }));
    let event = serde_json::json!({
        "type": "response.created",
        "response": response
    });

    ResponsesStreamParser::new()
        .parse_chunk(&format!("event: response.created\ndata: {event}\n\n"))
        .expect("OpenAI Responses omits sequence_number");
}

#[test]
fn stream_consumes_sequence_number_of_rolling_response_metadata() {
    let sse = [
        sse_event(
            "response.created",
            r#"{"type":"response.created","sequence_number":0,"response":{"id":"resp_1","model":"gpt-6.1-sol","status":"in_progress"}}"#,
        ),
        sse_event(
            "response.metadata",
            r#"{"type":"response.metadata","sequence_number":1,"response_id":"resp_1","metadata":{"openai_chatgpt_moderation_metadata":{}}}"#,
        ),
        sse_event(
            "response.output_item.added",
            r#"{"type":"response.output_item.added","sequence_number":2,"output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[],"content":[]}}"#,
        ),
    ]
    .concat();

    let deltas = ResponsesStreamParser::new()
        .parse_chunk(&sse)
        .expect("response.metadata owns a sequence number and emits no delta");
    assert!(
        deltas
            .iter()
            .all(|delta| !matches!(delta, AiStreamDelta::ThinkingDeltaWithMetadata { .. }))
    );
}

#[test]
fn stream_consumes_compaction_progress_and_keepalive_without_emitting_deltas() {
    let frame = |sequence: usize, body: &str| {
        let mut payload: Value = serde_json::from_str(body).expect("SSE fixture JSON");
        payload["sequence_number"] = serde_json::json!(sequence);
        sse_event(
            payload["type"].as_str().expect("event type"),
            &payload.to_string(),
        )
    };
    let created = r#"{"type":"response.created","response":{"id":"resp_1","model":"gpt-6.2-sol","status":"in_progress"}}"#;
    let added = r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"compaction","id":"cmp_1"}}"#;
    let done = r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"compaction","id":"cmp_1","encrypted_content":"opaque"}}"#;
    let completed = r#"{"type":"response.completed","response":{"id":"resp_1","model":"gpt-6.2-sol","status":"completed","output":[]}}"#;
    // 线上顺序：心跳可早于输出项创建，进度与心跳各占一个 sequence_number。
    let with_notifications = [
        r#"{"type":"keepalive"}"#,
        created,
        r#"{"type":"keepalive"}"#,
        added,
        r#"{"type":"response.compaction.compacting","item_id":"cmp_1","output_index":0}"#,
        r#"{"type":"keepalive"}"#,
        done,
        completed,
    ];
    let state_only = [created, added, done, completed];
    let baseline = ResponsesStreamParser::new()
        .parse_chunk(
            &state_only
                .iter()
                .enumerate()
                .map(|(sequence, body)| frame(sequence, body))
                .collect::<String>(),
        )
        .expect("state-only native compaction stream");
    let deltas = ResponsesStreamParser::new()
        .parse_chunk(
            &with_notifications
                .iter()
                .enumerate()
                .map(|(sequence, body)| frame(sequence, body))
                .collect::<String>(),
        )
        .expect("progress and keepalive own a sequence number and emit no delta");
    assert_eq!(deltas.len(), baseline.len());
    let item = deltas
        .iter()
        .find_map(|delta| match delta {
            AiStreamDelta::ItemDone { item, .. } => Some(item),
            _ => None,
        })
        .expect("the compaction state is still delivered as a completed item");
    assert!(item.is_compaction());
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::Done { stop_reason } if stop_reason == "stop"
    )));
}

#[test]
fn stream_accepts_rolling_reasoning_text_events() {
    let sse = [
            sse_event(
                "response.created",
                r#"{"type":"response.created","sequence_number":0,"response":{"id":"resp_1","model":"gpt-5.6-luna","status":"in_progress"}}"#,
            ),
            sse_event(
                "response.output_item.added",
                r#"{"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[],"content":[]}}"#,
            ),
            sse_event(
                "response.reasoning_text.delta",
                r#"{"type":"response.reasoning_text.delta","sequence_number":2,"item_id":"rs_1","output_index":0,"content_index":0,"delta":"considering"}"#,
            ),
            sse_event(
                "response.reasoning_text.done",
                r#"{"type":"response.reasoning_text.done","sequence_number":3,"item_id":"rs_1","output_index":0,"content_index":0,"text":"considering"}"#,
            ),
        ]
        .concat();

    let deltas = ResponsesStreamParser::new()
        .parse_chunk(&sse)
        .expect("rolling reasoning text events");

    assert!(deltas.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::ThinkingDeltaWithMetadata {
            text,
            output_index: Some(0),
            content_index: Some(0),
            ..
        } if text == "considering"
    )));
}

#[test]
fn stream_accepts_provider_reasoning_metadata() {
    let sse = [
            sse_event(
                "response.created",
                r#"{"type":"response.created","sequence_number":0,"response":{"id":"resp_1","model":"gpt-5.6-sol","status":"in_progress"}}"#,
            ),
            sse_event(
                "response.output_item.added",
                r#"{"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[],"content":[],"internal_chat_message_metadata_passthrough":{"source":"codex"}}}"#,
            ),
            sse_event(
                "response.output_item.done",
                r#"{"type":"response.output_item.done","sequence_number":2,"output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[],"content":[],"internal_chat_message_metadata_passthrough":{"source":"codex"}}}"#,
            ),
        ]
        .concat();

    ResponsesStreamParser::new()
        .parse_chunk(&sse)
        .expect("provider reasoning metadata");
}

#[test]
fn stream_accepts_provider_function_call_metadata() {
    let sse = [
            sse_event(
                "response.created",
                r#"{"type":"response.created","sequence_number":0,"response":{"id":"resp_1","model":"gpt-5.6-luna","status":"in_progress","provider_extension":true}}"#,
            ),
            sse_event(
                "response.output_item.added",
                r#"{"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"todowrite","arguments":"","status":"in_progress","internal_chat_message_metadata_passthrough":{"create_time":1787534585.512904,"turn_id":"turn_1"},"metadata":{"turn_id":"turn_1"},"provider_extension":true}}"#,
            ),
            sse_event(
                "response.output_item.done",
                r#"{"type":"response.output_item.done","sequence_number":2,"output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"todowrite","arguments":"{\"todos\":[]}","status":"completed","internal_chat_message_metadata_passthrough":{"create_time":1787534585.512904,"turn_id":"turn_1"},"metadata":{"turn_id":"turn_1"},"provider_extension":true}}"#,
            ),
        ]
        .concat();

    ResponsesStreamParser::new()
        .parse_chunk(&sse)
        .expect("provider function call metadata");
}

#[test]
fn stream_preserves_encrypted_reasoning_from_completed_item() {
    let sse = [
            sse_event(
                "response.created",
                r#"{"type":"response.created","sequence_number":0,"response":{"id":"resp_1","model":"gpt-5.6-luna","status":"in_progress"}}"#,
            ),
            sse_event(
                "response.output_item.added",
                r#"{"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[],"content":[],"encrypted_content":"opaque-reasoning"}}"#,
            ),
            sse_event(
                "response.output_item.done",
                r#"{"type":"response.output_item.done","sequence_number":2,"output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[],"content":[],"encrypted_content":"opaque-reasoning"}}"#,
            ),
        ]
        .concat();

    let deltas = ResponsesStreamParser::new()
        .parse_chunk(&sse)
        .expect("encrypted reasoning item");

    assert!(
        !deltas
            .iter()
            .any(|delta| matches!(delta, AiStreamDelta::ThinkingSignature(_)))
    );
    assert!(
        deltas
            .iter()
            .any(|delta| matches!(delta, AiStreamDelta::ProtectedThinkingStart { index: 0 }))
    );
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::ItemDone { index: 0, item }
            if item.reasoning_ref().is_some_and(
                |(_, _, encrypted)| encrypted == Some("opaque-reasoning")
            )
    )));
}

#[test]
fn stream_accepts_openai_responses_without_done_sentinel() {
    let created = dated_response(serde_json::json!({
        "id": "resp_openai",
        "model": "gpt-5.4-mini",
        "status": "in_progress"
    }));
    let completed = dated_response(serde_json::json!({
        "id": "resp_openai",
        "model": "gpt-5.4-mini",
        "status": "completed"
    }));
    let mut parser = ResponsesStreamParser::new();
    parser
            .parse_chunk(&format!(
                "event: response.created\ndata: {{\"type\":\"response.created\",\"response\":{created}}}\n\n"
            ))
            .expect("created event");
    parser
            .parse_chunk(&format!(
                "event: response.completed\ndata: {{\"type\":\"response.completed\",\"response\":{completed}}}\n\n"
            ))
            .expect("completed event");
    parser.finish().expect("terminal event is sufficient");
}

// ── ResponsesResponseParser ──

#[test]
fn test_parse_response_message_output() {
    let resp = dated_response(serde_json::json!({
        "id": "resp_1",
        "model": "gpt-4o",
        "status": "completed",
        "output": [
            {
                "type": "message",
                "id": "msg_1",
                "status": "completed",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "hello"}],
                "internal_chat_message_metadata_passthrough": {"source": "codex"},
                "metadata": {"kind": "assistant"}
            }
        ],
        "usage": {
            "input_tokens": 5,
            "output_tokens": 3,
            "total_tokens": 8,
            "input_tokens_details": {"cached_tokens": 0, "cache_write_tokens": 2},
            "output_tokens_details": {"reasoning_tokens": 0}
        }
    }));
    let r = ResponsesResponseParser.parse_response(resp).unwrap();
    assert_eq!(r.output_text(), "hello");
    assert_eq!(r.stop_reason.as_deref(), Some("stop"));
    assert_eq!(r.usage.prompt_tokens, 5);
    assert_eq!(r.usage.cache_creation_tokens, Some(2));
}
#[test]
fn test_parse_response_preserves_registered_items() {
    let resp = dated_response(serde_json::json!({
        "id": "resp_agent",
        "model": "gpt-4o",
        "status": "completed",
        "output": [{
            "id": "agent_1",
            "type": "stravia:agent_result",
            "status": "completed",
            "path": "stravia://turns/aaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        }]
    }));

    let response = ResponsesResponseParser.parse_response(resp).unwrap();
    let items = &response.items;
    assert_eq!(items.len(), 1);
    let agent = items[0].unknown_ref().expect("agent result");
    assert_eq!(agent["type"], "stravia:agent_result");
    assert_eq!(
        agent["path"],
        "stravia://turns/aaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    );
}

#[test]
fn test_parse_response_rejects_unregistered_namespaced_items() {
    for (case, item) in [
        (
            "unregistered output extension",
            serde_json::json!({
                "id": "unknown_1",
                "type": "provider:future_item",
                "status": "completed",
                "payload": "must not cross the protocol boundary"
            }),
        ),
        (
            "deleted media result extension",
            serde_json::json!({
                "id": "media_1",
                "type": "stravia:media_result",
                "status": "completed",
                "path": "stravia://turns/bbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            }),
        ),
    ] {
        let resp = dated_response(serde_json::json!({"output": [item]}));
        let error = ResponsesResponseParser
            .parse_response(resp)
            .expect_err(case);
        assert!(
            error
                .to_string()
                .contains("unregistered Open Responses output extension"),
            "{case}: {error}"
        );
    }
}

#[test]
fn reasoning_output_preserves_empty_and_missing_encrypted_content() {
    for signature in [None, Some(""), Some("opaque")] {
        let mut item = serde_json::json!({"type":"reasoning", "id":"rs_1", "summary":[]});
        if let Some(value) = signature {
            item["encrypted_content"] = value.into();
        }
        let resp = dated_response(serde_json::json!({"output":[item]}));
        let parsed = ResponsesResponseParser.parse_response(resp).unwrap();
        assert_eq!(parsed.items[0].canonical_id().unwrap().as_str(), "rs_1");
        assert_eq!(
            parsed.items[0].reasoning_ref().unwrap().2,
            signature,
            "{signature:?}"
        );
    }
}

#[test]
fn test_parse_response_with_encrypted_content_plaintext() {
    // Ollama's Responses API returns reasoning as plaintext in encrypted_content field.
    // The parser must not fail, and should extract text from the content array.
    let resp = dated_response(serde_json::json!({
        "id": "resp_2",
        "model": "qwen3",

        "status": "completed",
        "output": [
            {
                "type": "reasoning",
                "id": "rs_1",
                "summary": [{"type": "summary_text", "text": "thinking..."}],
                // encrypted_content is plaintext in Ollama — parser must not crash
                "encrypted_content": "plaintext-not-base64"
            },
            {
                "type": "message",
                "id": "msg_1",
                "status": "completed",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "answer"}]
            }
        ],
        "usage": {
            "input_tokens": 10,
            "output_tokens": 20,
            "total_tokens": 30,
            "input_tokens_details": {"cached_tokens": 0},
            "output_tokens_details": {"reasoning_tokens": 0}
        }
    }));
    let result = ResponsesResponseParser.parse_response(resp);
    assert!(
        result.is_ok(),
        "parser must not fail on plaintext encrypted_content"
    );
    let r = result.unwrap();
    assert_eq!(r.output_text(), "answer");
}
#[test]
fn reasoning_summary_and_content_round_trip_without_merging() {
    let response = dated_response(serde_json::json!({
        "output": [{
            "type": "reasoning",
            "id": "rs_1",
            "summary": [{"type": "summary_text", "text": "short summary"}],
            "content": [{"type": "reasoning_text", "text": "full reasoning"}],
            "encrypted_content": "opaque"
        }]
    }));

    let canonical = ResponsesResponseParser
        .parse_response(response)
        .expect("parse reasoning item");
    let (summary, content, encrypted) = canonical.items[0]
        .reasoning_ref()
        .expect("typed reasoning item");
    assert_eq!(summary, ["short summary"]);
    assert_eq!(content, ["full reasoning"]);
    assert_eq!(encrypted, Some("opaque"));
    let formatted = super::super::formatter::ResponsesResponseFormatter.format_response(&canonical);

    assert_eq!(
        formatted["output"][0]["summary"],
        serde_json::json!([{"type": "summary_text", "text": "short summary"}])
    );
    assert_eq!(
        formatted["output"][0]["content"],
        serde_json::json!([{"type": "reasoning_text", "text": "full reasoning"}])
    );
}

#[test]
fn rejects_schema_invalid_core_output_items() {
    for output in [
        serde_json::json!({
            "type": "message",
            "id": "msg_1",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "hello"}]
        }),
        serde_json::json!({
            "type": "function_call",
            "id": "fc_1",
            "status": "completed",
            "call_id": "",
            "name": "lookup",
            "arguments": "{}"
        }),
        serde_json::json!({
            "type": "reasoning",
            "id": "rs_1",
            "status": "completed"
        }),
    ] {
        let error = ResponsesResponseParser
            .parse_response(dated_response(serde_json::json!({
                "output": [output]
            })))
            .expect_err("schema-invalid output item");
        assert!(
            error.to_string().contains("output item"),
            "unexpected error: {error}"
        );
    }
}
#[test]
fn test_parse_response_function_call_output() {
    let resp = dated_response(serde_json::json!({
        "id": "resp_3",
        "model": "gpt-4o",
        "status": "completed",
        "output": [
            {
                "type": "function_call",
                "id": "fc_1",
                "status": "completed",
                "call_id": "call_abc",
                "name": "get_weather",
                "arguments": "{\"city\":\"Paris\"}"
            }
        ],
        "usage": {
            "input_tokens": 15,
            "output_tokens": 10,
            "total_tokens": 25,
            "input_tokens_details": {"cached_tokens": 0},
            "output_tokens_details": {"reasoning_tokens": 0}
        }
    }));
    let r = ResponsesResponseParser.parse_response(resp).unwrap();
    assert_eq!(r.tool_calls().count(), 1);
    let call = r.tool_calls().next().expect("function call");
    assert_eq!(call.id, "call_abc");
    assert_eq!(call.name, "get_weather");
}

// ── ResponsesStreamParser ──

#[test]
fn test_stream_output_text_delta() {
    let sse = [
            sse_event(
                "response.created",
                r#"{"type":"response.created","sequence_number":0,"response":{"id":"resp_1","model":"gpt-4o","status":"in_progress"}}"#,
            ),
            sse_event(
                "response.output_item.added",
                r#"{"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"message","id":"msg_1","status":"in_progress","role":"assistant","content":[]}}"#,
            ),
            sse_event(
                "response.content_part.added",
                r#"{"type":"response.content_part.added","sequence_number":2,"item_id":"msg_1","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[],"logprobs":[]}}"#,
            ),
            sse_event(
                "response.output_text.delta",
                r#"{"type":"response.output_text.delta","sequence_number":3,"item_id":"msg_1","output_index":0,"content_index":0,"delta":"hello","logprobs":[{"token":"hello","logprob":-0.1}],"obfuscation":"pad"}"#,
            ),
            sse_event(
                "response.content_part.done",
                r#"{"type":"response.content_part.done","sequence_number":4,"item_id":"msg_1","output_index":0,"content_index":0,"part":{"type":"output_text","text":"hello","annotations":[],"logprobs":[]}}"#,
            ),
            sse_event(
                "response.output_item.done",
                r#"{"type":"response.output_item.done","sequence_number":5,"output_index":0,"item":{"type":"message","id":"msg_1","status":"completed","role":"assistant","content":[{"type":"output_text","text":"hello","annotations":[],"logprobs":[]}]}}"#,
            ),
            sse_event(
                "response.completed",
                r#"{"type":"response.completed","sequence_number":6,"response":{"id":"resp_1","model":"gpt-4o","status":"completed","output":[],"usage":{"input_tokens":5,"output_tokens":3,"total_tokens":8,"input_tokens_details":{"cached_tokens":0},"output_tokens_details":{"reasoning_tokens":0}}}}"#,
            ),
        ]
        .concat();

    let deltas = ResponsesStreamParser::new().parse_chunk(&sse).unwrap();
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::TextDeltaWithMetadata {
            text,
            logprobs,
            obfuscation: Some(obfuscation),
            output_index: Some(0),
            content_index: Some(0),
        } if text == "hello"
            && logprobs[0]["token"] == "hello"
            && obfuscation == "pad"
    )));
    assert!(
        deltas
            .iter()
            .any(|delta| matches!(delta, AiStreamDelta::Done { .. }))
    );
}

#[test]
fn test_stream_reasoning_summary_text_delta() {
    let sse = [
            sse_event(
                "response.created",
                r#"{"type":"response.created","sequence_number":0,"response":{"id":"resp_2","model":"qwen3","status":"in_progress"}}"#,
            ),
            sse_event(
                "response.output_item.added",
                r#"{"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[]}}"#,
            ),
            sse_event(
                "response.reasoning_summary_text.delta",
                r#"{"type":"response.reasoning_summary_text.delta","sequence_number":2,"item_id":"rs_1","output_index":0,"summary_index":0,"delta":"thinking step","obfuscation":"pad"}"#,
            ),
            sse_event(
                "response.output_item.done",
                r#"{"type":"response.output_item.done","sequence_number":3,"output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"thinking step"}]}}"#,
            ),
            sse_event(
                "response.output_item.added",
                r#"{"type":"response.output_item.added","sequence_number":4,"output_index":1,"item":{"type":"message","id":"msg_1","status":"in_progress","role":"assistant","content":[]}}"#,
            ),
            sse_event(
                "response.content_part.added",
                r#"{"type":"response.content_part.added","sequence_number":5,"item_id":"msg_1","output_index":1,"content_index":0,"part":{"type":"output_text","text":"","annotations":[],"logprobs":[]}}"#,
            ),
            sse_event(
                "response.output_text.delta",
                r#"{"type":"response.output_text.delta","sequence_number":6,"item_id":"msg_1","output_index":1,"content_index":0,"delta":"answer text"}"#,
            ),
            sse_event(
                "response.content_part.done",
                r#"{"type":"response.content_part.done","sequence_number":7,"item_id":"msg_1","output_index":1,"content_index":0,"part":{"type":"output_text","text":"answer text","annotations":[],"logprobs":[]}}"#,
            ),
            sse_event(
                "response.output_item.done",
                r#"{"type":"response.output_item.done","sequence_number":8,"output_index":1,"item":{"type":"message","id":"msg_1","status":"completed","role":"assistant","content":[{"type":"output_text","text":"answer text","annotations":[],"logprobs":[]}]}}"#,
            ),
            sse_event(
                "response.completed",
                r#"{"type":"response.completed","sequence_number":9,"response":{"id":"resp_2","model":"qwen3","status":"completed","output":[],"usage":{"input_tokens":10,"output_tokens":20,"total_tokens":30,"input_tokens_details":{"cached_tokens":0},"output_tokens_details":{"reasoning_tokens":0}}}}"#,
            ),
        ]
        .concat();

    let deltas = ResponsesStreamParser::new().parse_chunk(&sse).unwrap();
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::ReasoningSummaryDelta {
            text,
            obfuscation: Some(obfuscation),
            output_index: Some(0),
            content_index: Some(0),
        } if text == "thinking step" && obfuscation == "pad"
    )));
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::TextDeltaWithMetadata { text, .. } if text == "answer text"
    )));
}

#[test]
fn item_done_only_summary_becomes_hook_visible_semantic_delta() {
    let sse = [
            sse_event(
                "response.created",
                r#"{"type":"response.created","sequence_number":0,"response":{"id":"resp_summary","model":"model","status":"in_progress"}}"#,
            ),
            sse_event(
                "response.output_item.added",
                r#"{"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"reasoning","id":"rs_provider","summary":[],"content":[]}}"#,
            ),
            sse_event(
                "response.output_item.done",
                r#"{"type":"response.output_item.done","sequence_number":2,"output_index":0,"item":{"type":"reasoning","id":"rs_provider","summary":[{"type":"summary_text","text":"late summary"}],"content":[]}}"#,
            ),
            sse_event(
                "response.completed",
                r#"{"type":"response.completed","sequence_number":3,"response":{"id":"resp_summary","model":"model","status":"completed","output":[],"usage":null}}"#,
            ),
        ]
        .concat();

    let deltas = ResponsesStreamParser::new()
        .parse_chunk(&sse)
        .expect("valid item-done summary");
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::ReasoningSummaryDelta {
            text,
            output_index: Some(0),
            content_index: Some(0),
            ..
        } if text == "late summary"
    )));
    let events = super::super::stream::ResponsesStreamFormatter::new().format_deltas(&deltas);
    let added = events
        .iter()
        .position(|event| event.event.as_deref() == Some("response.reasoning_summary_part.added"))
        .expect("summary part added");
    let done = events
        .iter()
        .position(|event| event.event.as_deref() == Some("response.reasoning_summary_part.done"))
        .expect("summary part done");
    assert!(added < done);
}

#[test]
fn refusal_delta_remains_distinct_from_output_text() {
    let sse = [
            sse_event(
                "response.created",
                r#"{"type":"response.created","sequence_number":0,"response":{"id":"resp_refusal","model":"model","status":"in_progress"}}"#,
            ),
            sse_event(
                "response.output_item.added",
                r#"{"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"message","id":"msg_refusal","status":"in_progress","role":"assistant","content":[]}}"#,
            ),
            sse_event(
                "response.content_part.added",
                r#"{"type":"response.content_part.added","sequence_number":2,"item_id":"msg_refusal","output_index":0,"content_index":0,"part":{"type":"refusal","refusal":""}}"#,
            ),
            sse_event(
                "response.refusal.delta",
                r#"{"type":"response.refusal.delta","sequence_number":3,"item_id":"msg_refusal","output_index":0,"content_index":0,"delta":"cannot comply"}"#,
            ),
        ]
        .concat();
    let deltas = ResponsesStreamParser::new()
        .parse_chunk(&sse)
        .expect("dated refusal events");
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::RefusalDeltaWithIndex {
            text,
            output_index: 0,
            content_index: 0,
        } if text == "cannot comply"
    )));
    assert!(
        !deltas
            .iter()
            .any(|delta| matches!(delta, AiStreamDelta::TextDelta(_)))
    );
}

#[test]
fn test_done_sentinel_before_terminal_event_is_rejected() {
    let sse = sse_data("[DONE]");
    let mut parser = ResponsesStreamParser::new();
    let error = parser
        .parse_chunk(&sse)
        .expect_err("bare transport terminator must not invent completion");
    assert!(error.to_string().contains("before a terminal"));
}

#[test]
fn rejects_rolling_or_mismatched_provider_events() {
    // 未知顶层扩展事件优雅忽略且消费其 sequence_number，不中断后续合法事件流。
    let future_then_created = [
        sse_event(
            "response.future.delta",
            r#"{"type":"response.future.delta","sequence_number":0}"#,
        ),
        sse_event(
            "response.created",
            r#"{"type":"response.created","sequence_number":1,"response":{"id":"resp_future","model":"model","status":"in_progress"}}"#,
        ),
    ]
    .concat();
    let deltas = ResponsesStreamParser::new()
        .parse_chunk(&future_then_created)
        .expect("unknown extension event with valid sequence_number should be ignored");
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::MessageStart { id, .. } if id == "resp_future"
    )));

    // event 与 payload["type"] 不一致仍严格拒绝。
    let mismatched = sse_event(
        "response.output_text.delta",
        r#"{"type":"response.refusal.delta","sequence_number":0,"delta":"no"}"#,
    );
    let error = ResponsesStreamParser::new()
        .parse_chunk(&mismatched)
        .expect_err("mismatched event name and payload type must fail");
    assert!(error.to_string().contains("does not match"));
}

#[test]
fn rejects_malformed_done_event_references_and_payloads() {
    let message_prefix = [
            sse_event(
                "response.created",
                r#"{"type":"response.created","sequence_number":0,"response":{"id":"resp_1","model":"model","status":"in_progress"}}"#,
            ),
            sse_event(
                "response.output_item.added",
                r#"{"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"message","id":"msg_1","status":"in_progress","role":"assistant","content":[]}}"#,
            ),
            sse_event(
                "response.content_part.added",
                r#"{"type":"response.content_part.added","sequence_number":2,"item_id":"msg_1","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[],"logprobs":[]}}"#,
            ),
        ]
        .concat();
    let mut parser = ResponsesStreamParser::new();
    parser.parse_chunk(&message_prefix).expect("message prefix");
    let error = parser
            .parse_chunk(&sse_event(
                "response.output_text.done",
                r#"{"type":"response.output_text.done","sequence_number":3,"item_id":"wrong","output_index":0,"content_index":0,"text":"answer","logprobs":[]}"#,
            ))
            .expect_err("done event with a mismatched item id");
    assert!(error.to_string().contains("item_id"));

    let function_prefix = [
            sse_event(
                "response.created",
                r#"{"type":"response.created","sequence_number":0,"response":{"id":"resp_2","model":"model","status":"in_progress"}}"#,
            ),
            sse_event(
                "response.output_item.added",
                r#"{"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"lookup","arguments":"","status":"in_progress"}}"#,
            ),
        ]
        .concat();
    let mut parser = ResponsesStreamParser::new();
    parser
        .parse_chunk(&function_prefix)
        .expect("function prefix");
    parser
            .parse_chunk(&sse_event(
                "response.function_call_arguments.done",
                r#"{"type":"response.function_call_arguments.done","sequence_number":2,"item_id":"wrong","output_index":0,"arguments":"{}"}"#,
            ))
            .expect_err("done event with a mismatched item id");
}

#[test]
fn stream_passes_function_call_arguments_through_verbatim_when_not_json() {
    // 客户端入参是逐字字节：上游发出未闭合 JSON 不能掐断流，
    // 字节原样下发——不补全、不替换、不丢弃。
    let sse = [
            sse_event(
                "response.created",
                r#"{"type":"response.created","sequence_number":0,"response":{"id":"resp_1","model":"model","status":"in_progress"}}"#,
            ),
            sse_event(
                "response.output_item.added",
                r#"{"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"local_probe","arguments":"","status":"in_progress"}}"#,
            ),
            sse_event(
                "response.function_call_arguments.done",
                r#"{"type":"response.function_call_arguments.done","sequence_number":2,"item_id":"fc_1","output_index":0,"arguments":"{\"path\":\"/tmp/x\""}"#,
            ),
            sse_event(
                "response.output_item.done",
                r#"{"type":"response.output_item.done","sequence_number":3,"output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"local_probe","arguments":"{\"path\":\"/tmp/x\"","status":"completed"}}"#,
            ),
            sse_event(
                "response.completed",
                r#"{"type":"response.completed","sequence_number":4,"response":{"id":"resp_1","model":"model","status":"completed","output":[{"type":"function_call","id":"fc_1","call_id":"call_1","name":"local_probe","arguments":"{\"path\":\"/tmp/x\"","status":"completed"}]}}"#,
            ),
        ]
        .concat();

    let deltas = ResponsesStreamParser::new()
        .parse_chunk(&sse)
        .expect("malformed client tool arguments must not fail the stream");

    assert!(deltas.iter().any(
            |delta| matches!(delta, AiStreamDelta::ToolCallDelta { arguments, .. } if arguments == r#"{"path":"/tmp/x""#)
        ));
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::ItemDone { item, .. }
            if item
                .tool_calls
                .iter()
                .flatten()
                .any(|call| call.arguments == r#"{"path":"/tmp/x""#)
    )));
}

#[test]
fn stream_passes_empty_function_call_arguments_through_verbatim() {
    let sse = [
            sse_event(
                "response.created",
                r#"{"type":"response.created","sequence_number":0,"response":{"id":"resp_1","model":"model","status":"in_progress"}}"#,
            ),
            sse_event(
                "response.output_item.added",
                r#"{"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"local_probe","arguments":"","status":"in_progress"}}"#,
            ),
            sse_event(
                "response.output_item.done",
                r#"{"type":"response.output_item.done","sequence_number":2,"output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"local_probe","arguments":"","status":"completed"}}"#,
            ),
        ]
        .concat();

    let deltas = ResponsesStreamParser::new()
        .parse_chunk(&sse)
        .expect("empty client tool arguments must not fail the stream");

    assert!(deltas.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::ItemDone { item, .. }
            if item
                .tool_calls
                .iter()
                .flatten()
                .any(|call| call.arguments.is_empty())
    )));
}

#[test]
fn unary_response_passes_function_call_arguments_through_verbatim_when_not_json() {
    let resource = dated_response(serde_json::json!({
        "output": [
            {
                "type": "function_call",
                "id": "fc_1",
                "call_id": "call_1",
                "name": "local_probe",
                "arguments": "{\"path\":\"/tmp/x\"",
                "status": "completed"
            }
        ]
    }));

    let response = ResponsesResponseParser
        .parse_response(resource)
        .expect("unary decode must keep client tool arguments verbatim");

    let arguments = response
        .tool_calls()
        .map(|call| call.arguments.as_str())
        .collect::<Vec<_>>();
    assert_eq!(arguments, ["{\"path\":\"/tmp/x\""]);
}

#[test]
fn test_stream_function_call_done_does_not_duplicate_start() {
    let sse = [
            sse_event(
                "response.created",
                r#"{"type":"response.created","sequence_number":0,"response":{"id":"resp_1","model":"model","status":"in_progress"}}"#,
            ),
            sse_event(
                "response.output_item.added",
                r#"{"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_abc","name":"get_weather","arguments":"","status":"in_progress"}}"#,
            ),
            sse_event(
                "response.function_call_arguments.delta",
                r#"{"type":"response.function_call_arguments.delta","sequence_number":2,"item_id":"fc_1","output_index":0,"delta":"{\"city\":\"Par"}"#,
            ),
            sse_event(
                "response.function_call_arguments.delta",
                r#"{"type":"response.function_call_arguments.delta","sequence_number":3,"item_id":"fc_1","output_index":0,"delta":"is\"}"}"#,
            ),
            sse_event(
                "response.output_item.done",
                r#"{"type":"response.output_item.done","sequence_number":4,"output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_abc","name":"get_weather","arguments":"{\"city\":\"Paris\"}","status":"completed"}}"#,
            ),
        ]
        .concat();

    let deltas = ResponsesStreamParser::new().parse_chunk(&sse).unwrap();
    assert_eq!(
        deltas
            .iter()
            .filter(|delta| matches!(delta, AiStreamDelta::ToolCallStart { .. }))
            .count(),
        1
    );
    assert_eq!(
        deltas
            .iter()
            .filter_map(|delta| match delta {
                AiStreamDelta::ToolCallDelta { arguments, .. } => Some(arguments.as_str()),
                _ => None,
            })
            .collect::<String>(),
        r#"{"city":"Paris"}"#
    );
}

#[test]
fn test_stream_function_call_done_emits_arguments_when_no_deltas() {
    let sse = [
            sse_event(
                "response.created",
                r#"{"type":"response.created","sequence_number":0,"response":{"id":"resp_1","model":"model","status":"in_progress"}}"#,
            ),
            sse_event(
                "response.output_item.added",
                r#"{"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_abc","name":"get_weather","arguments":"","status":"in_progress"}}"#,
            ),
            sse_event(
                "response.output_item.done",
                r#"{"type":"response.output_item.done","sequence_number":2,"output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_abc","name":"get_weather","arguments":"{\"city\":\"Paris\"}","status":"completed"}}"#,
            ),
        ]
        .concat();

    let deltas = ResponsesStreamParser::new().parse_chunk(&sse).unwrap();
    assert!(deltas.iter().any(
            |delta| matches!(delta, AiStreamDelta::ToolCallDelta { arguments, .. } if arguments == r#"{"city":"Paris"}"#)
        ));
}
#[test]
fn test_stream_emits_agent_result_once_and_rejects_deleted_media_result() {
    let agent_sse = [
            sse_event(
                "response.created",
                r#"{"type":"response.created","sequence_number":0,"response":{"id":"resp_1","model":"model","status":"in_progress"}}"#,
            ),
            sse_event(
                "response.output_item.added",
                r#"{"type":"response.output_item.added","sequence_number":1,"output_index":1,"item":{"id":"agent_1","type":"stravia:agent_result","status":"in_progress","path":"stravia://turns/aaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}"#,
            ),
            sse_event(
                "response.output_item.done",
                r#"{"type":"response.output_item.done","sequence_number":2,"output_index":1,"item":{"id":"agent_1","type":"stravia:agent_result","status":"completed","path":"stravia://turns/aaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}"#,
            ),
        ]
        .concat();

    let deltas = ResponsesStreamParser::new()
        .parse_chunk(&agent_sse)
        .unwrap();
    let results = deltas
        .iter()
        .filter_map(|delta| match delta {
            AiStreamDelta::Unknown { raw } => Some(raw),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(results.len(), 1);
    assert!(results[0].contains(r#""type":"stravia:agent_result""#));
    assert!(results[0].contains(r#""path":"stravia://turns/aaaaaaaaaaaaaaaaaaaaaaaaaaaa""#));

    let deleted_media_sse = [
        sse_event(
            "response.created",
            r#"{"type":"response.created","sequence_number":0,"response":{"id":"resp_2","model":"model","status":"in_progress"}}"#,
        ),
        sse_event(
            "response.output_item.added",
            r#"{"type":"response.output_item.added","sequence_number":1,"output_index":1,"item":{"id":"media_1","type":"stravia:media_result","status":"in_progress","path":"stravia://turns/bbbbbbbbbbbbbbbbbbbbbbbbbbbb","completion":"complete"}}"#,
        ),
    ]
    .concat();
    let error = ResponsesStreamParser::new()
        .parse_chunk(&deleted_media_sse)
        .expect_err("deleted media result extension");
    assert!(error.to_string().contains("stravia:media_result"));
}

#[test]
fn non_stream_output_text_annotations_survive_same_protocol_round_trip() {
    let response = dated_response(serde_json::json!({
        "id": "resp_annotation",
        "model": "model",
        "output": [{
            "type": "message",
            "id": "msg_annotation",
            "status": "completed",
            "role": "assistant",
            "content": [{
                "type": "output_text",
                "text": "Example",
                "annotations": [{
                    "type": "url_citation",
                    "start_index": 0,
                    "end_index": 7,
                    "url": "https://example.test",
                    "title": "Example"
                }],
                "logprobs": []
            }]
        }]
    }));
    let canonical = ResponsesResponseParser
        .parse_response(response)
        .expect("dated response");
    let encoded = super::super::formatter::ResponsesResponseFormatter.format_response(&canonical);

    assert_eq!(
        encoded["output"][0]["content"][0]["annotations"][0]["url"],
        "https://example.test"
    );
    assert_eq!(
        encoded["output"][0]["content"][0]["annotations"][0]["start_index"],
        0
    );
    assert_eq!(
        encoded["output"][0]["content"][0]["annotations"][0]["end_index"],
        7
    );
}

#[test]
fn preserves_output_text_annotations_for_same_protocol_reencoding() {
    let sse = [
            sse_event(
                "response.created",
                r#"{"type":"response.created","sequence_number":0,"response":{"id":"resp_provider","model":"model","status":"in_progress"}}"#,
            ),
            sse_event(
                "response.output_item.added",
                r#"{"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"message","id":"msg_provider","status":"in_progress","role":"assistant","content":[]}}"#,
            ),
            sse_event(
                "response.content_part.added",
                r#"{"type":"response.content_part.added","sequence_number":2,"item_id":"msg_provider","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[],"logprobs":[]}}"#,
            ),
            sse_event(
                "response.output_text.annotation.added",
                r#"{"type":"response.output_text.annotation.added","sequence_number":3,"item_id":"msg_provider","output_index":0,"content_index":0,"annotation_index":0,"annotation":{"type":"url_citation","start_index":0,"end_index":7,"url":"https://example.test","title":"Example"}}"#,
            ),
            sse_event(
                "response.output_text.delta",
                r#"{"type":"response.output_text.delta","sequence_number":4,"item_id":"msg_provider","output_index":0,"content_index":0,"delta":"Example","logprobs":[]}"#,
            ),
            sse_event(
                "response.content_part.done",
                r#"{"type":"response.content_part.done","sequence_number":5,"item_id":"msg_provider","output_index":0,"content_index":0,"part":{"type":"output_text","text":"Example","annotations":[{"type":"url_citation","start_index":0,"end_index":7,"url":"https://example.test","title":"Example"}],"logprobs":[]}}"#,
            ),
            sse_event(
                "response.output_item.done",
                r#"{"type":"response.output_item.done","sequence_number":6,"output_index":0,"item":{"type":"message","id":"msg_provider","status":"completed","role":"assistant","content":[{"type":"output_text","text":"Example","annotations":[{"type":"url_citation","start_index":0,"end_index":7,"url":"https://example.test","title":"Example"}],"logprobs":[]}]}}"#,
            ),
            sse_event(
                "response.completed",
                r#"{"type":"response.completed","sequence_number":7,"response":{"id":"resp_provider","model":"model","status":"completed","output":[],"usage":null}}"#,
            ),
        ]
        .concat();

    let deltas = ResponsesStreamParser::new()
        .parse_chunk(&sse)
        .expect("dated annotation event");
    let events = super::super::stream::ResponsesStreamFormatter::new().format_deltas(&deltas);
    let annotation = events
        .iter()
        .find(|event| event.event.as_deref() == Some("response.output_text.annotation.added"))
        .expect("re-encoded annotation");
    let body: Value = serde_json::from_str(&annotation.data).expect("annotation JSON");

    assert_eq!(body["type"], "response.output_text.annotation.added");
    assert_eq!(body["sequence_number"], 5);
    assert_eq!(body["annotation"]["url"], "https://example.test");
    assert_ne!(body["item_id"], "msg_provider");
}

#[test]
fn rejects_annotation_events_missing_required_dated_fields() {
    let malformed = [
        serde_json::json!({
            "type": "response.output_text.annotation.added",
            "sequence_number": 3,
            "item_id": "msg_provider",
            "output_index": 0,
            "content_index": 0,
            "annotation": null
        }),
        serde_json::json!({
            "type": "response.output_text.annotation.added",
            "sequence_number": 3,
            "item_id": "msg_provider",
            "output_index": 0,
            "content_index": 0,
            "annotation_index": 0
        }),
        serde_json::json!({
            "type": "response.output_text.annotation.added",
            "sequence_number": 3,
            "item_id": "msg_provider",
            "output_index": 0,
            "content_index": 0,
            "annotation_index": 0,
            "annotation": {"type": "url_citation", "url": "https://example.test"}
        }),
    ];

    for event in malformed {
        let sse = [
                sse_event(
                    "response.created",
                    r#"{"type":"response.created","sequence_number":0,"response":{"id":"resp_provider","model":"model","status":"in_progress"}}"#,
                ),
                sse_event(
                    "response.output_item.added",
                    r#"{"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"message","id":"msg_provider","status":"in_progress","role":"assistant","content":[]}}"#,
                ),
                sse_event(
                    "response.content_part.added",
                    r#"{"type":"response.content_part.added","sequence_number":2,"item_id":"msg_provider","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[],"logprobs":[]}}"#,
                ),
                sse_event(
                    "response.output_text.annotation.added",
                    &event.to_string(),
                ),
            ]
            .concat();

        let error = ResponsesStreamParser::new()
            .parse_chunk(&sse)
            .expect_err("malformed dated annotation event");
        assert!(error.to_string().contains("annotation"));
    }
}
#[test]
fn rejects_response_resource_missing_a_required_field() {
    let mut response = dated_response(serde_json::json!({
        "id": "resp_provider",
        "model": "logical-model"
    }));
    response
        .as_object_mut()
        .expect("response object")
        .remove("temperature");

    let error = ResponsesResponseParser
        .parse_response(response)
        .expect_err("missing required response field must fail");

    assert!(error.to_string().contains("temperature"));
}
#[test]
fn rejects_unknown_response_status() {
    let error = ResponsesResponseParser
        .parse_response(dated_response(serde_json::json!({
            "status": "future_status"
        })))
        .expect_err("dated status enum is closed");

    assert!(error.to_string().contains("response status"));
}

#[test]
fn sse_parser_handles_crlf_split_at_every_boundary() {
    let created = sse_event(
        "response.created",
        r#"{"type":"response.created","sequence_number":0,"response":{"id":"resp_1","model":"model","status":"in_progress"}}"#,
    );
    let completed = sse_event(
        "response.completed",
        r#"{"type":"response.completed","sequence_number":1,"response":{"id":"resp_1","model":"model","status":"completed"}}"#,
    );
    let stream = format!("{created}{completed}data: [DONE]\n\n").replace('\n', "\r\n");

    for split in 0..=stream.len() {
        let mut parser = ResponsesStreamParser::new();
        let mut deltas = parser
            .parse_chunk(&stream[..split])
            .expect("first arbitrary chunk");
        deltas.extend(
            parser
                .parse_chunk(&stream[split..])
                .expect("second arbitrary chunk"),
        );
        deltas.extend(parser.finish().expect("complete dated stream"));
        assert!(
            deltas
                .iter()
                .any(|delta| matches!(delta, AiStreamDelta::Done { .. })),
            "missing terminal delta at byte split {split}"
        );
    }
}

#[test]
fn stream_ignores_codex_and_responsesapi_events_without_sequence_number() {
    let sse = [
        sse_event(
            "codex.response.metadata",
            r#"{"type":"codex.response.metadata","trace_id":"t0"}"#,
        ),
        sse_event(
            "responsesapi.pre_start",
            r#"{"type":"responsesapi.pre_start","sequence_number":null}"#,
        ),
        sse_event(
            "response.created",
            r#"{"type":"response.created","sequence_number":0,"response":{"id":"resp_codex_1","model":"gpt-5.4","status":"in_progress"}}"#,
        ),
        sse_event(
            "response.output_item.added",
            r#"{"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"message","id":"msg_1","status":"in_progress","role":"assistant","content":[]}}"#,
        ),
        sse_event(
            "response.content_part.added",
            r#"{"type":"response.content_part.added","sequence_number":2,"item_id":"msg_1","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[],"logprobs":[]}}"#,
        ),
        sse_event(
            "response.output_text.delta",
            r#"{"type":"response.output_text.delta","sequence_number":3,"item_id":"msg_1","output_index":0,"content_index":0,"delta":"ok"}"#,
        ),
        sse_event(
            "codex.response.metadata",
            r#"{"type":"codex.response.metadata","turn_state":"opaque"}"#,
        ),
        sse_event(
            "responsesapi.keepalive",
            r#"{"type":"responsesapi.keepalive"}"#,
        ),
        sse_event(
            "response.content_part.done",
            r#"{"type":"response.content_part.done","sequence_number":4,"item_id":"msg_1","output_index":0,"content_index":0,"part":{"type":"output_text","text":"ok","annotations":[],"logprobs":[]}}"#,
        ),
        sse_event(
            "response.output_item.done",
            r#"{"type":"response.output_item.done","sequence_number":5,"output_index":0,"item":{"type":"message","id":"msg_1","status":"completed","role":"assistant","content":[{"type":"output_text","text":"ok","annotations":[],"logprobs":[]}]}}"#,
        ),
        sse_event(
            "response.completed",
            r#"{"type":"response.completed","sequence_number":6,"response":{"id":"resp_codex_1","model":"gpt-5.4","status":"completed","output":[],"usage":null}}"#,
        ),
    ]
    .concat();

    let mut parser = ResponsesStreamParser::new();
    let deltas = parser
        .parse_chunk(&sse)
        .expect("unnumbered codex/responsesapi events must be skipped without advancing sequence");
    parser.finish().expect("stream terminates cleanly");
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::TextDeltaWithMetadata { text, .. } if text == "ok"
    )));
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::Done { stop_reason } if stop_reason == "stop"
    )));
    assert!(
        !deltas
            .iter()
            .any(|delta| matches!(delta, AiStreamDelta::Unknown { .. })),
        "unknown provider events must not leak into canonical IR"
    );
}

#[test]
fn stream_consumes_sequence_number_of_numbered_codex_and_responsesapi_events() {
    let sse = [
        sse_event(
            "codex.response.metadata",
            r#"{"type":"codex.response.metadata","sequence_number":0,"headers":{"x-codex":"a"}}"#,
        ),
        sse_event(
            "response.created",
            r#"{"type":"response.created","sequence_number":1,"response":{"id":"resp_codex_2","model":"gpt-5.4","status":"in_progress"}}"#,
        ),
        sse_event(
            "response.output_item.added",
            r#"{"type":"response.output_item.added","sequence_number":2,"output_index":0,"item":{"type":"message","id":"msg_1","status":"in_progress","role":"assistant","content":[]}}"#,
        ),
        sse_event(
            "response.content_part.added",
            r#"{"type":"response.content_part.added","sequence_number":3,"item_id":"msg_1","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[],"logprobs":[]}}"#,
        ),
        sse_event(
            "response.output_text.delta",
            r#"{"type":"response.output_text.delta","sequence_number":4,"item_id":"msg_1","output_index":0,"content_index":0,"delta":"hi"}"#,
        ),
        sse_event(
            "responsesapi.telemetry",
            r#"{"type":"responsesapi.telemetry","sequence_number":5,"latency_ms":12}"#,
        ),
        sse_event(
            "response.content_part.done",
            r#"{"type":"response.content_part.done","sequence_number":6,"item_id":"msg_1","output_index":0,"content_index":0,"part":{"type":"output_text","text":"hi","annotations":[],"logprobs":[]}}"#,
        ),
        sse_event(
            "response.output_item.done",
            r#"{"type":"response.output_item.done","sequence_number":7,"output_index":0,"item":{"type":"message","id":"msg_1","status":"completed","role":"assistant","content":[{"type":"output_text","text":"hi","annotations":[],"logprobs":[]}]}}"#,
        ),
        sse_event(
            "response.completed",
            r#"{"type":"response.completed","sequence_number":8,"response":{"id":"resp_codex_2","model":"gpt-5.4","status":"completed","output":[],"usage":null}}"#,
        ),
    ]
    .concat();

    let mut parser = ResponsesStreamParser::new();
    let deltas = parser
        .parse_chunk(&sse)
        .expect("numbered codex/responsesapi events must consume sequence_number cleanly");
    parser.finish().expect("stream terminates cleanly");
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::TextDeltaWithMetadata { text, .. } if text == "hi"
    )));
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::Done { stop_reason } if stop_reason == "stop"
    )));
    assert!(
        !deltas
            .iter()
            .any(|delta| matches!(delta, AiStreamDelta::Unknown { .. }))
    );
}

#[test]
fn unknown_top_level_events_deduplicate_warnings_per_parser_and_never_log_payload() {
    use std::sync::{Arc, Mutex};
    use tracing::field::{Field, Visit};
    use tracing::{Event, Level, Metadata, Subscriber, span};

    #[derive(Default)]
    struct WarnCollector {
        warnings: Mutex<Vec<String>>,
    }

    struct FieldRecorder(String);
    impl Visit for FieldRecorder {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0.push_str(&format!(" {}={value:?}", field.name()));
        }
    }

    impl Subscriber for WarnCollector {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            *metadata.level() <= Level::WARN
        }
        fn new_span(&self, _span: &span::Attributes<'_>) -> span::Id {
            span::Id::from_u64(1)
        }
        fn record(&self, _span: &span::Id, _values: &span::Record<'_>) {}
        fn record_follows_from(&self, _span: &span::Id, _follows: &span::Id) {}
        fn event(&self, event: &Event<'_>) {
            if *event.metadata().level() == Level::WARN {
                let mut recorder = FieldRecorder(String::new());
                event.record(&mut recorder);
                self.warnings.lock().expect("lock").push(recorder.0);
            }
        }
        fn enter(&self, _span: &span::Id) {}
        fn exit(&self, _span: &span::Id) {}
    }

    let collector = Arc::new(WarnCollector::default());
    let sse = [
        sse_event(
            "gateway.metadata",
            r#"{"type":"gateway.metadata","secret":"super-secret-payload-value"}"#,
        ),
        sse_event(
            "response.future.delta",
            r#"{"type":"response.future.delta","sequence_number":0,"secret":"super-secret-payload-value"}"#,
        ),
        sse_event(
            "response.future.delta",
            r#"{"type":"response.future.delta","sequence_number":1,"secret":"super-secret-payload-value"}"#,
        ),
        sse_event(
            "gateway.metadata",
            r#"{"type":"gateway.metadata","secret":"super-secret-payload-value"}"#,
        ),
        sse_event(
            "response.created",
            r#"{"type":"response.created","sequence_number":2,"response":{"id":"resp_w","model":"model","status":"in_progress"}}"#,
        ),
        sse_event(
            "response.completed",
            r#"{"type":"response.completed","sequence_number":3,"response":{"id":"resp_w","model":"model","status":"completed","output":[],"usage":null}}"#,
        ),
    ]
    .concat();

    tracing::subscriber::with_default(collector.clone(), || {
        let mut parser = ResponsesStreamParser::new();
        let deltas = parser
            .parse_chunk(&sse)
            .expect("unknown events ignored with continuous sequence");
        parser.finish().expect("completed");
        assert!(
            deltas
                .iter()
                .any(|delta| matches!(delta, AiStreamDelta::Done { .. }))
        );
    });

    let warnings = collector.warnings.lock().expect("lock");
    assert_eq!(
        warnings.len(),
        2,
        "each unknown event type should warn exactly once per parser instance: {warnings:?}"
    );
    assert!(warnings[0].contains("gateway.metadata"));
    assert!(warnings[0].contains("has_sequence_number=false"));
    assert!(warnings[1].contains("response.future.delta"));
    assert!(warnings[1].contains("has_sequence_number=true"));
    for entry in warnings.iter() {
        assert!(
            !entry.contains("super-secret-payload-value"),
            "warn log must never include payload body: {entry}"
        );
    }
}

#[test]
fn unknown_event_rejects_invalid_or_out_of_order_sequence_number() {
    for invalid_seq in ["-1", "\"0\"", "1.5", "true", "{}", "[]"] {
        let sse = sse_event(
            "response.future.delta",
            &format!(r#"{{"type":"response.future.delta","sequence_number":{invalid_seq}}}"#),
        );
        let error = ResponsesStreamParser::new()
            .parse_chunk(&sse)
            .expect_err("non-u64 sequence_number must fail");
        assert!(
            error.to_string().contains("non-negative integer"),
            "unexpected error for {invalid_seq}: {error}"
        );
    }

    let wrong_seq = sse_event(
        "gateway.metadata",
        r#"{"type":"gateway.metadata","sequence_number":2}"#,
    );
    let error = ResponsesStreamParser::new()
        .parse_chunk(&wrong_seq)
        .expect_err("out-of-order sequence_number must fail");
    assert!(error.to_string().contains("does not match 0"));
}

#[test]
fn core_error_and_strict_validation_boundaries_remain_enforced() {
    // 缺失 event: 行的非 [DONE] 帧仍严格拒绝。
    let missing_event = sse_data(r#"{"type":"response.created","sequence_number":0}"#);
    let error = ResponsesStreamParser::new()
        .parse_chunk(&missing_event)
        .expect_err("missing event line must fail");
    assert!(error.to_string().contains("event name missing"));

    // 已知事件缺必填字段仍报错。
    let missing_response = sse_event(
        "response.created",
        r#"{"type":"response.created","sequence_number":0}"#,
    );
    let error = ResponsesStreamParser::new()
        .parse_chunk(&missing_response)
        .expect_err("response.created without response must fail");
    assert!(error.to_string().contains("missing response"));

    // error 与 response.failed 仍产出 StreamError。
    let error_sse = sse_event(
        "error",
        r#"{"type":"error","sequence_number":0,"error":{"type":"server_error","message":"boom"}}"#,
    );
    let deltas = ResponsesStreamParser::new()
        .parse_chunk(&error_sse)
        .expect("error event should emit StreamError delta");
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::StreamError { error } if error.message == "boom"
    )));

    let failed_sse = [
        sse_event(
            "response.created",
            r#"{"type":"response.created","sequence_number":0,"response":{"id":"resp_f","model":"model","status":"in_progress"}}"#,
        ),
        sse_event(
            "response.failed",
            r#"{"type":"response.failed","sequence_number":1,"response":{"id":"resp_f","model":"model","status":"failed","error":{"message":"upstream failed"}}}"#,
        ),
    ]
    .concat();
    let mut parser = ResponsesStreamParser::new();
    let deltas = parser
        .parse_chunk(&failed_sse)
        .expect("response.failed should emit StreamError delta");
    parser.finish().expect("failed response is terminal");
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::StreamError { error } if error.message == "upstream failed"
    )));
}

#[test]
fn sse_parser_accepts_compact_colon_and_multiline_data_frames() {
    let created = dated_response(serde_json::json!({
        "id": "resp_compact",
        "model": "gpt-5.4",
        "status": "in_progress"
    }));
    let completed = dated_response(serde_json::json!({
        "id": "resp_compact",
        "model": "gpt-5.4",
        "status": "completed"
    }));
    let created_payload = serde_json::json!({
        "type": "response.created",
        "sequence_number": 0,
        "response": created,
    });
    let completed_pretty = serde_json::to_string_pretty(&serde_json::json!({
        "type": "response.completed",
        "sequence_number": 1,
        "response": completed,
    }))
    .expect("pretty JSON");
    let multiline_completed_data: String = completed_pretty
        .lines()
        .enumerate()
        .map(|(idx, line)| {
            if idx % 2 == 0 {
                format!("data:{line}\n")
            } else {
                format!("data: {line}\n")
            }
        })
        .collect();

    let sse = format!(
        "event:response.created\ndata:{created_payload}\n\nevent:response.completed\n{multiline_completed_data}\ndata:[DONE]\n\n"
    );

    let mut parser = ResponsesStreamParser::new();
    let deltas = parser
        .parse_chunk(&sse)
        .expect("compact colon and multiline data SSE frames must parse");
    parser.finish().expect("completed");
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::MessageStart { id, .. } if id == "resp_compact"
    )));
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::Done { stop_reason } if stop_reason == "stop"
    )));
}

#[test]
fn unknown_event_warnings_are_bounded_sanitized_and_utf8_safe() {
    use std::sync::{Arc, Mutex};
    use tracing::field::{Field, Visit};
    use tracing::{Event, Level, Metadata, Subscriber, span};

    struct CapturedWarning {
        raw: String,
        event_type: Option<String>,
        truncated: Option<bool>,
    }

    #[derive(Default)]
    struct StructuredWarnCollector {
        warnings: Mutex<Vec<CapturedWarning>>,
    }

    #[derive(Default)]
    struct StructuredRecorder {
        raw: String,
        event_type: Option<String>,
        truncated: Option<bool>,
    }

    impl Visit for StructuredRecorder {
        fn record_str(&mut self, field: &Field, value: &str) {
            if field.name() == "event_type" {
                self.event_type = Some(value.to_owned());
            }
            self.raw.push_str(&format!(" {}={value}", field.name()));
        }

        fn record_bool(&mut self, field: &Field, value: bool) {
            if field.name() == "truncated" {
                self.truncated = Some(value);
            }
            self.raw.push_str(&format!(" {}={value}", field.name()));
        }

        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.raw.push_str(&format!(" {}={value:?}", field.name()));
        }
    }

    impl Subscriber for StructuredWarnCollector {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            *metadata.level() <= Level::WARN
        }
        fn new_span(&self, _span: &span::Attributes<'_>) -> span::Id {
            span::Id::from_u64(1)
        }
        fn record(&self, _span: &span::Id, _values: &span::Record<'_>) {}
        fn record_follows_from(&self, _span: &span::Id, _follows: &span::Id) {}
        fn event(&self, event: &Event<'_>) {
            if *event.metadata().level() == Level::WARN {
                let mut recorder = StructuredRecorder::default();
                event.record(&mut recorder);
                self.warnings.lock().expect("lock").push(CapturedWarning {
                    raw: recorder.raw,
                    event_type: recorder.event_type,
                    truncated: recorder.truncated,
                });
            }
        }
        fn enter(&self, _span: &span::Id) {}
        fn exit(&self, _span: &span::Id) {}
    }

    // 1. 超过 MAX_WARNED_UNKNOWN_EVENTS 个不同事件名：去重集合停止增长，仅触发一次汇总 warn。
    let overflow_collector = Arc::new(StructuredWarnCollector::default());
    let mut parser = ResponsesStreamParser::new();
    tracing::subscriber::with_default(overflow_collector.clone(), || {
        for idx in 0..(MAX_WARNED_UNKNOWN_EVENTS + 20) {
            let name = format!("vendor.custom.event.{idx}");
            let payload = serde_json::json!({ "type": name });
            parser
                .parse_websocket_event(&payload)
                .expect("unknown event ignored");
        }
    });
    assert_eq!(
        parser.warned_unknown_events.len(),
        MAX_WARNED_UNKNOWN_EVENTS
    );
    assert!(parser.warned_unknown_events_overflow);
    let overflow_warnings = overflow_collector.warnings.lock().expect("lock");
    assert_eq!(
        overflow_warnings.len(),
        MAX_WARNED_UNKNOWN_EVENTS + 1,
        "must emit at most MAX_WARNED_UNKNOWN_EVENTS per-event warns plus one overflow summary"
    );
    assert!(
        overflow_warnings
            .last()
            .expect("summary warning")
            .raw
            .contains("warning limit reached")
    );

    // 2. 超长多字节 UTF-8 事件名及含控制字符事件名：安全截断清洗、绝不 panic、不含裸控制字符。
    let sanitize_collector = Arc::new(StructuredWarnCollector::default());
    let mut sanitize_parser = ResponsesStreamParser::new();
    let long_utf8_event = format!("custom.{}", "界🚀".repeat(40));
    let control_event = "custom.inject\r\nFAKE_LOG\t\x1b[31mred".to_string();
    tracing::subscriber::with_default(sanitize_collector.clone(), || {
        sanitize_parser
            .parse_websocket_event(&serde_json::json!({ "type": long_utf8_event }))
            .expect("long utf8 unknown event ignored");
        sanitize_parser
            .parse_websocket_event(&serde_json::json!({ "type": control_event }))
            .expect("control-char unknown event ignored");
    });
    let sanitized_warnings = sanitize_collector.warnings.lock().expect("lock");
    assert_eq!(sanitized_warnings.len(), 2);

    let logged_utf8 = sanitized_warnings[0]
        .event_type
        .as_deref()
        .expect("event_type recorded");
    assert!(logged_utf8.len() <= MAX_LOGGED_UNKNOWN_EVENT_BYTES);
    assert!(logged_utf8.starts_with("custom."));
    assert_eq!(sanitized_warnings[0].truncated, Some(true));

    let logged_ctrl = sanitized_warnings[1]
        .event_type
        .as_deref()
        .expect("event_type recorded");
    assert!(logged_ctrl.len() <= MAX_LOGGED_UNKNOWN_EVENT_BYTES);
    assert!(
        !logged_ctrl.chars().any(char::is_control),
        "sanitized event name must not contain control characters: {logged_ctrl:?}"
    );
    assert!(logged_ctrl.contains("\\r\\n"));
    assert!(logged_ctrl.contains("\\t"));
    assert_eq!(sanitized_warnings[1].truncated, Some(false));
}

#[test]
fn empty_event_name_is_rejected_on_sse_and_websocket_paths() {
    for raw_sse in [
        "event:\ndata: {\"type\":\"\"}\n\n",
        "event:   \ndata: {\"type\":\"\"}\n\n",
        "event: response.created\nevent:\ndata: {\"type\":\"\"}\n\n",
    ] {
        let error = ResponsesStreamParser::new()
            .parse_chunk(raw_sse)
            .expect_err("empty SSE event name must be rejected");
        assert!(
            error.to_string().contains("event name missing"),
            "unexpected error for {raw_sse:?}: {error}"
        );
    }

    for payload in [
        serde_json::json!({"type": ""}),
        serde_json::json!({"type": "   "}),
    ] {
        let error = ResponsesStreamParser::new()
            .parse_websocket_event(&payload)
            .expect_err("empty websocket event type must be rejected");
        assert!(
            error.to_string().contains("event name missing"),
            "unexpected error for {payload}: {error}"
        );
    }
}

#[test]
fn trailing_unknown_events_after_terminal_are_ignored_while_known_events_fail() {
    let sse = [
        sse_event(
            "response.created",
            r#"{"type":"response.created","sequence_number":0,"response":{"id":"resp_t","model":"model","status":"in_progress"}}"#,
        ),
        sse_event(
            "response.completed",
            r#"{"type":"response.completed","sequence_number":1,"response":{"id":"resp_t","model":"model","status":"completed","output":[],"usage":null}}"#,
        ),
        sse_event(
            "codex.response.metadata",
            r#"{"type":"codex.response.metadata","turn":"after-terminal"}"#,
        ),
        sse_event(
            "codex.response.summary",
            r#"{"type":"codex.response.summary","sequence_number":2}"#,
        ),
    ]
    .concat();

    let mut parser = ResponsesStreamParser::new();
    let deltas = parser
        .parse_chunk(&sse)
        .expect("trailing unknown extension events after terminal must be ignored");
    assert!(
        deltas
            .iter()
            .any(|delta| matches!(delta, AiStreamDelta::Done { .. }))
    );

    // 终态后仍严格拒绝已知核心事件，不放宽既有协议约束。
    let known_after_terminal = sse_event(
        "response.output_text.delta",
        r#"{"type":"response.output_text.delta","sequence_number":3,"item_id":"msg_1","output_index":0,"content_index":0,"delta":"late"}"#,
    );
    let err = parser
        .parse_chunk(&known_after_terminal)
        .expect_err("known core event after terminal must still fail");
    assert!(err.to_string().contains("after a terminal event"));
}
