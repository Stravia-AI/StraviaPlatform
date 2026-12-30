use super::*;
use stravia_runtime_contract::protocol::ir::AiItem;
use stravia_runtime_contract::protocol::ir::ContentBlock;
use stravia_runtime_contract::protocol::ir::MessageContent;

fn completed_history(events: &[SseEvent]) -> Vec<serde_json::Value> {
    event_bodies(events)
        .into_iter()
        .filter(|body| body["type"] == "response.output_item.done")
        .map(|body| body["item"].clone())
        .collect()
}

#[test]
fn empty_reasoning_delta_opens_signature_carrier_without_emitting_empty_text() {
    for indexed in [false, true] {
        let delta = if indexed {
            AiStreamDelta::ThinkingDeltaWithMetadata {
                text: String::new(),
                output_index: Some(0),
                content_index: Some(0),
                obfuscation: None,
            }
        } else {
            AiStreamDelta::ThinkingDelta(String::new())
        };
        let mut formatter = ResponsesStreamFormatter::new();
        let events = formatter.format_deltas(&[
            delta,
            AiStreamDelta::ItemDone {
                index: 0,
                item: AiItem::reasoning(vec![], vec![], Some("protected-state".into())),
            },
            AiStreamDelta::Done {
                stop_reason: "stop".into(),
            },
        ]);
        let bodies = event_bodies(&events);
        assert!(
            !bodies
                .iter()
                .any(|body| body["type"] == "response.reasoning_text.delta")
        );
        let history = completed_history(&events);
        assert_eq!(history.len(), 1);
        assert_eq!(history[0]["encrypted_content"], "protected-state");
        assert!(
            history[0]
                .get("content")
                .and_then(serde_json::Value::as_array)
                .is_none_or(Vec::is_empty)
        );
    }
}

#[test]
fn reverse_tool_completions_drain_immediately_when_first_call_finishes() {
    let mut formatter = ResponsesStreamFormatter::new();
    let started = formatter.format_deltas(&[
        AiStreamDelta::ToolCallStart {
            index: 0,
            id: "first".into(),
            name: "read".into(),
            format: Default::default(),
        },
        AiStreamDelta::ToolCallStart {
            index: 1,
            id: "second".into(),
            name: "grep".into(),
            format: Default::default(),
        },
    ]);
    assert_eq!(
        event_bodies(&started)
            .iter()
            .filter(|body| body["type"] == "response.output_item.added")
            .count(),
        2
    );
    let second = formatter.format_deltas(&[AiStreamDelta::ItemDone {
        index: 1,
        item: function_call_item("second", "grep", "{\"pattern\":\"x\"}"),
    }]);
    assert!(completed_history(&second).is_empty());
    let first = formatter.format_deltas(&[AiStreamDelta::ItemDone {
        index: 0,
        item: function_call_item("first", "read", "{\"path\":\"a\"}"),
    }]);
    let history = completed_history(&first);
    assert_eq!(history.len(), 2);
    assert_eq!(history[0]["call_id"], "first");
    assert_eq!(history[1]["call_id"], "second");
    assert_eq!(
        event_bodies(&first)
            .iter()
            .filter(|body| body["type"] == "response.function_call_arguments.done")
            .count(),
        2
    );
    assert!(
        !event_bodies(&first)
            .iter()
            .any(|body| body.get("response").is_some())
    );
    let tail = formatter.format_deltas(&[AiStreamDelta::Done {
        stop_reason: "tool_calls".into(),
    }]);
    assert!(completed_history(&tail).is_empty());
    let terminal = event_bodies(&tail)
        .into_iter()
        .find(|body| body["type"] == "response.completed")
        .unwrap();
    assert_eq!(
        terminal["response"]["output"],
        serde_json::Value::Array(history)
    );
}

#[test]
fn native_multipart_completion_preserves_annotations_refusal_and_item_fields() {
    use stravia_runtime_contract::protocol::ir::{AiItem, AiItemMetadata};
    let mut formatter = ResponsesStreamFormatter::new();
    let annotation = serde_json::json!({"type":"url_citation", "url":"https://example.test"});
    let mut item = AiItem::output_text("answer");
    item.meta = Some(AiItemMetadata::boxed(serde_json::json!({
        "__open_responses_content": [
            {"type":"output_text", "text":"answer", "annotations":[annotation], "logprobs":[]},
            {"type":"refusal", "refusal":"no"}
        ],
        "__open_responses_item_fields": {"custom_field":"kept"}
    })));
    let events = formatter.format_deltas(&[
        AiStreamDelta::TextDeltaWithMetadata {
            text: "answer".into(),
            logprobs: Vec::new(),
            obfuscation: None,
            output_index: Some(0),
            content_index: Some(0),
        },
        AiStreamDelta::RefusalDeltaWithIndex {
            text: "no".into(),
            output_index: 0,
            content_index: 1,
        },
        AiStreamDelta::Unknown {
            raw: serde_json::json!({
                "__open_responses_event": {
                    "type":"response.output_text.annotation.added", "output_index":0,
                    "content_index":0, "annotation_index":0, "annotation":annotation
                }
            })
            .to_string(),
        },
        AiStreamDelta::ItemDone {
            index: 0,
            item: item.clone(),
        },
    ]);
    let history = completed_history(&events);
    assert_eq!(history.len(), 1);
    assert_eq!(history[0]["custom_field"], "kept");
    assert_eq!(history[0]["content"][0]["annotations"][0], annotation);
    assert_eq!(history[0]["content"][1]["refusal"], "no");
    let bodies = event_bodies(&events);
    let item_done = bodies
        .iter()
        .position(|body| body["type"] == "response.output_item.done")
        .unwrap();
    for kind in [
        "response.output_text.annotation.added",
        "response.output_text.done",
        "response.refusal.done",
        "response.content_part.done",
    ] {
        assert!(bodies.iter().position(|body| body["type"] == kind).unwrap() < item_done);
    }
    let tail = formatter.format_deltas(&[
        AiStreamDelta::ItemDone { index: 0, item },
        AiStreamDelta::Done {
            stop_reason: "stop".into(),
        },
    ]);
    assert!(completed_history(&tail).is_empty());
    let terminal = event_bodies(&tail)
        .into_iter()
        .find(|body| body["type"] == "response.completed")
        .unwrap();
    assert_eq!(
        terminal["response"]["output"],
        serde_json::Value::Array(history)
    );
}

#[test]
fn unindexed_text_closes_before_indexed_reasoning_without_waiting_for_terminal() {
    use stravia_runtime_contract::protocol::ir::AiItem;

    let mut formatter = ResponsesStreamFormatter::new();
    let mut events = formatter.format_deltas(&[AiStreamDelta::TextDelta("answer".into())]);
    events.extend(formatter.format_deltas(&[
        AiStreamDelta::ThinkingDeltaWithMetadata {
            text: "thought".into(),
            obfuscation: None,
            output_index: Some(1),
            content_index: Some(0),
        },
        AiStreamDelta::ItemDone {
            index: 1,
            item: AiItem::reasoning(Vec::new(), vec!["thought".into()], Some("signature".into())),
        },
    ]));
    let history = completed_history(&events);
    assert_eq!(
        history
            .iter()
            .map(|item| item["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["message", "reasoning"]
    );
    assert_eq!(history[0]["content"][0]["text"], "answer");
    assert_eq!(history[1]["content"][0]["text"], "thought");
    assert_eq!(history[1]["encrypted_content"], "signature");

    let terminal = formatter.format_deltas(&[AiStreamDelta::Done {
        stop_reason: "stop".into(),
    }]);
    assert!(completed_history(&terminal).is_empty());
    let response = event_bodies(&terminal)
        .into_iter()
        .find(|body| body["type"] == "response.completed")
        .unwrap();
    assert_eq!(
        response["response"]["output"],
        serde_json::Value::Array(history)
    );
}

#[test]
fn reverse_native_completion_waits_for_authoritative_message_then_drains_tools() {
    use stravia_runtime_contract::protocol::ir::{AiItem, ToolCall};
    let mut formatter = ResponsesStreamFormatter::new();
    let open = formatter.format_deltas(&[
        AiStreamDelta::TextDeltaWithMetadata {
            text: "answer".into(),
            logprobs: Vec::new(),
            obfuscation: None,
            output_index: Some(0),
            content_index: Some(0),
        },
        AiStreamDelta::ThinkingDeltaWithMetadata {
            text: "thought".into(),
            obfuscation: None,
            output_index: Some(1),
            content_index: Some(0),
        },
        AiStreamDelta::ToolCallStart {
            index: 2,
            id: "call".into(),
            name: "read".into(),
            format: Default::default(),
        },
    ]);
    assert!(
        event_bodies(&open)
            .iter()
            .any(|body| body["type"] == "response.output_text.delta")
    );
    let higher = formatter.format_deltas(&[
        AiStreamDelta::ItemDone {
            index: 1,
            item: AiItem::reasoning(Vec::new(), vec!["thought".into()], Some("signature".into())),
        },
        AiStreamDelta::ToolCallComplete {
            index: 2,
            tool_call: ToolCall {
                id: "call".into(),
                name: "read".into(),
                arguments: "{}".into(),
                format: Default::default(),
            },
        },
    ]);
    assert!(completed_history(&higher).is_empty());
    assert!(
        !event_bodies(&higher)
            .iter()
            .any(|body| body["type"] == "response.function_call_arguments.done")
    );
    let lower = formatter.format_deltas(&[AiStreamDelta::ItemDone {
        index: 0,
        item: AiItem::output_text("answer"),
    }]);
    let history = completed_history(&lower);
    assert_eq!(history.len(), 3);
    assert_eq!(history[0]["type"], "message");
    assert_eq!(history[1]["encrypted_content"], "signature");
    assert_eq!(history[2]["arguments"], "{}");
    let bodies = event_bodies(&lower);
    let arguments_done = bodies
        .iter()
        .position(|body| body["type"] == "response.function_call_arguments.done")
        .unwrap();
    let tool_done = bodies
        .iter()
        .position(|body| {
            body["type"] == "response.output_item.done" && body["item"]["type"] == "function_call"
        })
        .unwrap();
    assert!(arguments_done < tool_done);
    let tail = formatter.format_deltas(&[AiStreamDelta::Done {
        stop_reason: "stop".into(),
    }]);
    assert!(completed_history(&tail).is_empty());
    let terminal = event_bodies(&tail)
        .into_iter()
        .find(|body| body["type"] == "response.completed")
        .unwrap();
    assert_eq!(
        terminal["response"]["output"],
        serde_json::Value::Array(history)
    );
}

#[test]
fn sparse_native_indices_wait_for_late_lower_items_and_terminal_gaps() {
    use stravia_runtime_contract::protocol::ir::AiItem;
    let mut formatter = ResponsesStreamFormatter::new();
    let high = formatter.format_deltas(&[AiStreamDelta::ItemDone {
        index: 3,
        item: AiItem::reasoning(Vec::new(), Vec::new(), Some("protected".into())),
    }]);
    assert!(completed_history(&high).is_empty());
    let low = formatter.format_deltas(&[AiStreamDelta::ItemDone {
        index: 0,
        item: AiItem::output_text(""),
    }]);
    let mut history = completed_history(&low);
    assert_eq!(history.len(), 1);
    let tail = formatter.format_deltas(&[AiStreamDelta::ResponseTerminal {
        status: "incomplete".into(),
        incomplete_details: Some(serde_json::json!({"reason":"max_output_tokens"})),
    }]);
    history.extend(completed_history(&tail));
    let terminal = event_bodies(&tail)
        .into_iter()
        .find(|body| body["type"] == "response.incomplete")
        .unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(
        terminal["response"]["output"],
        serde_json::Value::Array(history)
    );
}

#[test]
fn failed_terminal_drains_partial_items_in_canonical_order_once() {
    use stravia_runtime_contract::protocol::ir::AiItem;
    let mut formatter = ResponsesStreamFormatter::new();
    let open = formatter.format_deltas(&[
        AiStreamDelta::TextDeltaWithMetadata {
            text: "partial".into(),
            logprobs: Vec::new(),
            obfuscation: None,
            output_index: Some(0),
            content_index: Some(0),
        },
        AiStreamDelta::ItemDone {
            index: 1,
            item: AiItem::reasoning(Vec::new(), Vec::new(), Some("signature".into())),
        },
        AiStreamDelta::ToolCallStart {
            index: 2,
            id: "call".into(),
            name: "read".into(),
            format: Default::default(),
        },
        AiStreamDelta::ToolCallDelta {
            index: 2,
            arguments: "{\"path\":".into(),
        },
    ]);
    assert!(completed_history(&open).is_empty());
    let tail = formatter.format_deltas(&[AiStreamDelta::StreamError {
        error: AiError::new(AiErrorKind::StreamMidError, "failed"),
    }]);
    let history = completed_history(&tail);
    let terminal = event_bodies(&tail)
        .into_iter()
        .find(|body| body["type"] == "response.failed")
        .unwrap();
    assert_eq!(history.len(), 3);
    assert_eq!(history[0]["status"], "incomplete");
    assert_eq!(history[2]["status"], "incomplete");
    assert_eq!(
        terminal["response"]["output"],
        serde_json::Value::Array(history)
    );
    assert!(completed_history(&formatter.format_done()).is_empty());
}

#[test]
fn chat_reasoning_presence_metadata_does_not_create_or_leak_responses_items() {
    use stravia_runtime_contract::protocol::ir::vendor_ext::CHAT_REASONING_FIELD_META;

    for value in [serde_json::json!(""), serde_json::Value::Null] {
        let mut formatter = ResponsesStreamFormatter::new();
        let events = formatter.format_deltas(&[
            AiStreamDelta::ResponseMetadata {
                metadata: serde_json::json!({
                    "temperature": 0.4,
                    "metadata": {"trace": "kept"},
                    CHAT_REASONING_FIELD_META: value.clone()
                }),
            },
            AiStreamDelta::ResponseMetadata {
                metadata: serde_json::json!({CHAT_REASONING_FIELD_META: value}),
            },
            AiStreamDelta::TextDelta("answer".into()),
            AiStreamDelta::Done {
                stop_reason: "stop".into(),
            },
        ]);
        let bodies = events
            .iter()
            .map(|event| serde_json::from_str::<serde_json::Value>(&event.data).unwrap())
            .collect::<Vec<_>>();
        for body in &bodies {
            if let Some(response) = body.get("response") {
                assert!(response.get(CHAT_REASONING_FIELD_META).is_none());
                assert_eq!(response["temperature"], 0.4);
                assert_eq!(response["metadata"], serde_json::json!({"trace": "kept"}));
            }
        }
        let completed = bodies
            .iter()
            .find(|body| body["type"] == "response.completed")
            .unwrap();
        let output = completed["response"]["output"].as_array().unwrap();
        assert_eq!(output.len(), 1);
        assert_eq!(output[0]["type"], "message");
        assert_eq!(output[0]["content"][0]["text"], "answer");
        assert!(
            !bodies
                .iter()
                .any(|body| body["item"]["type"] == "reasoning")
        );
    }
}

#[test]
fn anthropic_live_text_thinking_text_tool_preserves_responses_chronology() {
    use crate::codec::anthropic::messages::stream::AnthropicStreamParser;

    let native = [
        serde_json::json!({"type":"message_start","message":{"id":"msg_chronology","model":"claude-model","usage":{"input_tokens":7,"output_tokens":0}}}),
        serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Planning before thought."}}),
        serde_json::json!({"type":"content_block_stop","index":0}),
        serde_json::json!({"type":"content_block_start","index":1,"content_block":{"type":"thinking","thinking":"","signature":""}}),
        serde_json::json!({"type":"content_block_delta","index":1,"delta":{"type":"thinking_delta","thinking":"Compare the available paths."}}),
        serde_json::json!({"type":"content_block_delta","index":1,"delta":{"type":"signature_delta","signature":"native-anthropic-signature"}}),
        serde_json::json!({"type":"content_block_stop","index":1}),
        serde_json::json!({"type":"content_block_start","index":2,"content_block":{"type":"text","text":""}}),
        serde_json::json!({"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"The selected path follows thought."}}),
        serde_json::json!({"type":"content_block_stop","index":2}),
        serde_json::json!({"type":"content_block_start","index":3,"content_block":{"type":"tool_use","id":"toolu_read","name":"read","input":{}}}),
        serde_json::json!({"type":"content_block_delta","index":3,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"Cargo.toml\"}"}}),
        serde_json::json!({"type":"content_block_stop","index":3}),
        serde_json::json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":11}}),
        serde_json::json!({"type":"message_stop"}),
    ];
    let blocks = native
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect::<Vec<_>>();
    for chunks in [vec![blocks.concat()], blocks] {
        let mut parser = AnthropicStreamParser::new();
        let mut formatter = ResponsesStreamFormatter::new();
        let mut bodies = Vec::new();
        for chunk in chunks {
            let deltas = parser.parse_chunk(&chunk).expect("native Anthropic SSE");
            bodies.extend(
                formatter
                    .format_deltas(&deltas)
                    .iter()
                    .map(|event| serde_json::from_str::<serde_json::Value>(&event.data).unwrap()),
            );
        }
        let added = bodies
            .iter()
            .filter(|event| event["type"] == "response.output_item.added")
            .map(|event| {
                (
                    event["output_index"].as_u64().unwrap(),
                    event["item"]["type"].as_str().unwrap(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            added,
            vec![
                (0, "message"),
                (1, "reasoning"),
                (2, "message"),
                (3, "function_call")
            ]
        );
        let readable = bodies
            .iter()
            .filter(|event| {
                matches!(
                    event["type"].as_str(),
                    Some("response.output_text.delta" | "response.reasoning_text.delta")
                )
            })
            .map(|event| {
                (
                    event["output_index"].as_u64().unwrap(),
                    event["delta"].as_str().unwrap(),
                )
            })
            .filter(|(_, text)| !text.is_empty())
            .collect::<Vec<_>>();
        assert_eq!(
            readable,
            vec![
                (0, "Planning before thought."),
                (1, "Compare the available paths."),
                (2, "The selected path follows thought.")
            ]
        );
        let completed = bodies
            .iter()
            .find(|event| event["type"] == "response.completed")
            .expect("terminal response");
        let output = completed["response"]["output"].as_array().unwrap();
        let native_history = bodies
            .iter()
            .filter(|event| event["type"] == "response.output_item.done")
            .map(|event| event["item"].clone())
            .collect::<Vec<_>>();
        assert_eq!(
            native_history, *output,
            "item-done replay must preserve canonical history"
        );
        assert_eq!(
            output
                .iter()
                .map(|item| item["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["message", "reasoning", "message", "function_call"]
        );
        assert_eq!(output[0]["content"][0]["text"], "Planning before thought.");
        assert_eq!(
            output[1]["content"][0]["text"],
            "Compare the available paths."
        );
        assert!(output[1].get("encrypted_content").is_none());
        assert_eq!(
            output[2]["content"][0]["text"],
            "The selected path follows thought."
        );
        assert_eq!(output[3]["call_id"], "toolu_read");
        assert_eq!(output[3]["name"], "read");
        assert_eq!(output[3]["arguments"], "{\"path\":\"Cargo.toml\"}");
    }
}

#[test]
fn stream_formatter_classifies_failures_without_leaking_diagnostics() {
    use stravia_runtime_contract::protocol::ir::{AiError, AiErrorKind};

    let sensitive_diagnostic = "transport to wss://internal.example reset with secret=token";
    for (error, expected_code) in [
        (
            AiError::new(AiErrorKind::ServerError, sensitive_diagnostic),
            "server_error",
        ),
        (
            AiError::new(AiErrorKind::StreamMidError, sensitive_diagnostic).with_raw(
                serde_json::json!({
                    "error": {
                        "type": "invalid_request_error",
                        "code": "invalid_request",
                        "message": sensitive_diagnostic,
                        "param": null
                    }
                }),
            ),
            "invalid_request",
        ),
        (
            AiError::new(AiErrorKind::AuthenticationError, sensitive_diagnostic),
            "authentication_error",
        ),
        (
            AiError::new(AiErrorKind::QuotaExceeded, sensitive_diagnostic).with_raw(
                serde_json::json!({
                    "error": {
                        "type": "rate_limit_error",
                        "code": "insufficient_quota",
                        "message": sensitive_diagnostic,
                        "param": null
                    }
                }),
            ),
            "quota_exceeded",
        ),
        (
            AiError::new(AiErrorKind::StreamMidError, sensitive_diagnostic).with_raw(
                serde_json::json!({
                    "error": {
                        "type": "rate_limit_error",
                        "code": "insufficient_quota",
                        "message": sensitive_diagnostic,
                        "param": null
                    }
                }),
            ),
            "quota_exceeded",
        ),
    ] {
        let mut formatter = ResponsesStreamFormatter::new();
        let mut events = formatter.format_deltas(&[
            AiStreamDelta::MessageStart {
                id: "resp-failed".into(),
                model: "model".into(),
            },
            AiStreamDelta::StreamError { error },
        ]);
        events.extend(formatter.format_done());

        assert!(
            !events.iter().any(|event| matches!(
                event.event.as_deref(),
                Some("error" | "response.completed")
            ))
        );
        let bodies = event_bodies(&events);
        let failed = bodies
            .iter()
            .find(|body| body["type"] == "response.failed")
            .expect("failed terminal");
        assert_eq!(failed["type"], "response.failed");
        assert_eq!(failed["response"]["status"], "failed");
        assert_eq!(failed["response"]["error"]["type"], expected_code);
        assert_eq!(failed["response"]["error"]["code"], expected_code);
        assert!(
            events
                .iter()
                .all(|event| !event.data.contains(sensitive_diagnostic))
        );
    }
}

#[test]
fn stream_formatter_exposes_protocol_failure_without_untrusted_details() {
    let error = stravia_runtime_contract::protocol::ir::AiError::new(
        stravia_runtime_contract::protocol::ir::AiErrorKind::Unknown,
        "private diagnostic",
    )
    .with_status(502)
    .with_raw(serde_json::json!({"code":"STRAVIA_STREAM_PARSE_ERROR"}));
    let mut formatter = ResponsesStreamFormatter::new();
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp-protocol".into(),
            model: "model".into(),
        },
        AiStreamDelta::StreamError { error },
    ]);
    let bodies = event_bodies(&events);
    let failed = bodies
        .iter()
        .find(|body| body["type"] == "response.failed")
        .unwrap();
    assert_eq!(
        failed["response"]["error"]["code"],
        "invalid_upstream_response"
    );
    assert_eq!(failed["response"]["error"]["retryable"], false);
    assert!(!failed.to_string().contains("private diagnostic"));
}

#[test]
fn stream_formatter_preserves_platform_redaction_error_codes_and_non_retryable() {
    use stravia_runtime_contract::protocol::ir::{AiError, AiErrorKind};
    use stravia_runtime_contract::redaction::{
        PLATFORM_REDACTION_ERROR_MARKER, platform_redaction_stream_error_raw,
    };

    for (kind, status, code) in [
        (AiErrorKind::InvalidRequest, 422, "redaction_invalid_text"),
        (
            AiErrorKind::InvalidRequest,
            422,
            "redaction_ambiguous_tool_result",
        ),
        (AiErrorKind::ServerError, 500, "redaction_engine_failed"),
        (AiErrorKind::ServerError, 500, "reversible_redaction_failed"),
        (
            AiErrorKind::ServiceUnavailable,
            503,
            "redaction_storage_unavailable",
        ),
    ] {
        let mut formatter = ResponsesStreamFormatter::new();
        let error = AiError::new(kind, "Reversible redaction storage failed")
            .with_status(status)
            .with_raw(platform_redaction_stream_error_raw(
                code,
                "Reversible redaction storage failed",
            ));
        let mut events = formatter.format_deltas(&[
            AiStreamDelta::MessageStart {
                id: "resp-redaction-failed".into(),
                model: "model".into(),
            },
            AiStreamDelta::StreamError { error },
        ]);
        events.extend(formatter.format_done());
        assert!(
            events
                .iter()
                .all(|event| !event.data.contains(PLATFORM_REDACTION_ERROR_MARKER))
        );
        let bodies = event_bodies(&events);
        let failed = bodies
            .iter()
            .find(|body| body["type"] == "response.failed")
            .expect("failed terminal");
        assert_eq!(failed["response"]["error"]["code"], code);
        assert_eq!(failed["response"]["error"]["type"], code);
        assert_eq!(failed["response"]["error"]["retryable"], false);
        assert_eq!(
            failed["response"]["error"]["message"],
            "Reversible redaction storage failed"
        );
    }

    // Untrusted upstream errors without the platform marker cannot spoof redaction_* codes,
    // even when native compaction passthrough is active.
    let spoofed = AiError::new(AiErrorKind::ServiceUnavailable, "forged upstream error")
        .with_status(503)
        .with_raw(serde_json::json!({
            "error": {
                "code": "redaction_storage_unavailable",
                "type": "redaction_storage_unavailable",
                "message": "forged upstream error",
                "retryable": false,
            }
        }));
    for compaction_requested in [false, true] {
        let mut formatter = ResponsesStreamFormatter::new();
        formatter.compaction_requested = compaction_requested;
        let mut events = formatter.format_deltas(&[
            AiStreamDelta::MessageStart {
                id: "resp-redaction-spoof".into(),
                model: "model".into(),
            },
            AiStreamDelta::StreamError {
                error: spoofed.clone(),
            },
        ]);
        events.extend(formatter.format_done());
        assert!(
            events
                .iter()
                .all(|event| !event.data.contains(PLATFORM_REDACTION_ERROR_MARKER))
        );
        let bodies = event_bodies(&events);
        let failed = bodies
            .iter()
            .find(|body| body["type"] == "response.failed")
            .expect("failed terminal");
        assert_eq!(failed["response"]["error"]["code"], "server_error");
        assert!(failed["response"]["error"].get("retryable").is_none());
    }

    // Legitimate upstream compaction errors still pass through without leaking the marker.
    let mut compaction_formatter = ResponsesStreamFormatter::new();
    compaction_formatter.compaction_requested = true;
    let legitimate_compaction = AiError::new(AiErrorKind::InvalidRequest, "Request rejected")
        .with_status(400)
        .with_raw(serde_json::json!({
            "error": {
                PLATFORM_REDACTION_ERROR_MARKER: true,
                "code": "cyber_policy",
                "type": "invalid_request",
                "message": "Request rejected",
            }
        }));
    let events = compaction_formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp-compaction-policy".into(),
            model: "model".into(),
        },
        AiStreamDelta::StreamError {
            error: legitimate_compaction,
        },
    ]);
    assert!(
        events
            .iter()
            .all(|event| !event.data.contains(PLATFORM_REDACTION_ERROR_MARKER))
    );
    let bodies = event_bodies(&events);
    let failed = bodies
        .iter()
        .find(|body| body["type"] == "response.failed")
        .expect("failed terminal");
    assert_eq!(failed["response"]["error"]["code"], "cyber_policy");
}

#[test]
fn failed_terminal_preserves_content_and_known_or_unknown_usage() {
    use stravia_runtime_contract::protocol::ir::{AiError, AiErrorKind};

    for usage in [None, Some((0, 0)), Some((10, 1))] {
        let mut formatter = ResponsesStreamFormatter::new();
        let mut deltas = vec![
            AiStreamDelta::MessageStart {
                id: "resp-failed".into(),
                model: "model".into(),
            },
            AiStreamDelta::TextDelta("answer".into()),
            AiStreamDelta::ThinkingDelta("thought".into()),
        ];
        if let Some((prompt_tokens, completion_tokens)) = usage {
            deltas.push(AiStreamDelta::Usage(Usage {
                prompt_tokens: 99,
                completion_tokens: 99,
                total_tokens: 198,
                required_components_known: true,
                cache_read_tokens: Some(0),
                reasoning_tokens: Some(0),
                ..Usage::default()
            }));
            deltas.push(AiStreamDelta::Usage(Usage {
                prompt_tokens,
                completion_tokens,
                total_tokens: prompt_tokens + completion_tokens,
                required_components_known: true,
                ..Usage::default()
            }));
            deltas.push(AiStreamDelta::Usage(Usage::default()));
        }
        deltas.push(AiStreamDelta::StreamError {
            error: AiError::new(AiErrorKind::StreamMidError, "private diagnostic"),
        });
        let mut events = formatter.format_deltas(&deltas);
        events.extend(formatter.format_done());
        assert!(
            !events.iter().any(|event| matches!(
                event.event.as_deref(),
                Some("error" | "response.completed")
            ))
        );
        let bodies = event_bodies(&events);
        let failed = bodies
            .iter()
            .find(|body| body["type"] == "response.failed")
            .expect("failed terminal");
        let output = failed["response"]["output"].as_array().unwrap();
        assert!(
            output
                .iter()
                .any(|item| item["type"] == "message" && item["content"][0]["text"] == "answer")
        );
        assert!(
            output
                .iter()
                .any(|item| item["type"] == "reasoning" && item["content"][0]["text"] == "thought")
        );
        if let Some((input, output)) = usage {
            assert_eq!(failed["response"]["usage"]["input_tokens"], input);
            assert_eq!(failed["response"]["usage"]["output_tokens"], output);
        } else {
            assert!(failed["response"]["usage"].is_null());
        }
        assert!(
            events
                .iter()
                .all(|event| !event.data.contains("private diagnostic"))
        );
        let mut parser = super::super::parser::ResponsesStreamParser::new();
        let mut decoded_usage = None;
        let mut saw_failure = false;
        'consume: for event in &events {
            let chunk = format!(
                "event: {}\ndata: {}\n\n",
                event.event.as_deref().unwrap_or("message"),
                event.data,
            );
            for delta in parser.parse_chunk(&chunk).expect("valid failed response") {
                match delta {
                    AiStreamDelta::Usage(usage) => {
                        decoded_usage = Some((usage.prompt_tokens, usage.completion_tokens));
                    }
                    AiStreamDelta::StreamError { .. } => {
                        saw_failure = true;
                        break 'consume;
                    }
                    _ => {}
                }
            }
        }
        assert!(saw_failure);
        assert_eq!(decoded_usage, usage);
    }
}

#[test]
fn response_profile_uses_effective_request_and_provider_confirmed_values() {
    let mut request =
        stravia_runtime_contract::protocol::ir::AiRequest::new("logical-model", Vec::new());
    request.instructions = Some("Be concise.".into());
    request.generation.temperature = Some(0.2);
    request.parameters.store = Some(false);
    request.parameters.metadata = Some([("tenant".into(), "acme".into())].into());
    request.parameters.end_user_id = Some("safe-user".into());
    let mut formatter = ResponsesStreamFormatter::new();
    formatter.set_response_profile_from_request(&request, Some("resp_parent"));
    let events = formatter.format_deltas(&[
        AiStreamDelta::ResponseMetadata {
            metadata: serde_json::json!({"temperature": 0.7}),
        },
        AiStreamDelta::MessageStart {
            id: "resp_gateway".into(),
            model: "logical-model".into(),
        },
    ]);
    let created: serde_json::Value =
        serde_json::from_str(&events[0].data).expect("response.created JSON");
    let response = &created["response"];

    assert_eq!(response["previous_response_id"], "resp_parent");
    assert_eq!(response["instructions"], "Be concise.");
    assert_eq!(response["temperature"], 0.7);
    assert_eq!(response["store"], false);
    assert_eq!(response["metadata"]["tenant"], "acme");
    assert_eq!(response["safety_identifier"], "safe-user");
}

#[test]
fn stream_events_have_matching_names_and_strict_sequence_numbers() {
    let mut formatter = ResponsesStreamFormatter::new();
    let mut events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp_gateway".into(),
            model: "logical-model".into(),
        },
        AiStreamDelta::TextDelta("hello".into()),
        AiStreamDelta::Done {
            stop_reason: "stop".into(),
        },
    ]);
    events.extend(formatter.format_done());

    let json_events = &events[..events.len() - 1];
    for (sequence, event) in json_events.iter().enumerate() {
        let body: serde_json::Value = serde_json::from_str(&event.data).expect("stream event JSON");
        assert_eq!(event.event.as_deref(), body["type"].as_str());
        assert_eq!(body["sequence_number"], sequence as u64);
    }
    assert_eq!(events.last().expect("DONE").data, "[DONE]");
}
#[test]
fn terminal_usage_preserves_unknown_optional_counts_and_explicit_zero() {
    #[derive(serde::Deserialize)]
    #[allow(dead_code)]
    struct TypedCompleted {
        response: TypedResponse,
    }
    #[derive(serde::Deserialize)]
    #[allow(dead_code)]
    struct TypedResponse {
        usage: Option<TypedUsage>,
    }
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
                "input_tokens": 12, "output_tokens": 8, "total_tokens": 20,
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
                "input_tokens": 12, "output_tokens": 8, "total_tokens": 20,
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
                "input_tokens": 12, "output_tokens": 8, "total_tokens": 20,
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
                "input_tokens": 12, "output_tokens": 8, "total_tokens": 20,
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
                "input_tokens": 12, "output_tokens": 8, "total_tokens": 20,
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
                "input_tokens": 12, "output_tokens": 8, "total_tokens": 20,
                "input_tokens_details": {"cached_tokens": 4, "cache_write_tokens": 5},
                "output_tokens_details": {"reasoning_tokens": 2}
            }),
        ),
    ] {
        let mut formatter = ResponsesStreamFormatter::new();
        let events = formatter.format_deltas(&[
            AiStreamDelta::MessageStart {
                id: "resp-optional-usage".into(),
                model: "logical-model".into(),
            },
            AiStreamDelta::Usage(Usage {
                prompt_tokens: 12,
                completion_tokens: 8,
                total_tokens: 20,
                cache_read_tokens: cached,
                cache_creation_tokens: cache_write,
                reasoning_tokens: reasoning,
                required_components_known: known,
                ..Usage::default()
            }),
            AiStreamDelta::Done {
                stop_reason: "stop".into(),
            },
        ]);
        let completed = events
            .iter()
            .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
            .find(|body| body["type"] == "response.completed")
            .expect("usage terminal");
        assert_eq!(completed["response"]["usage"], expected);
        serde_json::from_value::<TypedCompleted>(completed)
            .unwrap_or_else(|error| panic!("typed completed event must deserialize: {error}"));
    }
}

#[test]
fn terminal_usage_distinguishes_known_zero_counts_from_missing_usage() {
    let mut known = ResponsesStreamFormatter::new();
    let events = known.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp-known".into(),
            model: "logical-model".into(),
        },
        AiStreamDelta::Usage(Usage {
            reasoning_tokens: Some(7),
            cache_read_tokens: Some(3),
            cache_creation_tokens: Some(5),
            required_components_known: true,
            ..Usage::default()
        }),
        AiStreamDelta::Done {
            stop_reason: "stop".into(),
        },
    ]);
    let completed = events
        .iter()
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        .find(|body| body["type"] == "response.completed")
        .expect("known usage terminal");
    assert_eq!(completed["response"]["usage"]["input_tokens"], 0);
    assert_eq!(completed["response"]["usage"]["output_tokens"], 0);
    assert_eq!(completed["response"]["usage"]["total_tokens"], 0);
    assert_eq!(
        completed["response"]["usage"]["input_tokens_details"],
        serde_json::json!({"cached_tokens": 3, "cache_write_tokens": 5})
    );
    assert_eq!(
        completed["response"]["usage"]["output_tokens_details"]["reasoning_tokens"],
        7
    );

    let mut missing = ResponsesStreamFormatter::new();
    let events = missing.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp-missing".into(),
            model: "logical-model".into(),
        },
        AiStreamDelta::Done {
            stop_reason: "stop".into(),
        },
    ]);
    let completed = events
        .iter()
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        .find(|body| body["type"] == "response.completed")
        .expect("missing usage terminal");
    assert!(completed["response"]["usage"].is_null());
}
#[test]
fn refusal_stream_emits_refusal_events_and_content() {
    let mut formatter = ResponsesStreamFormatter::new();
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp-refusal".into(),
            model: "logical-model".into(),
        },
        AiStreamDelta::RefusalDelta("cannot comply".into()),
        AiStreamDelta::Done {
            stop_reason: "stop".into(),
        },
    ]);
    let bodies = events
        .iter()
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        .collect::<Vec<_>>();

    assert!(bodies.iter().any(|body| {
        body["type"] == "response.refusal.delta" && body["delta"] == "cannot comply"
    }));
    let completed = bodies
        .iter()
        .find(|body| body["type"] == "response.completed")
        .expect("completed response");
    assert_eq!(
        completed["response"]["output"][0]["content"][0],
        serde_json::json!({"type": "refusal", "refusal": "cannot comply"})
    );
    assert!(
        !bodies
            .iter()
            .any(|body| body["type"] == "response.output_text.delta")
    );
}

#[test]
fn tool_only_stream_does_not_emit_an_empty_message_item() {
    let mut formatter = ResponsesStreamFormatter::new();
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp-tool".into(),
            model: "logical-model".into(),
        },
        AiStreamDelta::ToolCallStart {
            index: 0,
            id: "call_1".into(),
            name: "lookup".into(),
            format: Default::default(),
        },
        AiStreamDelta::ToolCallDelta {
            index: 0,
            arguments: "{}".into(),
        },
        AiStreamDelta::Done {
            stop_reason: "tool_calls".into(),
        },
    ]);
    let bodies = events
        .iter()
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        .collect::<Vec<_>>();
    assert!(!bodies.iter().any(|body| {
        body["item"]["type"] == "message"
            && body["item"]["content"]
                .as_array()
                .is_some_and(Vec::is_empty)
    }));
    let added = bodies
        .iter()
        .find(|body| {
            body["type"] == "response.output_item.added" && body["item"]["type"] == "function_call"
        })
        .expect("function call added");
    assert_eq!(added["output_index"], 0);
}

#[test]
fn empty_name_tool_call_starts_on_same_index_merge() {
    let mut formatter = ResponsesStreamFormatter::new();
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp-merge".into(),
            model: "logical-model".into(),
        },
        AiStreamDelta::ToolCallStart {
            index: 0,
            id: "call_00_read".into(),
            name: "read".into(),
            format: Default::default(),
        },
        AiStreamDelta::ToolCallStart {
            index: 0,
            id: String::new(),
            name: String::new(),
            format: Default::default(),
        },
        AiStreamDelta::ToolCallDelta {
            index: 0,
            arguments: r#"{"path":"."}"#.into(),
        },
        AiStreamDelta::Done {
            stop_reason: "tool_calls".into(),
        },
    ]);
    let bodies = events
        .iter()
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        .collect::<Vec<_>>();
    let added: Vec<_> = bodies
        .iter()
        .filter(|body| {
            body["type"] == "response.output_item.added" && body["item"]["type"] == "function_call"
        })
        .collect();
    assert_eq!(added.len(), 1, "same index must stay one function_call");
    assert_eq!(added[0]["item"]["call_id"], "call_00_read");
    assert_eq!(added[0]["item"]["name"], "read");

    let done = bodies
        .iter()
        .find(|body| {
            body["type"] == "response.output_item.done" && body["item"]["type"] == "function_call"
        })
        .expect("function call done");
    assert_eq!(done["item"]["name"], "read");
    assert_eq!(done["item"]["arguments"], r#"{"path":"."}"#);
    assert_eq!(done["item"]["call_id"], "call_00_read");
}

#[test]
fn streamed_tool_outputs_omit_unsupported_and_preserve_supported_parts() {
    use stravia_runtime_contract::protocol::ir::{
        AiItem, ContentBlock, MessageContent, Role, ToolResultContentKind,
    };
    let content_blocks = |call_id: &str, content| AiItem {
        role: Role::Tool,
        content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
            tool_use_id: call_id.into(),
            content,
            content_kind: Some(ToolResultContentKind::ContentBlocks),
            is_error: None,
            cache_control: None,
        }]),
        tool_calls: None,
        tool_call_id: Some(call_id.into()),
        meta: None,
    };
    let mut formatter = ResponsesStreamFormatter::new();
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp-output".into(),
            model: "model".into(),
        },
        AiStreamDelta::ItemDone {
            index: 0,
            item: stravia_runtime_contract::protocol::ir::AiItem::function_call_output(
                "business",
                serde_json::json!({"rows": 2}),
            ),
        },
        AiStreamDelta::ItemDone {
            index: 1,
            item: content_blocks(
                "kept",
                serde_json::json!([
                    {"type": "input_audio", "data": "aGk="},
                    {"type": "input_text", "text": "kept"}
                ]),
            ),
        },
        AiStreamDelta::ItemDone {
            index: 2,
            item: content_blocks(
                "dropped",
                serde_json::json!([{"type": "input_audio", "data": "aGk="}]),
            ),
        },
        AiStreamDelta::Done {
            stop_reason: "stop".into(),
        },
    ]);
    let history = completed_history(&events);
    assert_eq!(history.len(), 2);
    assert_eq!(history[0]["call_id"], "business");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(history[0]["output"].as_str().unwrap()).unwrap(),
        serde_json::json!({"rows": 2})
    );
    assert_eq!(history[1]["call_id"], "kept");
    assert_eq!(
        history[1]["output"],
        serde_json::json!([
            {"type": "input_text", "text": "kept"}
        ])
    );
    let bodies = event_bodies(&events);
    assert!(
        !bodies
            .iter()
            .any(|body| body["item"]["call_id"] == "dropped")
    );
    let terminal = bodies
        .iter()
        .find(|body| body["type"] == "response.completed")
        .unwrap();
    assert_eq!(terminal["response"]["output"].as_array().unwrap().len(), 2);
}

#[test]
fn mixed_item_done_preserves_all_native_portions_on_distinct_indices() {
    use stravia_runtime_contract::protocol::ir::{AiItem, ToolCall};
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
    item.tool_calls = Some(vec![
        ToolCall {
            id: "first".into(),
            name: "lookup".into(),
            arguments: "{}".into(),
            format: Default::default(),
        },
        ToolCall {
            id: "second".into(),
            name: "read".into(),
            arguments: "{}".into(),
            format: Default::default(),
        },
    ]);
    let mut formatter = ResponsesStreamFormatter::new();
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp-mixed-native".into(),
            model: "model".into(),
        },
        AiStreamDelta::ItemDone { index: 0, item },
        AiStreamDelta::Done {
            stop_reason: "stop".into(),
        },
    ]);
    let history = completed_history(&events);
    assert_eq!(history.len(), 4);
    assert_eq!(history[0]["type"], "reasoning");
    assert_eq!(history[0]["content"][0]["text"], "thought");
    assert_eq!(history[1]["content"][0]["text"], "answer");
    assert_eq!(history[2]["call_id"], "first");
    assert_eq!(history[3]["call_id"], "second");
    let bodies = event_bodies(&events);
    let done: Vec<_> = bodies
        .iter()
        .filter(|body| body["type"] == "response.output_item.done")
        .collect();
    for (index, body) in done.iter().enumerate() {
        assert_eq!(body["output_index"], index);
        assert!(
            !done[..index]
                .iter()
                .any(|previous| previous["item"]["id"] == body["item"]["id"])
        );
    }
    let terminal = bodies
        .iter()
        .find(|body| body["type"] == "response.completed")
        .unwrap();
    assert_eq!(terminal["response"]["output"].as_array().unwrap(), &history);
}

#[test]
fn function_call_item_done_preserves_incomplete_status() {
    let mut formatter = ResponsesStreamFormatter::new();
    let completed = stravia_runtime_contract::protocol::ir::AiItem::function_call(
        stravia_runtime_contract::protocol::ir::ToolCall {
            id: "call_1".into(),
            name: "lookup".into(),
            arguments: "{}".into(),
            format: Default::default(),
        },
    )
    .with_graph_metadata(
        Some("fc_provider".into()),
        Some(AiItemStatus::Incomplete),
        stravia_runtime_contract::protocol::ir::AiItemProvenance::Provider,
        stravia_runtime_contract::protocol::ir::AiItemAudience::Client,
    );
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp-tool-status".into(),
            model: "logical-model".into(),
        },
        AiStreamDelta::ToolCallStart {
            index: 0,
            id: "call_1".into(),
            name: "lookup".into(),
            format: Default::default(),
        },
        AiStreamDelta::ItemDone {
            index: 0,
            item: completed,
        },
        AiStreamDelta::ResponseTerminal {
            status: "incomplete".into(),
            incomplete_details: Some(serde_json::json!({"reason": "max_output_tokens"})),
        },
    ]);

    let done = events
        .iter()
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        .find(|event| {
            event["type"] == "response.output_item.done" && event["item"]["type"] == "function_call"
        })
        .expect("function call done");
    assert_eq!(done["item"]["status"], "incomplete");
    let terminal = events
        .iter()
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        .find(|event| event["type"] == "response.incomplete")
        .expect("terminal response");
    assert_eq!(terminal["response"]["output"][0]["status"], "incomplete");
}

fn event_bodies(events: &[SseEvent]) -> Vec<serde_json::Value> {
    events
        .iter()
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        .collect()
}

fn function_call_item(
    id: &str,
    name: &str,
    arguments: &str,
) -> stravia_runtime_contract::protocol::ir::AiItem {
    stravia_runtime_contract::protocol::ir::AiItem::function_call(
        stravia_runtime_contract::protocol::ir::ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: arguments.into(),
            format: Default::default(),
        },
    )
}

#[test]
fn function_call_item_done_emits_arguments_done_before_terminal() {
    let mut formatter = ResponsesStreamFormatter::new();
    let live = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp-live-tool".into(),
            model: "logical-model".into(),
        },
        AiStreamDelta::ToolCallStart {
            index: 0,
            id: "call_1".into(),
            name: "read".into(),
            format: Default::default(),
        },
        AiStreamDelta::ToolCallDelta {
            index: 0,
            arguments: r#"{"path":"a"}"#.into(),
        },
        AiStreamDelta::ItemDone {
            index: 0,
            item: function_call_item("call_1", "read", r#"{"path":"a"}"#),
        },
    ]);
    let live_bodies = event_bodies(&live);
    assert!(
        live_bodies.iter().any(|body| {
            body["type"] == "response.function_call_arguments.done"
                && body["arguments"] == r#"{"path":"a"}"#
        }),
        "client tool arguments must complete as soon as ItemDone arrives: {live_bodies:?}"
    );
    assert!(
        live_bodies.iter().any(|body| {
            body["type"] == "response.output_item.done" && body["item"]["type"] == "function_call"
        }),
        "client tool item must close before the terminal response: {live_bodies:?}"
    );
    assert!(
        !live_bodies
            .iter()
            .any(|body| body["type"] == "response.completed"),
        "ItemDone must not wait for the terminal response"
    );

    let terminal = formatter.format_deltas(&[AiStreamDelta::ResponseTerminal {
        status: "completed".into(),
        incomplete_details: None,
    }]);
    let terminal_bodies = event_bodies(&terminal);
    assert_eq!(
        terminal_bodies
            .iter()
            .filter(|body| body["type"] == "response.function_call_arguments.done")
            .count(),
        0,
        "already forwarded function-call done must not be repeated at terminal: {terminal_bodies:?}"
    );
    assert!(
        terminal_bodies
            .iter()
            .any(|body| body["type"] == "response.completed")
    );
}

#[test]
fn multi_function_calls_emit_done_as_each_item_completes() {
    let mut formatter = ResponsesStreamFormatter::new();
    let first = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp-multi-tool".into(),
            model: "logical-model".into(),
        },
        AiStreamDelta::ToolCallStart {
            index: 1,
            id: "call_1".into(),
            name: "read".into(),
            format: Default::default(),
        },
        AiStreamDelta::ToolCallDelta {
            index: 1,
            arguments: r#"{"path":"a"}"#.into(),
        },
        AiStreamDelta::ItemDone {
            index: 1,
            item: function_call_item("call_1", "read", r#"{"path":"a"}"#),
        },
    ]);
    let first_bodies = event_bodies(&first);
    assert!(first_bodies.iter().any(|body| {
        body["type"] == "response.function_call_arguments.done"
            && body["arguments"] == r#"{"path":"a"}"#
    }));
    assert!(
        !first_bodies
            .iter()
            .any(|body| body["type"] == "response.completed")
    );

    let second = formatter.format_deltas(&[
        AiStreamDelta::ToolCallStart {
            index: 2,
            id: "call_2".into(),
            name: "grep".into(),
            format: Default::default(),
        },
        AiStreamDelta::ToolCallDelta {
            index: 2,
            arguments: r#"{"pattern":"x"}"#.into(),
        },
    ]);
    let second_bodies = event_bodies(&second);
    assert!(second_bodies.iter().any(|body| {
        body["type"] == "response.output_item.added"
            && body["item"]["call_id"] == "call_2"
            && body["item"]["name"] == "grep"
    }));
    assert!(
        !second_bodies
            .iter()
            .any(|body| { body["type"] == "response.function_call_arguments.done" }),
        "the first client tool must already have completed before later tools start: {second_bodies:?}"
    );

    let tail = formatter.format_deltas(&[
        AiStreamDelta::ItemDone {
            index: 2,
            item: function_call_item("call_2", "grep", r#"{"pattern":"x"}"#),
        },
        AiStreamDelta::ResponseTerminal {
            status: "completed".into(),
            incomplete_details: None,
        },
    ]);
    let tail_bodies = event_bodies(&tail);
    assert_eq!(
        tail_bodies
            .iter()
            .filter(|body| body["type"] == "response.function_call_arguments.done")
            .count(),
        1,
        "only the still-open client tool should complete in the tail: {tail_bodies:?}"
    );
    assert_eq!(
        tail_bodies
            .iter()
            .find(|body| { body["type"] == "response.function_call_arguments.done" })
            .map(|body| body["arguments"].as_str()),
        Some(Some(r#"{"pattern":"x"}"#))
    );
}

#[test]
fn tool_call_complete_emits_arguments_done_before_terminal() {
    let mut formatter = ResponsesStreamFormatter::new();
    let live = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp-complete-tool".into(),
            model: "logical-model".into(),
        },
        AiStreamDelta::ToolCallStart {
            index: 0,
            id: "call_1".into(),
            name: "eval".into(),
            format: Default::default(),
        },
        AiStreamDelta::ToolCallDelta {
            index: 0,
            arguments: r#"{"language":"py"}"#.into(),
        },
        AiStreamDelta::ToolCallComplete {
            index: 0,
            tool_call: stravia_runtime_contract::protocol::ir::ToolCall {
                id: "call_1".into(),
                name: "eval".into(),
                arguments: r#"{"language":"py"}"#.into(),
                format: Default::default(),
            },
        },
    ]);
    let live_bodies = event_bodies(&live);
    assert!(live_bodies.iter().any(|body| {
        body["type"] == "response.function_call_arguments.done"
            && body["arguments"] == r#"{"language":"py"}"#
    }));
    assert!(
        !live_bodies
            .iter()
            .any(|body| body["type"] == "response.completed")
    );
}

#[test]
fn streams_agent_result_and_drops_deleted_media_result() {
    let mut formatter = ResponsesStreamFormatter::new();
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp-1".into(),
            model: "model-1".into(),
        },
        AiStreamDelta::Unknown {
            raw: r#"{"type":"stravia:agent_result","path":"stravia://turns/aaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#.into(),
        },
        AiStreamDelta::Unknown {
            raw:
                r#"{"type":"stravia:media_result","path":"stravia://turns/bbbbbbbbbbbbbbbbbbbbbbbbbbbb","completion":"complete"}"#
                    .into(),
        },
        AiStreamDelta::Done {
            stop_reason: "stop".into(),
        },
    ]);

    let item_events = events
        .iter()
        .filter_map(|event| {
            let body = serde_json::from_str::<serde_json::Value>(&event.data).ok()?;
            let is_item_event = matches!(
                body["type"].as_str(),
                Some("response.output_item.added" | "response.output_item.done")
            );
            is_item_event.then_some(body)
        })
        .filter(|body| body["item"]["type"] == "stravia:agent_result")
        .collect::<Vec<_>>();
    assert_eq!(item_events.len(), 2);
    assert_eq!(item_events[0]["output_index"], 0);
    assert_eq!(item_events[1]["output_index"], 0);
    assert_eq!(
        item_events[0]["item"]["path"],
        "stravia://turns/aaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    );
    assert_eq!(
        item_events[1]["item"]["path"],
        "stravia://turns/aaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    );
    assert!(
        !events
            .iter()
            .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
            .any(|body| { body["item"]["type"] == "stravia:media_result" })
    );

    let completed = events
        .iter()
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        .find(|body| body["type"] == "response.completed")
        .expect("response.completed event");
    assert!(
        completed["response"]["output"]
            .as_array()
            .expect("response output")
            .iter()
            .any(|item| {
                item["type"] == "stravia:agent_result"
                    && item["path"] == "stravia://turns/aaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            })
    );
    assert!(
        !completed["response"]["output"]
            .as_array()
            .expect("response output")
            .iter()
            .any(|item| item["type"] == "stravia:media_result")
    );
}

#[test]
fn terminal_message_clears_metadata_after_text_rewrite() {
    let mut formatter = ResponsesStreamFormatter::new();
    let mut completed = stravia_runtime_contract::protocol::ir::AiItem::output_text("before");
    completed.meta = Some(
        stravia_runtime_contract::protocol::ir::AiItemMetadata::boxed(serde_json::json!({
            "__open_responses_content": [{
                "type": "output_text",
                "text": "before",
                "annotations": [{"type": "url_citation", "url": "https://example.test"}],
                "logprobs": [{"token": "before", "logprob": -0.1}]
            }]
        })),
    );
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp-1".into(),
            model: "model-1".into(),
        },
        AiStreamDelta::TextDelta("after".into()),
        AiStreamDelta::ItemDone {
            index: 0,
            item: completed,
        },
        AiStreamDelta::Done {
            stop_reason: "stop".into(),
        },
    ]);

    let terminal = events
        .iter()
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        .find(|event| event["type"] == "response.completed")
        .expect("response.completed");
    let content = &terminal["response"]["output"][0]["content"][0];
    assert_eq!(content["text"], "after");
    assert_eq!(content["annotations"], serde_json::json!([]));
    assert_eq!(content["logprobs"], serde_json::json!([]));
}

#[test]
fn private_extension_progress_is_not_exposed() {
    let mut formatter = ResponsesStreamFormatter::new();
    let events = formatter.format_deltas(&[AiStreamDelta::Unknown {
        raw: serde_json::json!({
            "type": "stravia_web_search_activity",
            "call_id": "call_1",
            "phase": "searching",
            "ordinal": 2
        })
        .to_string(),
    }]);

    assert!(events.is_empty());
}

#[test]
fn text_delta_preserves_logprobs_and_obfuscation() {
    let mut formatter = ResponsesStreamFormatter::new();
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp-1".into(),
            model: "model-1".into(),
        },
        AiStreamDelta::TextDeltaWithMetadata {
            text: "hello".into(),
            logprobs: vec![serde_json::json!({
                "token": "hello",
                "logprob": -0.1,
                "bytes": [104, 101, 108, 108, 111],
                "top_logprobs": []
            })],
            obfuscation: Some("pad".into()),
            output_index: None,
            content_index: None,
        },
    ]);

    let delta = events
        .iter()
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        .find(|event| event["type"] == "response.output_text.delta")
        .expect("output text delta");
    assert_eq!(delta["logprobs"][0]["token"], "hello");
    assert_eq!(delta["obfuscation"], "pad");
}

#[test]
fn reasoning_summary_and_content_stream_as_distinct_events() {
    let mut formatter = ResponsesStreamFormatter::new();
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp-1".into(),
            model: "model-1".into(),
        },
        AiStreamDelta::ReasoningSummaryDelta {
            text: "summary".into(),
            obfuscation: Some("summary-pad".into()),
            output_index: None,
            content_index: None,
        },
        AiStreamDelta::ThinkingDeltaWithMetadata {
            text: "full reasoning".into(),
            obfuscation: Some("content-pad".into()),
            output_index: None,
            content_index: None,
        },
        AiStreamDelta::Done {
            stop_reason: "stop".into(),
        },
    ]);
    let bodies = events
        .iter()
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        .collect::<Vec<_>>();

    let summary_delta = bodies
        .iter()
        .find(|event| event["type"] == "response.reasoning_summary_text.delta")
        .expect("summary delta");
    assert_eq!(summary_delta["obfuscation"], "summary-pad");
    let content_delta = bodies
        .iter()
        .find(|event| event["type"] == "response.reasoning_text.delta")
        .expect("reasoning content delta");
    assert_eq!(content_delta["obfuscation"], "content-pad");
    let content_done = bodies
        .iter()
        .find(|event| event["type"] == "response.reasoning_text.done")
        .expect("reasoning content done");
    assert_eq!(content_done["text"], "full reasoning");
    let terminal = bodies
        .iter()
        .find(|event| event["type"] == "response.completed")
        .expect("response completed");
    let reasoning = &terminal["response"]["output"][0];
    assert_eq!(reasoning["summary"][0]["text"], "summary");
    assert_eq!(reasoning["content"][0]["text"], "full reasoning");
}

#[test]
fn closes_each_reasoning_summary_part_before_starting_the_next() {
    let mut formatter = ResponsesStreamFormatter::new();
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp_summary_parts".into(),
            model: "model".into(),
        },
        AiStreamDelta::ReasoningSummaryDelta {
            text: "first".into(),
            obfuscation: None,
            output_index: Some(0),
            content_index: Some(0),
        },
        AiStreamDelta::ReasoningSummaryDelta {
            text: "second".into(),
            obfuscation: None,
            output_index: Some(0),
            content_index: Some(1),
        },
        AiStreamDelta::Done {
            stop_reason: "stop".into(),
        },
    ]);
    let bodies = events
        .iter()
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        .collect::<Vec<_>>();
    let lifecycle = bodies
        .iter()
        .filter_map(|event| {
            let event_type = event["type"].as_str()?;
            event_type
                .starts_with("response.reasoning_summary_")
                .then(|| format!("{event_type}:{}", event["summary_index"]))
        })
        .collect::<Vec<_>>();

    assert_eq!(
        lifecycle,
        [
            "response.reasoning_summary_part.added:0",
            "response.reasoning_summary_text.delta:0",
            "response.reasoning_summary_text.done:0",
            "response.reasoning_summary_part.done:0",
            "response.reasoning_summary_part.added:1",
            "response.reasoning_summary_text.delta:1",
            "response.reasoning_summary_text.done:1",
            "response.reasoning_summary_part.done:1",
        ]
    );
    let terminal = bodies
        .iter()
        .find(|event| event["type"] == "response.completed")
        .expect("response completed");
    assert_eq!(
        terminal["response"]["output"][0]["summary"],
        serde_json::json!([
            {"type": "summary_text", "text": "first"},
            {"type": "summary_text", "text": "second"}
        ])
    );
}

#[test]
fn summary_part_boundaries_do_not_wait_for_lower_output_items() {
    let mut formatter = ResponsesStreamFormatter::new();
    let first = formatter.format_deltas(&[AiStreamDelta::ReasoningSummaryDelta {
        text: "first".into(),
        obfuscation: None,
        output_index: Some(3),
        content_index: Some(0),
    }]);
    assert!(
        event_bodies(&first)
            .iter()
            .any(|body| body["type"] == "response.reasoning_summary_text.delta")
    );
    let next = formatter.format_deltas(&[AiStreamDelta::ReasoningSummaryDelta {
        text: "second".into(),
        obfuscation: None,
        output_index: Some(3),
        content_index: Some(1),
    }]);
    let bodies = event_bodies(&next);
    assert_eq!(
        bodies
            .iter()
            .map(|body| body["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "response.reasoning_summary_text.done",
            "response.reasoning_summary_part.done",
            "response.reasoning_summary_part.added",
            "response.reasoning_summary_text.delta",
        ]
    );
    assert_eq!(bodies[0]["text"], "first");
    assert_eq!(bodies[2]["summary_index"], 1);
    let closed = formatter.format_deltas(&[AiStreamDelta::ItemDone {
        index: 3,
        item: stravia_runtime_contract::protocol::ir::AiItem::reasoning(
            vec!["first".into(), "second".into()],
            Vec::new(),
            Some("signature".into()),
        ),
    }]);
    assert!(completed_history(&closed).is_empty());
    let tail = formatter.format_deltas(&[AiStreamDelta::Done {
        stop_reason: "stop".into(),
    }]);
    assert_eq!(completed_history(&tail).len(), 1);
    assert!(!event_bodies(&tail).iter().any(|body| {
        body["type"] == "response.reasoning_summary_text.done"
            || body["type"] == "response.reasoning_summary_part.done"
    }));
}

#[test]
fn generic_thinking_signature_never_becomes_responses_ciphertext() {
    let mut formatter = ResponsesStreamFormatter::new();
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp-signed-thinking".into(),
            model: "model".into(),
        },
        AiStreamDelta::ThinkingDelta("Inspect the fixture.".into()),
        AiStreamDelta::ThinkingSignature("ClaudeSig".into()),
        AiStreamDelta::Done {
            stop_reason: "stop".into(),
        },
    ]);
    let bodies = event_bodies(&events);
    let item_done = bodies
        .iter()
        .find(|body| body["type"] == "response.output_item.done")
        .expect("reasoning item done");
    assert_eq!(item_done["item"]["type"], "reasoning");
    assert_eq!(
        item_done["item"]["content"][0]["text"],
        "Inspect the fixture."
    );
    assert!(item_done["item"].get("encrypted_content").is_none());
    let terminal = bodies
        .iter()
        .find(|body| body["type"] == "response.completed")
        .expect("response completed");
    assert_eq!(
        terminal["response"]["output"][0]["content"][0]["text"],
        "Inspect the fixture."
    );
    assert!(
        terminal["response"]["output"][0]
            .get("encrypted_content")
            .is_none()
    );
}

#[test]
fn completed_item_forwards_encrypted_only_reasoning() {
    let mut formatter = ResponsesStreamFormatter::new();
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp-1".into(),
            model: "model-1".into(),
        },
        AiStreamDelta::ItemDone {
            index: 0,
            item: stravia_runtime_contract::protocol::ir::AiItem::reasoning(
                Vec::new(),
                Vec::new(),
                Some("opaque".into()),
            ),
        },
        AiStreamDelta::Done {
            stop_reason: "stop".into(),
        },
    ]);
    let bodies = event_bodies(&events);
    let item_done = bodies
        .iter()
        .find(|event| event["type"] == "response.output_item.done")
        .expect("reasoning item done");
    assert_eq!(item_done["item"]["encrypted_content"], "opaque");
    let terminal = bodies
        .iter()
        .find(|event| event["type"] == "response.completed")
        .expect("response completed");

    assert_eq!(
        terminal["response"]["output"][0]["encrypted_content"],
        "opaque"
    );
}

#[test]
fn typed_reasoning_completion_seals_the_open_unindexed_reasoning_item() {
    // Anthropic and Gemini stream Thinking without output indices. When the engine finishes
    // such a block with a typed Reasoning that carries `encrypted_content`, the ciphertext must land
    // on the reasoning item already streaming, not open a second item at the same output index.
    use stravia_runtime_contract::protocol::ir::{AiItem, ToolCall};

    let mut formatter = ResponsesStreamFormatter::new();
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp-unindexed".into(),
            model: "model".into(),
        },
        AiStreamDelta::ThinkingDelta("preview".into()),
        AiStreamDelta::ItemDone {
            index: 0,
            item: AiItem::reasoning(Vec::new(), Vec::new(), Some("token".into())),
        },
        AiStreamDelta::ToolCallStart {
            index: 1,
            id: "call_1".into(),
            name: "read".into(),
            format: Default::default(),
        },
        AiStreamDelta::ToolCallComplete {
            index: 1,
            tool_call: ToolCall {
                id: "call_1".into(),
                name: "read".into(),
                arguments: "{}".into(),
                format: Default::default(),
            },
        },
        AiStreamDelta::Done {
            stop_reason: "tool_calls".into(),
        },
    ]);
    let bodies = event_bodies(&events);

    let added = bodies
        .iter()
        .filter(|body| body["type"] == "response.output_item.added")
        .map(|body| body["output_index"].as_u64())
        .collect::<Vec<_>>();
    assert_eq!(added, [Some(0), Some(1)], "{bodies:?}");
    let reasoning_done = completed_history(&events)
        .into_iter()
        .filter(|item| item["type"] == "reasoning")
        .collect::<Vec<_>>();
    assert_eq!(reasoning_done.len(), 1, "{bodies:?}");
    assert_eq!(reasoning_done[0]["content"][0]["text"], "preview");
    assert_eq!(reasoning_done[0]["encrypted_content"], "token");
    let terminal = bodies
        .iter()
        .find(|body| body["type"] == "response.completed")
        .expect("response completed");
    assert_eq!(terminal["response"]["output"][0], reasoning_done[0]);
}

#[test]
fn marker_only_reasoning_opens_its_own_item_for_the_typed_completion() {
    // Redacted thinking has no readable preview: the empty delta opens the item that the
    // typed completion then seals with the token, followed by an unrelated tool call.
    use stravia_runtime_contract::protocol::ir::{AiItem, ToolCall};

    let mut formatter = ResponsesStreamFormatter::new();
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp-marker-only".into(),
            model: "model".into(),
        },
        AiStreamDelta::ThinkingDelta(String::new()),
        AiStreamDelta::ItemDone {
            index: 0,
            item: AiItem::reasoning(Vec::new(), Vec::new(), Some("token".into())),
        },
        AiStreamDelta::ToolCallStart {
            index: 1,
            id: "call_1".into(),
            name: "read".into(),
            format: Default::default(),
        },
        AiStreamDelta::ToolCallComplete {
            index: 1,
            tool_call: ToolCall {
                id: "call_1".into(),
                name: "read".into(),
                arguments: "{}".into(),
                format: Default::default(),
            },
        },
        AiStreamDelta::Done {
            stop_reason: "tool_calls".into(),
        },
    ]);
    let bodies = event_bodies(&events);

    let added = bodies
        .iter()
        .filter(|body| body["type"] == "response.output_item.added")
        .map(|body| body["output_index"].as_u64())
        .collect::<Vec<_>>();
    assert_eq!(added, [Some(0), Some(1)], "{bodies:?}");
    let history = completed_history(&events);
    assert_eq!(history[0]["type"], "reasoning");
    assert_eq!(history[0]["encrypted_content"], "token");
    assert!(history[0].get("content").is_none(), "{history:?}");
    assert_eq!(history[1]["type"], "function_call");
}
#[test]
fn preserves_multiple_message_output_indices() {
    let mut formatter = ResponsesStreamFormatter::new();
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp-1".into(),
            model: "model-1".into(),
        },
        AiStreamDelta::TextDeltaWithMetadata {
            text: "first".into(),
            logprobs: Vec::new(),
            obfuscation: None,
            output_index: Some(0),
            content_index: Some(0),
        },
        AiStreamDelta::RefusalDeltaWithIndex {
            text: "second".into(),
            output_index: 1,
            content_index: 0,
        },
        AiStreamDelta::Done {
            stop_reason: "stop".into(),
        },
    ]);
    let bodies = events
        .iter()
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        .collect::<Vec<_>>();
    let semantic_deltas = bodies
        .iter()
        .filter(|event| {
            matches!(
                event["type"].as_str(),
                Some("response.output_text.delta" | "response.refusal.delta")
            )
        })
        .map(|event| {
            (
                event["output_index"].as_u64().expect("output index"),
                event["delta"].as_str().expect("text"),
            )
        })
        .collect::<Vec<_>>();

    assert_eq!(semantic_deltas, [(0, "first"), (1, "second")]);
    let terminal = bodies
        .iter()
        .find(|event| event["type"] == "response.completed")
        .expect("response completed");
    assert_eq!(
        terminal["response"]["output"][0]["content"][0]["text"],
        "first"
    );
    assert_eq!(
        terminal["response"]["output"][1]["content"][0]["refusal"],
        "second"
    );
}
#[test]
fn preserves_multiple_reasoning_output_indices() {
    let mut formatter = ResponsesStreamFormatter::new();
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp_reasoning".into(),
            model: "model".into(),
        },
        AiStreamDelta::ReasoningSummaryDelta {
            text: "first".into(),
            obfuscation: None,
            output_index: Some(0),
            content_index: Some(0),
        },
        AiStreamDelta::ReasoningSummaryDelta {
            text: "second".into(),
            obfuscation: None,
            output_index: Some(1),
            content_index: Some(0),
        },
        AiStreamDelta::Done {
            stop_reason: "stop".into(),
        },
    ]);
    let terminal = events
        .iter()
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        .find(|event| event["type"] == "response.completed")
        .expect("response completed");
    assert_eq!(
        terminal["response"]["output"][0]["summary"][0]["text"],
        "first"
    );
    assert_eq!(
        terminal["response"]["output"][1]["summary"][0]["text"],
        "second"
    );
}

#[test]
fn item_done_creates_empty_messages_and_preserves_item_status() {
    let mut formatter = ResponsesStreamFormatter::new();
    let completed = stravia_runtime_contract::protocol::ir::AiItem::output_text("")
        .with_graph_metadata(
            Some("msg_completed".into()),
            Some(stravia_runtime_contract::protocol::ir::AiItemStatus::Completed),
            stravia_runtime_contract::protocol::ir::AiItemProvenance::Provider,
            stravia_runtime_contract::protocol::ir::AiItemAudience::Client,
        );
    let incomplete = stravia_runtime_contract::protocol::ir::AiItem::output_text("partial")
        .with_graph_metadata(
            Some("msg_incomplete".into()),
            Some(stravia_runtime_contract::protocol::ir::AiItemStatus::Incomplete),
            stravia_runtime_contract::protocol::ir::AiItemProvenance::Provider,
            stravia_runtime_contract::protocol::ir::AiItemAudience::Client,
        );
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp_messages".into(),
            model: "model".into(),
        },
        AiStreamDelta::ItemDone {
            index: 0,
            item: completed,
        },
        AiStreamDelta::TextDeltaWithMetadata {
            text: "partial".into(),
            logprobs: Vec::new(),
            obfuscation: None,
            output_index: Some(1),
            content_index: Some(0),
        },
        AiStreamDelta::ItemDone {
            index: 1,
            item: incomplete,
        },
        AiStreamDelta::ResponseTerminal {
            status: "incomplete".into(),
            incomplete_details: Some(serde_json::json!({"reason": "max_output_tokens"})),
        },
    ]);
    let terminal = events
        .iter()
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        .find(|event| event["type"] == "response.incomplete")
        .expect("response incomplete");
    assert_eq!(terminal["response"]["output"][0]["status"], "completed");
    assert_eq!(
        terminal["response"]["output"][0]["content"],
        serde_json::json!([])
    );
    assert_eq!(terminal["response"]["output"][1]["status"], "incomplete");
    assert_eq!(
        terminal["response"]["output"][1]["content"][0]["text"],
        "partial"
    );
}

#[test]
fn annotation_stays_on_its_unchanged_indexed_message() {
    let mut formatter = ResponsesStreamFormatter::new();
    let mut completed = stravia_runtime_contract::protocol::ir::AiItem {
        role: stravia_runtime_contract::protocol::ir::Role::Assistant,
        content: MessageContent::Blocks(vec![
            ContentBlock::Text {
                text: String::new().into(),
                cache_control: None,
            },
            ContentBlock::Text {
                text: String::new().into(),
                cache_control: None,
            },
            ContentBlock::Text {
                text: "answer".to_owned().into(),
                cache_control: None,
            },
        ]),
        tool_calls: None,
        tool_call_id: None,
        meta: None,
    };
    completed.meta = Some(
        stravia_runtime_contract::protocol::ir::AiItemMetadata::boxed(serde_json::json!({
            "__open_responses_content": [
                {"type": "output_text", "text": "", "annotations": [], "logprobs": []},
                {"type": "output_text", "text": "", "annotations": [], "logprobs": []},
                {
                    "type": "output_text",
                    "text": "answer",
                    "annotations": [{"type": "url_citation", "url": "https://example.test"}],
                    "logprobs": []
                }
            ]
        })),
    );
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp_annotation".into(),
            model: "model".into(),
        },
        AiStreamDelta::TextDeltaWithMetadata {
            text: "answer".into(),
            logprobs: Vec::new(),
            obfuscation: None,
            output_index: Some(3),
            content_index: Some(2),
        },
        AiStreamDelta::Unknown {
            raw: serde_json::json!({
                "__open_responses_event": {
                    "type": "response.output_text.annotation.added",
                    "sequence_number": 4,
                    "item_id": "provider-message",
                    "output_index": 3,
                    "content_index": 2,
                    "annotation_index": 0,
                    "annotation": {
                        "type": "url_citation",
                        "url": "https://example.test",
                        "title": "source",
                        "start_index": 0,
                        "end_index": 6
                    }
                }
            })
            .to_string(),
        },
        AiStreamDelta::ItemDone {
            index: 3,
            item: completed,
        },
    ]);
    let annotation = events
        .iter()
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        .find(|event| event["type"] == "response.output_text.annotation.added")
        .expect("annotation event");
    assert_eq!(annotation["output_index"], 3);
    assert_eq!(annotation["content_index"], 2);
    let part_added = events
        .iter()
        .position(|event| event.event.as_deref() == Some("response.content_part.added"))
        .expect("content part added");
    let annotation_added = events
        .iter()
        .position(|event| event.event.as_deref() == Some("response.output_text.annotation.added"))
        .expect("annotation added");
    assert!(part_added < annotation_added);
    assert_eq!(formatter.indexed_messages.len(), 1);
    assert_eq!(formatter.message_output_index, None);
}

#[test]
fn rewritten_text_drops_stale_annotation_events() {
    let mut formatter = ResponsesStreamFormatter::new();
    let mut completed = stravia_runtime_contract::protocol::ir::AiItem::output_text("before");
    completed.meta = Some(
        stravia_runtime_contract::protocol::ir::AiItemMetadata::boxed(serde_json::json!({
            "__open_responses_content": [{
                "type": "output_text",
                "text": "before",
                "annotations": [{"type": "url_citation", "url": "https://example.test"}],
                "logprobs": []
            }]
        })),
    );
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp_rewritten".into(),
            model: "model".into(),
        },
        AiStreamDelta::TextDeltaWithMetadata {
            text: "after".into(),
            logprobs: Vec::new(),
            obfuscation: None,
            output_index: Some(0),
            content_index: Some(0),
        },
        AiStreamDelta::Unknown {
            raw: serde_json::json!({
                "__open_responses_event": {
                    "type": "response.output_text.annotation.added",
                    "item_id": "provider-message",
                    "output_index": 0,
                    "content_index": 0,
                    "annotation_index": 0,
                    "annotation": {
                        "type": "url_citation",
                        "url": "https://example.test"
                    }
                }
            })
            .to_string(),
        },
        AiStreamDelta::ItemDone {
            index: 0,
            item: completed,
        },
        AiStreamDelta::Done {
            stop_reason: "stop".into(),
        },
    ]);

    assert!(
        events.iter().all(|event| {
            event.event.as_deref() != Some("response.output_text.annotation.added")
        })
    );
    let terminal = events
        .iter()
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        .find(|event| event["type"] == "response.completed")
        .expect("terminal response");
    assert_eq!(
        terminal["response"]["output"][0]["content"][0]["annotations"],
        serde_json::json!([])
    );
}
#[test]
fn item_done_does_not_restore_semantic_text_removed_by_a_hook() {
    let mut formatter = ResponsesStreamFormatter::new();
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp_redacted".into(),
            model: "model".into(),
        },
        AiStreamDelta::ItemDone {
            index: 0,
            item: stravia_runtime_contract::protocol::ir::AiItem::output_text("provider secret"),
        },
        AiStreamDelta::Done {
            stop_reason: "stop".into(),
        },
    ]);
    let terminal = events
        .iter()
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        .find(|event| event["type"] == "response.completed")
        .expect("terminal response");

    assert_eq!(
        terminal["response"]["output"][0]["content"],
        serde_json::json!([])
    );
}

#[test]
fn function_output_item_done_emits_lifecycle_and_terminal_item() {
    let mut formatter = ResponsesStreamFormatter::new();
    let function_output = stravia_runtime_contract::protocol::ir::AiItem {
        role: stravia_runtime_contract::protocol::ir::Role::Tool,
        content: MessageContent::Blocks(vec![ContentBlock::Text {
            text: "tool output".to_owned().into(),
            cache_control: None,
        }]),
        tool_calls: None,
        tool_call_id: Some("call_1".into()),
        meta: None,
    }
    .with_graph_metadata(
        Some("fco_provider".into()),
        Some(AiItemStatus::Completed),
        stravia_runtime_contract::protocol::ir::AiItemProvenance::Provider,
        stravia_runtime_contract::protocol::ir::AiItemAudience::Client,
    );
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp_function_output".into(),
            model: "model".into(),
        },
        AiStreamDelta::ItemDone {
            index: 2,
            item: function_output,
        },
        AiStreamDelta::Done {
            stop_reason: "stop".into(),
        },
    ]);
    let bodies = events
        .iter()
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        .collect::<Vec<_>>();

    let added = bodies
        .iter()
        .find(|event| {
            event["type"] == "response.output_item.added"
                && event["item"]["type"] == "function_call_output"
        })
        .expect("function output added");
    let done = bodies
        .iter()
        .find(|event| {
            event["type"] == "response.output_item.done"
                && event["item"]["type"] == "function_call_output"
        })
        .expect("function output done");
    assert_eq!(added["output_index"], 2);
    assert_eq!(done["output_index"], added["output_index"]);
    assert_eq!(done["item"]["id"], added["item"]["id"]);
    assert_eq!(done["item"]["call_id"], added["item"]["call_id"]);
    assert_eq!(done["item"]["output"][0]["type"], "input_text");

    let item_id = added["item"]["id"].as_str().expect("function output ID");
    assert_eq!(
        crate::codec::open_responses::formatter::response_id_from_gateway_item_id(item_id),
        Some("resp_function_output".into())
    );

    let terminal = bodies
        .iter()
        .find(|event| event["type"] == "response.completed")
        .expect("terminal response");
    let terminal_item = terminal["response"]["output"]
        .as_array()
        .expect("terminal output")
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .expect("terminal function output");
    assert_eq!(terminal_item["id"], added["item"]["id"]);
    assert_eq!(terminal_item["call_id"], added["item"]["call_id"]);
    assert_eq!(terminal_item["call_id"], "call_1");
}

#[test]
fn reasoning_item_seals_before_a_later_function_call_completes() {
    // Regression: a reasoning item used to stay open until the terminal flush,
    // so in-stream function_call dones reached clients first. Clients that
    // persist output items in done-arrival order (e.g. omp) then replayed a
    // reordered history that broke generation-chain prefix discovery.
    let mut formatter = ResponsesStreamFormatter::new();
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp-reasoning-tool".into(),
            model: "model".into(),
        },
        AiStreamDelta::ThinkingDelta("chain".into()),
        AiStreamDelta::ToolCallStart {
            index: 0,
            id: "call_1".into(),
            name: "read".into(),
            format: Default::default(),
        },
        AiStreamDelta::ToolCallDelta {
            index: 0,
            arguments: r#"{"path":"a"}"#.into(),
        },
        AiStreamDelta::ToolCallComplete {
            index: 0,
            tool_call: stravia_runtime_contract::protocol::ir::ToolCall {
                id: "call_1".into(),
                name: "read".into(),
                arguments: r#"{"path":"a"}"#.into(),
                format: Default::default(),
            },
        },
        AiStreamDelta::Done {
            stop_reason: "tool_calls".into(),
        },
    ]);
    let bodies = event_bodies(&events);

    let added_order = bodies
        .iter()
        .filter(|body| body["type"] == "response.output_item.added")
        .map(|body| body["output_index"].as_u64())
        .collect::<Vec<_>>();
    assert_eq!(added_order, [Some(0), Some(1)]);

    let done_order = bodies
        .iter()
        .filter(|body| body["type"] == "response.output_item.done")
        .map(|body| body["output_index"].as_u64())
        .collect::<Vec<_>>();
    assert_eq!(
        done_order,
        [Some(0), Some(1)],
        "reasoning must seal before the function call completes: {bodies:?}"
    );

    let reasoning_done = bodies
        .iter()
        .find(|body| {
            body["type"] == "response.output_item.done" && body["item"]["type"] == "reasoning"
        })
        .expect("reasoning done");
    assert_eq!(reasoning_done["item"]["content"][0]["text"], "chain");

    let terminal = bodies
        .iter()
        .find(|body| body["type"] == "response.completed")
        .expect("response completed");
    let output_types = terminal["response"]["output"]
        .as_array()
        .expect("terminal output")
        .iter()
        .map(|item| item["type"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(output_types, [Some("reasoning"), Some("function_call")]);
}

#[test]
fn indexed_reasoning_item_done_seals_before_tool_completion() {
    use stravia_runtime_contract::protocol::ir::{AiItem, ToolCall};

    let mut formatter = ResponsesStreamFormatter::new();
    let open = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp-indexed-reasoning-tool".into(),
            model: "model".into(),
        },
        AiStreamDelta::ThinkingDeltaWithMetadata {
            text: "Inspect the fixture.".into(),
            obfuscation: None,
            output_index: Some(0),
            content_index: Some(0),
        },
        AiStreamDelta::ToolCallStart {
            index: 1,
            id: "call_1".into(),
            name: "read".into(),
            format: Default::default(),
        },
        AiStreamDelta::ToolCallDelta {
            index: 1,
            arguments: r#"{"path":"fixture.txt"}"#.into(),
        },
    ]);
    assert!(
        event_bodies(&open)
            .iter()
            .all(|event| event["type"] != "response.output_item.done"),
        "工具开始不代表思考签名已经完整，不能提前封口"
    );

    let completed = AiItem::reasoning(
        Vec::new(),
        vec!["Inspect the fixture.".into()],
        Some("late-signature".into()),
    );
    let closed = formatter.format_deltas(&[
        AiStreamDelta::ItemDone {
            index: 0,
            item: completed.clone(),
        },
        AiStreamDelta::ToolCallComplete {
            index: 1,
            tool_call: ToolCall {
                id: "call_1".into(),
                name: "read".into(),
                arguments: r#"{"path":"fixture.txt"}"#.into(),
                format: Default::default(),
            },
        },
    ]);
    let bodies = event_bodies(&closed);
    let completed_items = bodies
        .iter()
        .filter(|event| event["type"] == "response.output_item.done")
        .collect::<Vec<_>>();
    assert_eq!(
        completed_items
            .iter()
            .map(|event| event["output_index"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [0, 1],
        "权威思考项必须在工具完成前交付，不依赖整轮终态"
    );
    assert_eq!(
        completed_items[0]["item"]["encrypted_content"],
        "late-signature"
    );
    assert_eq!(
        completed_items[0]["item"]["content"][0]["text"],
        "Inspect the fixture."
    );

    let terminal = formatter.format_deltas(&[
        AiStreamDelta::ItemDone {
            index: 0,
            item: completed,
        },
        AiStreamDelta::Done {
            stop_reason: "tool_calls".into(),
        },
    ]);
    let terminal = event_bodies(&terminal);
    assert!(
        terminal
            .iter()
            .all(|event| event["type"] != "response.output_item.done"),
        "重复 ItemDone 与终帧不能再次交付已关闭项"
    );
    let output = &terminal
        .iter()
        .find(|event| event["type"] == "response.completed")
        .unwrap()["response"]["output"];
    assert_eq!(
        output,
        &serde_json::Value::Array(
            completed_items
                .iter()
                .map(|event| event["item"].clone())
                .collect()
        ),
        "终态快照必须保留已交付项及相同顺序"
    );
}

#[test]
fn thinking_resuming_after_a_function_call_opens_a_new_reasoning_item() {
    let mut formatter = ResponsesStreamFormatter::new();
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp-reasoning-resume".into(),
            model: "model".into(),
        },
        AiStreamDelta::ThinkingDelta("first".into()),
        AiStreamDelta::ToolCallStart {
            index: 0,
            id: "call_1".into(),
            name: "read".into(),
            format: Default::default(),
        },
        AiStreamDelta::ToolCallComplete {
            index: 0,
            tool_call: stravia_runtime_contract::protocol::ir::ToolCall {
                id: "call_1".into(),
                name: "read".into(),
                arguments: "{}".into(),
                format: Default::default(),
            },
        },
        AiStreamDelta::ThinkingDelta("second".into()),
        AiStreamDelta::Done {
            stop_reason: "tool_calls".into(),
        },
    ]);
    let bodies = event_bodies(&events);

    let reasoning_items = bodies
        .iter()
        .filter(|body| {
            body["type"] == "response.output_item.added" && body["item"]["type"] == "reasoning"
        })
        .map(|body| body["output_index"].as_u64())
        .collect::<Vec<_>>();
    assert_eq!(
        reasoning_items,
        [Some(0), Some(2)],
        "resumed thinking must open a fresh reasoning item, not append to the sealed one: {bodies:?}"
    );

    let done_order = bodies
        .iter()
        .filter(|body| body["type"] == "response.output_item.done")
        .map(|body| body["output_index"].as_u64())
        .collect::<Vec<_>>();
    assert_eq!(done_order, [Some(0), Some(1), Some(2)]);

    let terminal = bodies
        .iter()
        .find(|body| body["type"] == "response.completed")
        .expect("response completed");
    let output = terminal["response"]["output"].as_array().expect("output");
    let reasoning_texts = output
        .iter()
        .filter(|item| item["type"] == "reasoning")
        .map(|item| item["content"][0]["text"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(reasoning_texts, [Some("first"), Some("second")]);
}

#[test]
fn hidden_round_trailing_reasoning_marker_seals_open_item_without_clobbering_prior_round() {
    use stravia_runtime_contract::protocol::ir::AiItem;

    // Reproduces a hidden platform tool round followed by a second model turn whose trailing
    // signature-only reasoning block has the same per-turn output_index (1) as an already-sealed
    // reasoning item from the first model turn.
    let mut formatter = ResponsesStreamFormatter::new();
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp-hidden".into(),
            model: "model".into(),
        },
        // Round 1: previewed reasoning (0), trailing redacted reasoning (1), platform marker (2)
        AiStreamDelta::ThinkingDelta("round1 preview".into()),
        AiStreamDelta::ItemDone {
            index: 0,
            item: AiItem::reasoning(Vec::new(), Vec::new(), Some("<!--sh:round1a-->".into())),
        },
        AiStreamDelta::ThinkingDelta(String::new()),
        AiStreamDelta::ItemDone {
            index: 1,
            item: AiItem::reasoning(Vec::new(), Vec::new(), Some("<!--sh:round1b-->".into())),
        },
        AiStreamDelta::ThinkingDelta("<!--sh:platform-->".into()),
        // Round 2: assistant text (3), trailing redacted reasoning at per-turn index 1 -> slot 4
        AiStreamDelta::TextDelta("Here is your image.".into()),
        AiStreamDelta::ThinkingDelta(String::new()),
        AiStreamDelta::ItemDone {
            index: 1,
            item: AiItem::reasoning(Vec::new(), Vec::new(), Some("<!--sh:round2-->".into())),
        },
        AiStreamDelta::Done {
            stop_reason: "stop".into(),
        },
    ]);

    let bodies = event_bodies(&events);
    let terminal = bodies
        .iter()
        .find(|body| body["type"] == "response.completed")
        .expect("response completed");
    let output = terminal["response"]["output"]
        .as_array()
        .expect("terminal output");
    assert_eq!(output.len(), 5, "{output:?}");
    assert_eq!(output[0]["type"], "reasoning");
    assert_eq!(output[0]["encrypted_content"], "<!--sh:round1a-->");
    assert_eq!(output[1]["type"], "reasoning");
    assert_eq!(
        output[1]["encrypted_content"], "<!--sh:round1b-->",
        "prior round's sealed reasoning ciphertext must never be overwritten"
    );
    assert_eq!(output[2]["type"], "reasoning");
    assert_eq!(output[2]["content"][0]["text"], "<!--sh:platform-->");
    assert!(output[2].get("encrypted_content").is_none());
    assert_eq!(output[3]["type"], "message");
    assert_eq!(output[3]["content"][0]["text"], "Here is your image.");
    assert_eq!(output[4]["type"], "reasoning");
    assert_eq!(
        output[4]["encrypted_content"], "<!--sh:round2-->",
        "trailing reasoning marker in round 2 must seal the newly opened item"
    );
    assert_eq!(completed_history(&events), *output);
}

#[test]
fn standalone_reasoning_item_done_allocates_fresh_index_on_prior_round_collision() {
    use stravia_runtime_contract::protocol::ir::AiItem;

    let mut formatter = ResponsesStreamFormatter::new();
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "resp-collision".into(),
            model: "model".into(),
        },
        AiStreamDelta::ItemDone {
            index: 1,
            item: AiItem::reasoning(Vec::new(), Vec::new(), Some("round1".into())),
        },
        AiStreamDelta::ItemDone {
            index: 1,
            item: AiItem::reasoning(Vec::new(), Vec::new(), Some("round2".into())),
        },
        AiStreamDelta::Done {
            stop_reason: "stop".into(),
        },
    ]);

    let terminal = event_bodies(&events)
        .into_iter()
        .find(|body| body["type"] == "response.completed")
        .expect("response completed");
    let output = terminal["response"]["output"]
        .as_array()
        .expect("terminal output");
    assert_eq!(output.len(), 2, "{output:?}");
    assert_eq!(output[0]["encrypted_content"], "round1");
    assert_eq!(output[1]["encrypted_content"], "round2");
    assert_ne!(output[0]["id"], output[1]["id"]);
}
