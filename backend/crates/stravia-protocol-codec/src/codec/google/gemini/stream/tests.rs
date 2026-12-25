use super::*;

// Read public wire fields independently of the codec's one-candidate IR.
#[derive(Default, Debug, PartialEq)]
struct CandidateWireState {
    text: String,
    calls: Vec<Value>,
    finish: Option<String>,
}

fn consume_candidate_wire(body: &Value, states: &mut HashMap<u64, CandidateWireState>) {
    assert!(!body.to_string().contains("__google_native_candidate"));
    for candidate in body["candidates"].as_array().into_iter().flatten() {
        let index = candidate.get("index").and_then(Value::as_u64).unwrap_or(0);
        let state = states.entry(index).or_default();
        for part in candidate["content"]["parts"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if let Some(text) = part["text"].as_str() {
                state.text.push_str(text);
            }
            if let Some(call) = part.get("functionCall") {
                state.calls.push(call.clone());
            }
        }
        if let Some(reason) = candidate["finishReason"].as_str() {
            state.finish = Some(reason.to_owned());
        }
    }
}

fn reversed_candidates() -> Value {
    serde_json::json!({"candidates": [
        {"index": 1, "content": {"role": "model", "parts": [
            {"text": "primary"},
            {"functionCall": {"id": "call_one", "name": "lookup", "args": {"key": "one"}}}
        ]}, "finishReason": "STOP"},
        {"index": 0, "content": {"role": "model", "parts": [
            {"text": "alternate"},
            {"functionCall": {"id": "call_zero", "name": "lookup", "args": {"key": "zero"}}}
        ]}, "finishReason": "MAX_TOKENS"}
    ]})
}

#[test]
fn bound_native_unary_keeps_reversed_candidate_identity() {
    let endpoint = stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
    let pair = crate::transform::ProtocolTransform::global()
        .bind(endpoint, endpoint)
        .unwrap();
    let upstream = reversed_candidates();
    let response = pair.decode_response(upstream.clone()).unwrap();
    let output = pair.encode_response(&response).unwrap();
    assert_eq!(output["candidates"][0]["index"], 1);
    assert_eq!(output["candidates"][1]["index"], 0);
    let mut expected = HashMap::new();
    consume_candidate_wire(&upstream, &mut expected);
    let mut actual = HashMap::new();
    consume_candidate_wire(&output, &mut actual);
    assert_eq!(actual, expected);
    assert_eq!(actual.len(), 2);
}

#[test]
fn bound_native_stream_keeps_reversed_and_late_candidates_separate() {
    let endpoint = stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
    let pair = crate::transform::ProtocolTransform::global()
        .bind(endpoint, endpoint)
        .unwrap();
    for late_alternate in [false, true] {
        let upstream = reversed_candidates();
        let primary = &upstream["candidates"][0];
        let alternate = &upstream["candidates"][1];
        let primary_head = serde_json::json!({"index": 1, "content": {"role": "model", "parts": [{"text": "pri"}]}});
        let primary_tail = serde_json::json!({"index": 1, "content": {"role": "model", "parts": [
            {"text": "mary"}, primary["content"]["parts"][1].clone()
        ]}});
        let alternate_head = serde_json::json!({"index": 0, "content": {"role": "model", "parts": [{"text": "alter"}]}});
        let alternate_tail = serde_json::json!({"index": 0, "content": {"role": "model", "parts": [
            {"text": "nate"}, alternate["content"]["parts"][1].clone()
        ]}});
        let mut chunks = if late_alternate {
            vec![
                serde_json::json!({"candidates": [primary_head]}),
                serde_json::json!({"candidates": [alternate_head]}),
            ]
        } else {
            vec![serde_json::json!({"candidates": [primary_head, alternate_head]})]
        };
        chunks.extend([
            serde_json::json!({"candidates": [alternate_tail, primary_tail]}),
            serde_json::json!({"candidates": [{"index": 0, "finishReason": "MAX_TOKENS"}]}),
            serde_json::json!({"candidates": [{"index": 1, "finishReason": "STOP"}], "usageMetadata": {"promptTokenCount": 2, "candidatesTokenCount": 3}}),
        ]);
        let (mut decoder, mut encoder) = pair.stream().unwrap().into_parts();
        let mut actual = HashMap::new();
        let mut usage_seen = false;
        for (position, chunk) in chunks.iter().enumerate() {
            // Leave the final frame unterminated so decoder.finish also participates.
            let wire = if position + 1 == chunks.len() {
                format!("data: {chunk}")
            } else {
                format!("data: {chunk}\n\n")
            };
            for fragment in wire.as_bytes().chunks(7) {
                let deltas = decoder.decode_chunk(fragment).unwrap();
                for event in encoder.encode_deltas(&deltas).unwrap() {
                    let body: Value = serde_json::from_str(&event.data).unwrap();
                    usage_seen |= body.get("usageMetadata").is_some();
                    consume_candidate_wire(&body, &mut actual);
                }
            }
        }
        let deltas = decoder.finish().unwrap();
        let mut events = encoder.encode_deltas(&deltas).unwrap();
        events.extend(encoder.finish().unwrap());
        for event in events {
            let body: Value = serde_json::from_str(&event.data).unwrap();
            usage_seen |= body.get("usageMetadata").is_some();
            consume_candidate_wire(&body, &mut actual);
        }
        let mut expected = HashMap::new();
        consume_candidate_wire(&upstream, &mut expected);
        assert_eq!(actual, expected);
        assert_eq!(actual.len(), 2);
        assert!(usage_seen);
    }
}

#[test]
fn native_stream_aggregation_keeps_reversed_and_late_candidate_identity() {
    for late_alternate in [false, true] {
        let upstream = reversed_candidates();
        let primary = &upstream["candidates"][0];
        let alternate = &upstream["candidates"][1];
        let primary_head = serde_json::json!({"index": 1, "content": {"role": "model", "parts": [{"text": "pri"}]}});
        let alternate_head = serde_json::json!({"index": 0, "content": {"role": "model", "parts": [{"text": "alter"}]}});
        let mut chunks = if late_alternate {
            vec![
                serde_json::json!({"candidates": [primary_head]}),
                serde_json::json!({"candidates": [alternate_head]}),
            ]
        } else {
            vec![serde_json::json!({"candidates": [primary_head, alternate_head]})]
        };
        chunks.extend([
            serde_json::json!({"candidates": [
                {"index": 0, "content": {"parts": [{"text": "nate"}, alternate["content"]["parts"][1].clone()]}},
                {"index": 1, "content": {"parts": [{"text": "mary"}, primary["content"]["parts"][1].clone()]}}
            ]}),
            serde_json::json!({"candidates": [{"index": 0, "finishReason": "MAX_TOKENS"}]}),
            serde_json::json!({"candidates": [{"index": 1, "finishReason": "STOP"}], "usageMetadata": {"promptTokenCount": 2, "candidatesTokenCount": 3}}),
        ]);
        let mut parser = GoogleStreamParser::new();
        let mut accumulator = crate::accumulator::StreamResponseAccumulator::default();
        for chunk in chunks {
            for delta in parser.parse_chunk(&format!("data: {chunk}\n\n")).unwrap() {
                accumulator.apply_with_identity(&delta);
            }
        }
        for delta in parser.finish().unwrap() {
            accumulator.apply_with_identity(&delta);
        }
        let (response, ordinals) = accumulator.into_ai_response_with_ordinals();
        assert_eq!(response.items.len(), 2);
        assert_eq!(ordinals, [0, 1]);
        assert_eq!(
            response.items[1].function_call_ref().unwrap().id,
            "call_one"
        );
        let output = GoogleResponseFormatter.format_response(&response);
        assert_eq!(output["candidates"][0]["index"], 1);
        assert_eq!(output["candidates"][1]["index"], 0);
        assert_eq!(output["candidates"].as_array().unwrap().len(), 2);
        let mut expected = HashMap::new();
        consume_candidate_wire(&upstream, &mut expected);
        let mut actual = HashMap::new();
        consume_candidate_wire(&output, &mut actual);
        assert_eq!(actual, expected);
        assert_eq!(output["usageMetadata"]["promptTokenCount"], 2);
        assert_eq!(output["usageMetadata"]["candidatesTokenCount"], 3);
        assert_eq!(output["usageMetadata"]["totalTokenCount"], 5);
    }
}

#[test]
fn native_stream_aggregation_preserves_alternate_text_media_text_parts() {
    let image = serde_json::json!({"inlineData": {"mimeType": "image/png", "data": "iVBORw0KGgoAAAANSUhEUgA"}});
    let parts = [
        serde_json::json!({"text": "before"}),
        image,
        serde_json::json!({"text": "after"}),
    ];
    let mut parser = GoogleStreamParser::new();
    let mut accumulator = crate::accumulator::StreamResponseAccumulator::default();
    accumulator.apply_all(&parser.parse_chunk("data: {\"candidates\":[{\"index\":1,\"content\":{\"parts\":[{\"text\":\"primary\"}]}}]}\n\n").unwrap());
    for part in &parts {
        let chunk = serde_json::json!({"candidates": [{"index": 0, "content": {"role": "model", "parts": [part]}}]});
        accumulator.apply_all(&parser.parse_chunk(&format!("data: {chunk}\n\n")).unwrap());
    }
    let chunk = serde_json::json!({"candidates": [{"index": 0, "finishReason": "STOP"}, {"index": 1, "finishReason": "STOP"}]});
    accumulator.apply_all(&parser.parse_chunk(&format!("data: {chunk}\n\n")).unwrap());
    let response = accumulator.into_ai_response();
    assert_eq!(response.items.len(), 1);
    assert_eq!(response.output_text(), "primary");
    let output = GoogleResponseFormatter.format_response(&response);
    assert_eq!(output["candidates"].as_array().unwrap().len(), 2);
    assert_eq!(output["candidates"][1]["index"], 0);
    assert_eq!(
        output["candidates"][1]["content"]["parts"],
        serde_json::json!(parts)
    );
    assert_eq!(output["candidates"][1]["finishReason"], "STOP");
}

#[test]
fn default_candidate_identity_does_not_emit_a_private_frame() {
    let mut parser = GoogleStreamParser::new();
    let deltas = parser.parse_chunk("data: {\"candidates\":[{\"index\":0,\"content\":{\"parts\":[{\"text\":\"first\"},{\"text\":\"\",\"thought\":true}]}}]}\n\n").unwrap();
    assert!(!deltas.iter().any(|delta| matches!(delta, AiStreamDelta::Unknown { raw } if raw.contains("__google_native_candidate_index"))));
    let mut accumulator = crate::accumulator::StreamResponseAccumulator::default();
    accumulator.apply_all(&deltas);
    let response = accumulator.into_ai_response();
    assert_eq!(
        GoogleResponseFormatter.format_response(&response)["candidates"][0]["index"],
        0
    );
}

#[test]
fn bound_cross_protocol_candidates_keep_only_primary_without_private_identity() {
    let pair = crate::transform::ProtocolTransform::global()
        .bind(
            stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24,
            stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
        )
        .unwrap();
    let upstream = reversed_candidates();
    let response = pair.decode_response(upstream.clone()).unwrap();
    let output = pair.encode_response(&response).unwrap();
    let wire = output.to_string();
    assert!(wire.contains("primary"));
    assert!(wire.contains("call_one"));
    assert!(!wire.contains("alternate"));
    assert!(!wire.contains("call_zero"));
    assert!(!wire.contains("__google_native_candidate"));

    let (mut decoder, mut encoder) = pair.stream().unwrap().into_parts();
    let deltas = decoder
        .decode_chunk(format!("data: {upstream}\n\n").as_bytes())
        .unwrap();
    let mut events = encoder.encode_deltas(&deltas).unwrap();
    let deltas = decoder.finish().unwrap();
    events.extend(encoder.encode_deltas(&deltas).unwrap());
    events.extend(encoder.finish().unwrap());
    let wire: String = events.iter().map(|event| event.data.as_str()).collect();
    assert!(wire.contains("primary"));
    assert!(wire.contains("call_one"));
    assert!(!wire.contains("alternate"));
    assert!(!wire.contains("call_zero"));
    assert!(!wire.contains("__google_native_candidate"));
}

#[test]
fn native_candidates_keep_current_first_projection_and_private_alternates() {
    let extra = serde_json::json!({"index": 1, "content": {"role": "model", "parts": [{"text": "alternate"}]}, "finishReason": "STOP", "safetyRatings": []});
    let mut response = GoogleResponseParser
        .parse_response(serde_json::json!({
            "candidates": [{"content": {"parts": [{"text": "first"}]}}, extra.clone()]
        }))
        .unwrap();
    response.items = vec![AiItem::output_text("edited")];
    let native = GoogleResponseFormatter.format_response(&response);
    assert_eq!(
        native["candidates"][0]["content"]["parts"][0]["text"],
        "edited"
    );
    assert_eq!(native["candidates"][1], extra);
    assert!(native.get("__google_native_candidates").is_none());
    response.vendor.egress.remove("__google_native_candidates");
    assert_eq!(
        GoogleResponseFormatter.format_response(&response)["candidates"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn native_stream_candidates_emit_immediately_and_keep_usage_and_first_text() {
    let mut parser = GoogleStreamParser::new();
    let mut formatter = GoogleStreamFormatter::new();
    let deltas = parser.parse_chunk("data: {\"modelVersion\":\"m\",\"candidates\":[{\"index\":0,\"content\":{\"parts\":[{\"text\":\"first\"}]}},{\"index\":1,\"content\":{\"parts\":[{\"text\":\"other\"}]}}],\"usageMetadata\":{\"promptTokenCount\":2,\"candidatesTokenCount\":3}}\n\n").unwrap();
    assert!(
        deltas
            .iter()
            .any(|delta| matches!(delta, AiStreamDelta::TextDelta(text) if text == "first"))
    );
    assert!(
        !deltas
            .iter()
            .any(|delta| matches!(delta, AiStreamDelta::TextDelta(text) if text == "other"))
    );
    assert!(
        deltas.iter().any(
            |delta| matches!(delta, AiStreamDelta::Usage(usage) if usage.completion_tokens == 3)
        )
    );
    let events = formatter.format_deltas(&deltas);
    assert!(
        events.iter().any(
            |event| serde_json::from_str::<Value>(&event.data).unwrap()["candidates"][0]["content"]
                ["parts"][0]["text"]
                == "other"
        )
    );
    let deltas = parser.parse_chunk("data: {\"candidates\":[{\"index\":1,\"content\":{\"parts\":[{\"text\":\" next\"}]},\"finishReason\":\"STOP\"}]}\n\n").unwrap();
    assert!(
        deltas
            .iter()
            .all(|delta| matches!(delta, AiStreamDelta::Unknown { .. }))
    );
    let events = formatter.format_deltas(&deltas);
    assert_eq!(
        serde_json::from_str::<Value>(&events[0].data).unwrap()["candidates"][0]["index"],
        1
    );
}

#[test]
fn native_alternate_candidates_retain_invalidwire_and_upstream_errors() {
    assert!(GoogleStreamParser::new().parse_chunk("data: {\"candidates\":[{\"index\":0},{\"index\":1,\"content\":{\"parts\":[{\"text\":42}]}}]}\n\n").is_err());
    let deltas = GoogleStreamParser::new()
        .parse_chunk("data: {\"error\":{\"message\":\"real upstream failure\"}}\n\n")
        .unwrap();
    assert!(
        matches!(&deltas[0], AiStreamDelta::StreamError { error } if error.message == "real upstream failure")
    );
}

#[test]
fn stream_formatter_distinguishes_absent_usage_from_reported_zero() {
    for (usage, expect_metadata) in [
        (None, false),
        (Some(Usage::default()), false),
        (
            Some(Usage {
                required_components_known: true,
                ..Usage::default()
            }),
            true,
        ),
        (
            Some(Usage {
                prompt_tokens: 10,
                completion_tokens: 7,
                total_tokens: 17,
                required_components_known: true,
                ..Usage::default()
            }),
            true,
        ),
    ] {
        let mut formatter = GoogleStreamFormatter::new();
        if let Some(usage) = &usage {
            assert!(
                formatter
                    .format_deltas(&[AiStreamDelta::Usage(usage.clone())])
                    .is_empty()
            );
        }
        let events = formatter.format_deltas(&[AiStreamDelta::Done {
            stop_reason: "stop".into(),
        }]);
        assert_eq!(events.len(), 1);
        let body: Value = serde_json::from_str(&events[0].data).unwrap();
        assert_eq!(body["candidates"][0]["finishReason"], "STOP");
        if expect_metadata {
            let usage = usage.expect("expected usage");
            assert_eq!(
                body["usageMetadata"]["promptTokenCount"],
                usage.prompt_tokens
            );
            assert_eq!(
                body["usageMetadata"]["candidatesTokenCount"],
                usage.completion_tokens
            );
            assert_eq!(body["usageMetadata"]["totalTokenCount"], usage.total_tokens);
        } else {
            assert!(body.get("usageMetadata").is_none());
        }
    }
}

#[test]
fn stream_formatter_preserves_metadata_usage_without_usage_delta() {
    let mut formatter = GoogleStreamFormatter::new();
    let metadata = serde_json::json!({"__google_response_metadata": {"usageMetadata": {
        "totalTokenCount": 19, "trafficType": "ON_DEMAND"
    }}});
    assert!(
        formatter
            .format_deltas(&[AiStreamDelta::Unknown {
                raw: metadata.to_string()
            }])
            .is_empty()
    );
    let events = formatter.format_deltas(&[AiStreamDelta::Done {
        stop_reason: "stop".into(),
    }]);
    let body: Value = serde_json::from_str(&events[0].data).unwrap();
    assert_eq!(
        body["usageMetadata"],
        metadata["__google_response_metadata"]["usageMetadata"]
    );
}

#[test]
fn stream_formatter_drops_invalid_complete_calls_and_preserves_output() {
    for arguments in [
        "[]",
        "null",
        "42",
        "\"scalar\"",
        "not JSON",
        "{} trailing",
        "",
    ] {
        let mut formatter = GoogleStreamFormatter::new();
        let initial = formatter.format_deltas(&[
            AiStreamDelta::ToolCallStart {
                index: 0,
                id: "bad".into(),
                name: "lookup".into(),
                format: Default::default(),
            },
            AiStreamDelta::ToolCallDelta {
                index: 0,
                arguments: arguments.into(),
            },
        ]);
        assert!(initial.is_empty(), "calls must wait for completion");
        let events = formatter.format_deltas(&[
            AiStreamDelta::TextDelta("kept".into()),
            AiStreamDelta::ToolCallStart {
                index: 1,
                id: "good".into(),
                name: "lookup".into(),
                format: Default::default(),
            },
            AiStreamDelta::ToolCallDelta {
                index: 1,
                arguments: r#"{"key":1}"#.into(),
            },
            AiStreamDelta::Usage(Usage {
                prompt_tokens: 3,
                completion_tokens: 2,
                total_tokens: 5,
                ..Usage::default()
            }),
            AiStreamDelta::Done {
                stop_reason: "tool_calls".into(),
            },
        ]);
        let bodies: Vec<Value> = events
            .iter()
            .map(|event| serde_json::from_str(&event.data).unwrap())
            .collect();
        assert_eq!(bodies.len(), 3);
        assert_eq!(
            bodies[0]["candidates"][0]["content"]["parts"][0]["text"],
            "kept"
        );
        assert_eq!(
            bodies[1]["candidates"][0]["content"]["parts"][0]["functionCall"]["id"],
            "good"
        );
        assert_eq!(bodies[2]["candidates"][0]["finishReason"], "STOP");
        assert_eq!(bodies[2]["usageMetadata"]["totalTokenCount"], 5);
        assert!(formatter.format_done().is_empty());
    }
}

#[test]
fn stream_formatter_does_not_emit_valid_prefix_of_invalid_completed_call() {
    let mut formatter = GoogleStreamFormatter::new();
    assert!(
        formatter
            .format_deltas(&[
                AiStreamDelta::ToolCallStart {
                    index: 0,
                    id: "bad".into(),
                    name: "lookup".into(),
                    format: Default::default(),
                },
                AiStreamDelta::ToolCallDelta {
                    index: 0,
                    arguments: "{}".into()
                },
            ])
            .is_empty()
    );
    assert!(
        formatter
            .format_deltas(&[AiStreamDelta::ToolCallDelta {
                index: 0,
                arguments: " trailing".into()
            },])
            .is_empty()
    );
    assert!(formatter.format_done().is_empty());
}

#[test]
fn stream_formatter_uses_completed_arguments_and_emits_once() {
    for arguments in ["[]", "not JSON", r#"{"final":true}"#] {
        let mut formatter = GoogleStreamFormatter::new();
        assert!(
            formatter
                .format_deltas(&[
                    AiStreamDelta::ToolCallStart {
                        index: 0,
                        id: "call".into(),
                        name: "lookup".into(),
                        format: Default::default(),
                    },
                    AiStreamDelta::ToolCallDelta {
                        index: 0,
                        arguments: "{}".into()
                    },
                ])
                .is_empty()
        );
        let events = formatter.format_deltas(&[AiStreamDelta::ItemDone {
            index: 0,
            item: AiItem::function_call(ToolCall {
                id: "call".into(),
                name: "lookup".into(),
                arguments: arguments.into(),
                format: Default::default(),
            }),
        }]);
        if arguments.starts_with('{') {
            assert_eq!(events.len(), 1);
            let body: Value = serde_json::from_str(&events[0].data).unwrap();
            assert_eq!(
                body["candidates"][0]["content"]["parts"][0]["functionCall"]["args"],
                serde_json::json!({"final": true})
            );
        } else {
            assert!(events.is_empty());
        }
        assert!(formatter.format_done().is_empty());
    }
}

#[test]
fn response_formatter_drops_nonobject_and_invalid_tool_arguments() {
    for arguments in ["[]", "null", "42", "\"scalar\"", "not JSON", ""] {
        let mut response = AiResponse::new("response", "model");
        response.items = vec![
            AiItem::function_call(ToolCall {
                id: "bad".into(),
                name: "lookup".into(),
                arguments: arguments.into(),
                format: Default::default(),
            }),
            AiItem::function_call(ToolCall {
                id: "good".into(),
                name: "lookup".into(),
                arguments: "{}".into(),
                format: Default::default(),
            }),
        ];
        let body = GoogleResponseFormatter.format_response(&response);
        assert_eq!(
            body["candidates"][0]["content"]["parts"],
            serde_json::json!([
                {"functionCall": {"id": "good", "name": "lookup", "args": {}}}
            ])
        );
    }
}

#[test]
fn gemini_stream_usage_preserves_reasoning_and_final_cumulative_revision() {
    let mut reasoning_total = 0;
    let mut output_total = 0;
    for (thoughts, output) in [
        (241, 337),
        (19, 200),
        (25, 250),
        (19, 250),
        (23, 250),
        (661, 1000),
    ] {
        let mut parser = GoogleStreamParser::new();
        let deltas = parser
            .parse_chunk(&format!(
                "data: {}\n\n",
                serde_json::json!({
                    "candidates": [{"finishReason": "STOP"}],
                    "usageMetadata": {
                        "promptTokenCount": 100,
                        "candidatesTokenCount": output - thoughts,
                        "thoughtsTokenCount": thoughts,
                        "totalTokenCount": 100 + output
                    }
                })
            ))
            .expect("parse cumulative usage");
        let usage = deltas
            .iter()
            .find_map(|delta| match delta {
                AiStreamDelta::Usage(usage) => Some(usage),
                _ => None,
            })
            .expect("reported usage");
        assert_eq!(usage.reasoning_tokens, Some(thoughts));
        assert_eq!(usage.completion_tokens, output);
        assert_eq!(usage.cache_read_tokens, None);
        reasoning_total += usage.reasoning_tokens.unwrap();
        output_total += usage.completion_tokens;
    }
    assert_eq!(reasoning_total, 988);
    assert_eq!(output_total, 2287);

    let mut parser = GoogleStreamParser::new();
    for (prompt, cache, terminal) in [(23243, 20010, true), (23570, 20337, false)] {
        let mut chunk = serde_json::json!({"usageMetadata": {
            "promptTokenCount": prompt,
            "candidatesTokenCount": 339,
            "thoughtsTokenCount": 661,
            "totalTokenCount": prompt + 1000,
            "cachedContentTokenCount": cache
        }});
        if terminal {
            chunk["candidates"] = serde_json::json!([{"finishReason": "STOP"}]);
        }
        let deltas = parser
            .parse_chunk(&format!("data: {chunk}\n\n"))
            .expect("parse usage revision");
        let usage = deltas
            .iter()
            .find_map(|delta| match delta {
                AiStreamDelta::Usage(usage) => Some(usage),
                _ => None,
            })
            .expect("usage revision survives terminal candidate");
        assert_eq!(usage.prompt_tokens, prompt);
        assert_eq!(usage.cache_read_tokens, Some(cache));
        assert_eq!(usage.completion_tokens, 1000);
        assert_eq!(usage.reasoning_tokens, Some(661));
        if !terminal {
            assert_eq!(usage.prompt_tokens - usage.cache_read_tokens.unwrap(), 3233);
        }
    }
}

#[test]
fn gemini_usage_distinguishes_explicit_zero_from_unknown() {
    for (metadata, reasoning, cache) in [
        (
            serde_json::json!({"promptTokenCount": 0, "candidatesTokenCount": 0, "thoughtsTokenCount": 0, "cachedContentTokenCount": 0}),
            Some(0),
            Some(0),
        ),
        (
            serde_json::json!({"promptTokenCount": 0, "candidatesTokenCount": 0}),
            None,
            None,
        ),
    ] {
        let mut parser = GoogleStreamParser::new();
        let deltas = parser
            .parse_chunk(&format!(
                "data: {}\n\n",
                serde_json::json!({"usageMetadata": metadata})
            ))
            .expect("parse zero usage");
        let usage = deltas
            .iter()
            .find_map(|delta| match delta {
                AiStreamDelta::Usage(usage) => Some(usage),
                _ => None,
            })
            .expect("known zero usage is reported");
        assert!(usage.required_components_known);
        assert_eq!(usage.reasoning_tokens, reasoning);
        assert_eq!(usage.cache_read_tokens, cache);
        let formatted = google_usage_from_counts(usage);
        assert_eq!(
            formatted.get("thoughtsTokenCount").and_then(Value::as_u64),
            reasoning.map(u64::from)
        );
    }
    assert!(!extract_gemini_usage(&serde_json::json!({})).required_components_known);
}

#[test]
fn gemini_tool_call_stop_is_anthropic_tool_use() {
    let pair = crate::transform::ProtocolTransform::global()
        .bind(
            stravia_runtime_contract::protocol::ids::ANTHROPIC_MESSAGES_2023_06_01,
            stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
        )
        .expect("Anthropic/Gemini protocol pair");
    let response = pair
        .decode_response(serde_json::json!({
            "candidates": [{
                "content": {"role": "model", "parts": [{
                    "functionCall": {"id": "call_add", "name": "add", "args": {"a": 17, "b": 25}}
                }]},
                "finishReason": "STOP"
            }]
        }))
        .expect("decode Gemini tool call");
    let output = pair
        .encode_response(&response)
        .expect("encode Anthropic tool call");
    assert_eq!(output["content"][0]["type"], "tool_use");
    assert_eq!(output["stop_reason"], "tool_use");
}

#[test]
fn gemini_tool_call_stop_stream_survives_later_text_and_terminal_chunk() {
    for (finish_reason, expected) in [("STOP", "tool_calls"), ("MAX_TOKENS", "length")] {
        let mut parser = GoogleStreamParser::new();
        parser
            .parse_chunk(&format!(
                "data: {}\n\n",
                serde_json::json!({"candidates": [{"content": {"role": "model", "parts": [{
                    "functionCall": {"id": "call_add", "name": "add", "args": {"a": 17, "b": 25}}
                }]}}]})
            ))
            .expect("parse tool call");
        parser
            .parse_chunk(&format!(
                "data: {}\n\n",
                serde_json::json!({"candidates": [{"content": {"role": "model", "parts": [{
                    "text": "Waiting for the tool."
                }]}}]})
            ))
            .expect("parse later text");
        let terminal = parser
            .parse_chunk(&format!(
                "data: {}\n\n",
                serde_json::json!({"candidates": [{"finishReason": finish_reason}]})
            ))
            .expect("parse terminal chunk");
        assert!(terminal.iter().any(|delta| matches!(
            delta,
            AiStreamDelta::Done { stop_reason } if stop_reason == expected
        )));
    }
}

#[test]
fn thinking_replay_gemini_tool_signature_output_round_trip() {
    let endpoint = stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
    let pair = crate::transform::ProtocolTransform::global()
        .bind(endpoint, endpoint)
        .expect("Gemini protocol pair");
    let call = serde_json::json!({
        "functionCall": {"id": "call_read", "name": "read", "args": {"path": "Cargo.toml"}},
        "thoughtSignature": "native-tool-signature"
    });
    let parsed = pair.decode_response(serde_json::json!({
        "candidates": [{"content": {"role": "model", "parts": [call.clone()]}, "finishReason": "STOP"}]
    })).expect("decode Gemini response");
    let formatted = pair
        .encode_response(&parsed)
        .expect("encode Gemini response");

    assert_eq!(
        formatted["candidates"][0]["content"]["parts"],
        serde_json::json!([call])
    );
}

#[test]
fn thinking_replay_gemini_tool_signature_stream_round_trip() {
    let call = serde_json::json!({
        "functionCall": {"id": "call_read", "name": "read", "args": {"path": "Cargo.toml"}},
        "thoughtSignature": "native-tool-signature"
    });
    let chunk = serde_json::json!({
        "candidates": [{"content": {"role": "model", "parts": [call.clone()]}, "finishReason": "STOP"}]
    });
    let deltas = GoogleStreamParser::new()
        .parse_chunk(&format!("data: {chunk}\n\n"))
        .expect("Gemini stream");
    let start = deltas
        .iter()
        .position(|delta| matches!(delta, AiStreamDelta::ToolCallStart { .. }))
        .expect("tool call start");
    let mut formatter = GoogleStreamFormatter::new();
    let mut events = formatter.format_deltas(&deltas[..start]);
    events.extend(formatter.format_deltas(&deltas[start..]));
    let terminal = events
        .iter()
        .map(|event| serde_json::from_str::<Value>(&event.data).expect("event JSON"))
        .find(|body| body["candidates"][0].get("finishReason").is_some())
        .expect("Gemini terminal event");
    assert_eq!(terminal["candidates"][0]["finishReason"], "STOP");
    let parts = events
        .iter()
        .map(|event| serde_json::from_str::<Value>(&event.data).expect("event JSON"))
        .flat_map(|body| {
            body["candidates"][0]["content"]["parts"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .collect::<Vec<_>>();

    assert_eq!(parts, vec![call]);
}

#[test]
fn thinking_replay_gemini_tool_signature_after_unsigned_thought_same_chunk() {
    assert_tool_signature_after_unsigned_thought(false);
}

#[test]
fn thinking_replay_gemini_tool_signature_after_unsigned_thought_cross_chunk() {
    assert_tool_signature_after_unsigned_thought(true);
}

fn assert_tool_signature_after_unsigned_thought(cross_chunk: bool) {
    let thought = serde_json::json!({"text": "checked the repository", "thought": true});
    let call = serde_json::json!({
        "functionCall": {"id": "call_read", "name": "read", "args": {"path": "Cargo.toml"}},
        "thoughtSignature": "native-tool-signature"
    });
    let batches = if cross_chunk {
        vec![vec![thought.clone()], vec![call.clone()]]
    } else {
        vec![vec![thought.clone(), call.clone()]]
    };
    let mut parser = GoogleStreamParser::new();
    let mut formatter = GoogleStreamFormatter::new();
    let mut events = Vec::new();
    for parts in batches {
        let chunk = serde_json::json!({
            "candidates": [{"content": {"role": "model", "parts": parts}}]
        });
        let deltas = parser
            .parse_chunk(&format!("data: {chunk}\n\n"))
            .expect("Gemini stream");
        events.extend(formatter.format_deltas(&deltas));
    }
    let parts = events
        .iter()
        .map(|event| serde_json::from_str::<Value>(&event.data).expect("event JSON"))
        .flat_map(|body| {
            body["candidates"][0]["content"]["parts"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .collect::<Vec<_>>();

    assert_eq!(parts, vec![thought, call]);
}

#[test]
fn thinking_replay_gemini_accumulated_unsigned_thought_and_signed_call() {
    assert_accumulated_native_gemini_replay(false);
}

#[test]
fn thinking_replay_gemini_accumulated_signed_thought_and_unsigned_call() {
    assert_accumulated_native_gemini_replay(true);
}

fn assert_accumulated_native_gemini_replay(thought_is_signed: bool) {
    let mut thought = serde_json::json!({"text": "checked the repository", "thought": true});
    let mut call = serde_json::json!({
        "functionCall": {"id": "call_read", "name": "read", "args": {"path": "Cargo.toml"}}
    });
    if thought_is_signed {
        thought["thoughtSignature"] = serde_json::json!("native-thought-signature");
    } else {
        call["thoughtSignature"] = serde_json::json!("native-call-signature");
    }
    let chunk = serde_json::json!({
        "candidates": [{"content": {"role": "model", "parts": [thought.clone(), call.clone()]}, "finishReason": "STOP"}]
    });
    let deltas = GoogleStreamParser::new()
        .parse_chunk(&format!("data: {chunk}\n\n"))
        .expect("native Gemini stream");
    let mut accumulator = crate::accumulator::StreamResponseAccumulator::default();
    accumulator.apply_all(&deltas);
    let response = accumulator.into_ai_response();
    let thinking = response
        .items
        .iter()
        .filter_map(|item| item.thinking_ref())
        .collect::<Vec<_>>();
    if thought_is_signed {
        assert_eq!(
            thinking,
            vec![("checked the repository", Some("native-thought-signature"))]
        );
    } else {
        assert_eq!(
            thinking,
            vec![
                ("checked the repository", None),
                ("", Some("native-call-signature"))
            ]
        );
        let call_index = response
            .items
            .iter()
            .position(|item| item.function_call_ref().is_some())
            .expect("accumulated function call");
        assert!(call_index > 0);
        assert_eq!(
            response.items[call_index - 1].thinking_ref(),
            Some(("", Some("native-call-signature")))
        );
    }
    let endpoint = stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
    let pair = crate::transform::ProtocolTransform::global()
        .bind(endpoint, endpoint)
        .expect("Gemini protocol pair");
    let formatted = pair
        .encode_response(&response)
        .expect("format accumulated response");
    assert_eq!(
        formatted["candidates"][0]["content"]["parts"],
        serde_json::json!([thought.clone(), call.clone()])
    );
    let request = pair
        .decode_request(serde_json::json!({
            "contents": [formatted["candidates"][0]["content"].clone()]
        }))
        .expect("decode native Gemini replay request");
    let replay = pair
        .encode_request(request)
        .expect("encode native Gemini replay request");
    assert_eq!(
        replay.body["contents"][0]["parts"],
        serde_json::json!([thought, call])
    );
}

#[test]
fn response_formatter_reasoning_emits_unsigned_paragraphs() {
    let mut response = AiResponse::new("response", "model");
    response.items.push(AiItem::reasoning(
        vec!["first summary".into(), "second summary".into()],
        vec!["first content".into(), "second content".into()],
        Some("encrypted-content-not-a-gemini-signature".into()),
    ));
    let formatted = GoogleResponseFormatter.format_response(&response);
    assert_eq!(
        formatted["candidates"][0]["content"]["parts"],
        serde_json::json!([
            {"text": "first summary", "thought": true},
            {"text": "second summary", "thought": true},
            {"text": "first content", "thought": true},
            {"text": "second content", "thought": true}
        ])
    );
}

#[test]
fn usage_maps_cached_content_tokens_both_ways() {
    let mut parsed = extract_gemini_usage(&serde_json::json!({
        "usageMetadata": {
            "promptTokenCount": 100,
            "candidatesTokenCount": 20,
            "totalTokenCount": 120,
            "cachedContentTokenCount": 80
        }
    }));
    assert_eq!(parsed.cache_read_tokens, Some(80));
    parsed.cache_creation_tokens = Some(10);

    let formatted = google_usage_from_counts(&parsed);
    assert_eq!(formatted["promptTokenCount"], 100);
    assert_eq!(formatted["cachedContentTokenCount"], 80);
    assert!(formatted.get("cacheCreationTokenCount").is_none());
}

#[test]
fn usage_separates_candidate_and_reasoning_tokens() {
    let formatted = google_usage_from_counts(&Usage {
        prompt_tokens: 100,
        completion_tokens: 20,
        reasoning_tokens: Some(5),
        ..Usage::default()
    });

    assert_eq!(formatted["candidatesTokenCount"], 15);
    assert_eq!(formatted["thoughtsTokenCount"], 5);
    assert_eq!(formatted["totalTokenCount"], 120);
}

#[test]
fn stream_formatter_preserves_reasoning_and_cache_usage() {
    let mut formatter = GoogleStreamFormatter::new();
    let events = formatter.format_deltas(&[
        AiStreamDelta::Usage(Usage {
            prompt_tokens: 100,
            completion_tokens: 20,
            total_tokens: 120,
            required_components_known: true,
            cache_read_tokens: Some(80),
            reasoning_tokens: Some(5),
            ..Usage::default()
        }),
        AiStreamDelta::Done {
            stop_reason: "stop".into(),
        },
    ]);
    let body: Value =
        serde_json::from_str(&events.last().expect("terminal event").data).expect("event JSON");

    assert_eq!(body["usageMetadata"]["candidatesTokenCount"], 15);
    assert_eq!(body["usageMetadata"]["thoughtsTokenCount"], 5);
    assert_eq!(body["usageMetadata"]["cachedContentTokenCount"], 80);
    assert_eq!(body["usageMetadata"]["totalTokenCount"], 120);
}

#[test]
fn stream_formatter_encodes_canonical_stream_error() {
    let mut formatter = GoogleStreamFormatter::new();
    let events = formatter.format_deltas(&[AiStreamDelta::StreamError {
        error: stravia_runtime_contract::protocol::ir::AiError::new(
            stravia_runtime_contract::protocol::ir::AiErrorKind::StreamMidError,
            "stream aborted",
        )
        .with_status(500),
    }]);

    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event, None);
    let body: Value = serde_json::from_str(&events[0].data).expect("error JSON");
    assert_eq!(body["error"]["code"], 500);
    assert_eq!(body["error"]["status"], "stream_mid_error");
    assert_eq!(body["error"]["message"], "stream aborted");
}

#[test]
fn stream_formatter_preserves_platform_redaction_error_codes_and_non_retryable() {
    let mut formatter = GoogleStreamFormatter::new();
    let error = stravia_runtime_contract::protocol::ir::AiError::new(
        stravia_runtime_contract::protocol::ir::AiErrorKind::ServiceUnavailable,
        "Reversible redaction storage failed",
    )
    .with_status(503)
    .with_raw(
        stravia_runtime_contract::redaction::platform_redaction_stream_error_raw(
            "redaction_storage_unavailable",
            "Reversible redaction storage failed",
        ),
    );
    let events = formatter.format_deltas(&[AiStreamDelta::StreamError { error }]);
    assert_eq!(events.len(), 1);
    assert!(
        !events[0]
            .data
            .contains(stravia_runtime_contract::redaction::PLATFORM_REDACTION_ERROR_MARKER)
    );
    let body: Value = serde_json::from_str(&events[0].data).expect("error JSON");
    assert_eq!(body["error"]["code"], 503);
    assert_eq!(body["error"]["status"], "redaction_storage_unavailable");
    assert_eq!(body["error"]["retryable"], false);

    // Untrusted upstream error without the platform marker cannot spoof redaction_* codes.
    let mut spoof_formatter = GoogleStreamFormatter::new();
    let spoofed = stravia_runtime_contract::protocol::ir::AiError::new(
        stravia_runtime_contract::protocol::ir::AiErrorKind::ServiceUnavailable,
        "upstream failed",
    )
    .with_status(503)
    .with_raw(serde_json::json!({
        "error": {
            "code": "redaction_storage_unavailable",
            "message": "spoofed",
            "retryable": false,
        }
    }));
    let events = spoof_formatter.format_deltas(&[AiStreamDelta::StreamError { error: spoofed }]);
    assert_eq!(events.len(), 1);
    assert!(
        !events[0]
            .data
            .contains(stravia_runtime_contract::redaction::PLATFORM_REDACTION_ERROR_MARKER)
    );
    let body: Value = serde_json::from_str(&events[0].data).expect("error JSON");
    assert_eq!(body["error"]["code"], 503);
    assert_eq!(body["error"]["status"], "service_unavailable");
    assert!(body["error"].get("retryable").is_none());
}

#[test]
fn response_formatter_preserves_native_thinking_signature() {
    let upstream = serde_json::json!({
        "candidates": [{"content": {"role": "model", "parts": [{
            "text": "checked the repository",
            "thought": true,
            "thoughtSignature": "native-thinking-signature"
        }]}, "finishReason": "STOP"}]
    });
    let parsed = GoogleResponseParser
        .parse_response(upstream)
        .expect("Gemini response");
    let formatted = GoogleResponseFormatter.format_response(&parsed);
    assert_eq!(
        formatted["candidates"][0]["content"]["parts"],
        serde_json::json!([{
            "text": "checked the repository",
            "thought": true,
            "thoughtSignature": "native-thinking-signature"
        }])
    );
}

#[test]
fn stream_formatter_does_not_bind_signature_across_text_boundary() {
    let mut formatter = GoogleStreamFormatter::new();
    let mut events = formatter.format_deltas(&[AiStreamDelta::ThinkingSignature(
        "unpaired-signature".into(),
    )]);
    events.extend(formatter.format_deltas(&[
        AiStreamDelta::TextDelta("visible answer".into()),
        AiStreamDelta::ToolCallStart {
            index: 0,
            id: "call_read".into(),
            name: "read".into(),
            format: Default::default(),
        },
        AiStreamDelta::ToolCallDelta {
            index: 0,
            arguments: r#"{"path":"Cargo.toml"}"#.into(),
        },
        AiStreamDelta::Done {
            stop_reason: "tool_calls".into(),
        },
    ]));
    let parts = events
        .iter()
        .map(|event| serde_json::from_str::<Value>(&event.data).expect("event JSON"))
        .flat_map(|body| {
            body["candidates"][0]["content"]["parts"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .collect::<Vec<_>>();
    let call = parts
        .iter()
        .find(|part| part.get("functionCall").is_some())
        .expect("tool call part");
    assert_eq!(
        call,
        &serde_json::json!({
            "functionCall": {"id": "call_read", "name": "read", "args": {"path": "Cargo.toml"}}
        })
    );
    assert!(
        parts
            .iter()
            .any(|part| part == &serde_json::json!({"text": "visible answer"}))
    );
}

#[test]
fn stream_formatter_completed_reasoning_emits_unsigned_paragraphs() {
    let events = GoogleStreamFormatter::new().format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "response".into(),
            model: "model".into(),
        },
        AiStreamDelta::ItemDone {
            index: 0,
            item: AiItem::reasoning(
                vec![
                    "checked the repository".into(),
                    "compared alternatives".into(),
                ],
                vec!["selected the safe path".into()],
                Some("opaque-reasoning".into()),
            ),
        },
    ]);

    let parts = events
        .iter()
        .map(|event| serde_json::from_str::<Value>(&event.data).expect("event JSON"))
        .flat_map(|body| {
            body["candidates"][0]["content"]["parts"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .collect::<Vec<_>>();

    assert_eq!(
        parts,
        vec![
            serde_json::json!({"text": "checked the repository", "thought": true}),
            serde_json::json!({"text": "compared alternatives", "thought": true}),
            serde_json::json!({"text": "selected the safe path", "thought": true}),
        ]
    );
}

#[test]
fn stream_parser_preserves_reasoning_signature_and_tool_id() {
    let chunk = serde_json::json!({
        "candidates": [{
            "content": {
                "role": "model",
                "parts": [
                    {
                        "text": "checked the repository",
                        "thought": true,
                        "thoughtSignature": "opaque-reasoning"
                    },
                    {
                        "functionCall": {
                            "id": "call_read",
                            "name": "read",
                            "args": {"path": "Cargo.toml"}
                        }
                    }
                ]
            },
            "finishReason": "STOP"
        }]
    });
    let mut parser = GoogleStreamParser::new();
    let deltas = parser
        .parse_chunk(&format!("data: {chunk}\n\n"))
        .expect("Gemini stream");

    assert!(deltas.iter().any(
            |delta| matches!(delta, AiStreamDelta::ThinkingDelta(text) if text == "checked the repository")
        ));
    assert!(deltas.iter().any(
            |delta| matches!(delta, AiStreamDelta::ThinkingSignature(signature) if signature == "opaque-reasoning")
        ));
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::ToolCallStart { id, name, .. }
            if id == "call_read" && name == "read"
    )));
}

#[test]
fn parse_and_format_response_preserves_inline_data_part() {
    let upstream = serde_json::json!({
        "candidates": [{
            "content": {
                "role": "model",
                "parts": [{
                    "inlineData": {
                        "mimeType": "image/png",
                        "data": "iVBORw0KGgoAAAANSUhEUgA"
                    }
                }]
            },
            "finishReason": "STOP"
        }],
        "usageMetadata": {
            "promptTokenCount": 24,
            "candidatesTokenCount": 1120,
            "totalTokenCount": 1144
        },
        "modelVersion": "gemini-3.1-flash-image-preview"
    });

    let parsed = GoogleResponseParser.parse_response(upstream).unwrap();
    let formatted = GoogleResponseFormatter.format_response(&parsed);

    assert_eq!(
        formatted["candidates"][0]["content"]["parts"][0]["inlineData"]["mimeType"],
        "image/png"
    );
    assert_eq!(
        formatted["candidates"][0]["content"]["parts"][0]["inlineData"]["data"],
        "iVBORw0KGgoAAAANSUhEUgA"
    );
    assert_eq!(formatted["usageMetadata"]["promptTokenCount"], 24);
    assert_eq!(formatted["usageMetadata"]["candidatesTokenCount"], 1120);
}

#[test]
fn parse_and_format_response_preserves_future_parts_and_metadata() {
    let upstream = serde_json::json!({
        "candidates": [{
            "content": {
                "role": "model",
                "futureContentField": {"keep": true},
                "parts": [
                    {"text": "hello", "futureTextField": 7},
                    {"futurePart": {"foo": "bar"}}
                ]
            },
            "finishReason": "STOP",
            "futureCandidateField": {"rank": 1}
        }],
        "usageMetadata": {
            "promptTokenCount": 24,
            "candidatesTokenCount": 1120,
            "totalTokenCount": 1144,
            "trafficType": "ON_DEMAND",
            "promptTokensDetails": [{"modality": "TEXT", "tokenCount": 24}],
            "candidatesTokensDetails": [{"modality": "IMAGE", "tokenCount": 1120}]
        },
        "modelVersion": "gemini-3.1-flash-image-preview",
        "responseId": "resp-future",
        "futureTopLevelField": {"trace": "abc"}
    });

    let parsed = GoogleResponseParser.parse_response(upstream).unwrap();
    let formatted = GoogleResponseFormatter.format_response(&parsed);

    assert_eq!(
        formatted["candidates"][0]["content"]["parts"][0]["futureTextField"],
        7
    );
    assert_eq!(
        formatted["candidates"][0]["content"]["parts"][1]["futurePart"]["foo"],
        "bar"
    );
    assert_eq!(
        formatted["candidates"][0]["content"]["futureContentField"]["keep"],
        true
    );
    assert_eq!(
        formatted["candidates"][0]["futureCandidateField"]["rank"],
        1
    );
    assert_eq!(formatted["futureTopLevelField"]["trace"], "abc");
    assert_eq!(formatted["usageMetadata"]["trafficType"], "ON_DEMAND");
    assert_eq!(
        formatted["usageMetadata"]["candidatesTokensDetails"][0]["modality"],
        "IMAGE"
    );
}

#[test]
fn stream_parser_and_formatter_preserve_inline_data_part() {
    let raw = concat!(
        "data: {",
        "\"candidates\":[{",
        "\"content\":{\"role\":\"model\",\"parts\":[{",
        "\"inlineData\":{\"mimeType\":\"image/png\",\"data\":\"iVBORw0KGgoAAAANSUhEUgAABY+yvQxDX\"}",
        "}]},",
        "\"finishReason\":\"STOP\"}],",
        "\"usageMetadata\":{\"promptTokenCount\":24,\"candidatesTokenCount\":1120,\"totalTokenCount\":1144},",
        "\"modelVersion\":\"gemini-3.1-flash-image-preview\"",
        "}\n\n"
    );

    let mut parser = GoogleStreamParser::new();
    let deltas = parser.parse_chunk(raw).unwrap();
    let mut formatter = GoogleStreamFormatter::new();
    let events = formatter.format_deltas(&deltas);

    let image_event = events
        .iter()
        .map(|event| serde_json::from_str::<Value>(&event.data).unwrap())
        .find(|value| {
            value["candidates"][0]["content"]["parts"]
                .as_array()
                .is_some_and(|parts| parts.iter().any(|part| part.get("inlineData").is_some()))
        })
        .expect("expected an SSE event containing the inlineData part");

    assert_eq!(
        image_event["candidates"][0]["content"]["parts"][0]["inlineData"]["mimeType"],
        "image/png"
    );
    assert_eq!(
        image_event["candidates"][0]["content"]["parts"][0]["inlineData"]["data"],
        "iVBORw0KGgoAAAANSUhEUgAABY+yvQxDX"
    );

    let usage_event = events
        .iter()
        .map(|event| serde_json::from_str::<Value>(&event.data).unwrap())
        .find(|value| value.get("usageMetadata").is_some())
        .expect("expected terminal usage event");
    assert_eq!(usage_event["usageMetadata"]["promptTokenCount"], 24);
    assert_eq!(usage_event["usageMetadata"]["candidatesTokenCount"], 1120);
}

#[test]
fn stream_parser_and_formatter_preserve_future_part_and_usage_details() {
    let chunk = serde_json::json!({
        "candidates": [{
            "content": {
                "role": "model",
                "parts": [{"futurePart": {"foo": "bar"}}]
            },
            "finishReason": "STOP"
        }],
        "usageMetadata": {
            "promptTokenCount": 24,
            "candidatesTokenCount": 1120,
            "totalTokenCount": 1144,
            "trafficType": "ON_DEMAND",
            "candidatesTokensDetails": [{"modality": "IMAGE", "tokenCount": 1120}]
        },
        "modelVersion": "gemini-3.1-flash-image-preview",
        "responseId": "stream-future"
    });
    let raw = format!("data: {chunk}\n\n");

    let mut parser = GoogleStreamParser::new();
    let deltas = parser.parse_chunk(&raw).unwrap();
    let mut formatter = GoogleStreamFormatter::new();
    let events = formatter.format_deltas(&deltas);

    let future_part_event = events
        .iter()
        .map(|event| serde_json::from_str::<Value>(&event.data).unwrap())
        .find(|value| {
            value["candidates"][0]["content"]["parts"]
                .as_array()
                .is_some_and(|parts| parts.iter().any(|part| part.get("futurePart").is_some()))
        })
        .expect("expected an SSE event containing the future part");
    assert_eq!(
        future_part_event["candidates"][0]["content"]["parts"][0]["futurePart"]["foo"],
        "bar"
    );

    let usage_event = events
        .iter()
        .map(|event| serde_json::from_str::<Value>(&event.data).unwrap())
        .find(|value| value.get("usageMetadata").is_some())
        .expect("expected terminal usage event");
    assert_eq!(usage_event["usageMetadata"]["trafficType"], "ON_DEMAND");
    assert_eq!(
        usage_event["usageMetadata"]["candidatesTokensDetails"][0]["modality"],
        "IMAGE"
    );
    assert_eq!(usage_event["responseId"], "stream-future");
}

#[test]
fn stream_parser_extracts_usage_from_non_sse_generate_content_response() {
    let raw = serde_json::json!({
        "candidates": [{
            "content": {
                "parts": [{
                    "text": "{\n \"\n}",
                    "thoughtSignature": "EtpxCtdxAQtnKrzuYidcoegpuXXkuA=="
                }],
                "role": "model"
            },
            "finishReason": "STOP",
            "index": 0
        }],
        "modelVersion": "gemini-3.5-flash",
        "responseId": "Q90OarbFKsXM-sAPuOH-8AE",
        "usageMetadata": {
            "candidatesTokenCount": 1408,
            "promptTokenCount": 10996,
            "promptTokensDetails": [{
                "modality": "TEXT",
                "tokenCount": 10996
            }],
            "serviceTier": "standard",
            "thoughtsTokenCount": 4649,
            "totalTokenCount": 17053
        }
    })
    .to_string();

    let mut parser = GoogleStreamParser::new();
    let initial = parser.parse_chunk(&raw).unwrap();
    assert!(
        initial.is_empty(),
        "bare JSON should be completed by finish"
    );

    let deltas = parser.finish().unwrap();
    let usage = deltas
        .iter()
        .find_map(|delta| match delta {
            AiStreamDelta::Usage(usage) => Some(usage),
            _ => None,
        })
        .expect("non-SSE streamGenerateContent response should emit usage");

    assert_eq!(usage.prompt_tokens, 10996);
    assert_eq!(usage.completion_tokens, 6057);
    assert_eq!(usage.total_tokens, 17053);
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::TextDelta(text) if text == "{\n \"\n}"
    )));
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::ThinkingSignature(sig) if sig == "EtpxCtdxAQtnKrzuYidcoegpuXXkuA=="
    )));
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::Done { stop_reason } if stop_reason == "stop"
    )));
}

#[test]
fn stream_parser_rejects_malformed_known_part_fields() {
    let raw = concat!(
        "data:{",
        "\"candidates\":[{\"content\":{\"parts\":[{\"text\":42}]}}],",
        "\"modelVersion\":\"gemini-test\"",
        "}\n\n"
    );
    let mut parser = GoogleStreamParser::new();

    let error = parser
        .parse_chunk(raw)
        .expect_err("a malformed typed text part must fail closed");

    assert!(
        error
            .to_string()
            .contains("invalid typed Gemini stream part")
    );
}

#[test]
fn stream_aggregate_preserves_text_media_text_order() {
    let image = serde_json::json!({
        "inlineData": {"mimeType": "image/png", "data": "iVBORw0KGgoAAAANSUhEUgA"}
    });
    let chunk = serde_json::json!({
        "candidates": [{
            "content": {"role": "model", "parts": [
                {"text": "alpha text"},
                image.clone(),
                {"text": "omega text"}
            ]},
            "finishReason": "STOP"
        }]
    });
    let deltas = GoogleStreamParser::new()
        .parse_chunk(&format!("data: {chunk}\n\n"))
        .expect("native Gemini stream");
    let mut accumulator = crate::accumulator::StreamResponseAccumulator::default();
    accumulator.apply_all(&deltas);
    let response = accumulator.into_ai_response();

    use stravia_runtime_contract::protocol::ir::{ContentBlock, MessageContent};
    let carries_media = |item: &AiItem| match &item.content {
        MessageContent::Blocks(blocks) => blocks.iter().any(|block| {
            matches!(
                block,
                ContentBlock::Image { .. }
                    | ContentBlock::Audio { .. }
                    | ContentBlock::Video { .. }
                    | ContentBlock::File { .. }
            )
        }),
        _ => false,
    };
    assert_eq!(
        response.items.len(),
        3,
        "text/media/text must stay three distinct items"
    );
    assert_eq!(response.items[0].output_text_ref(), Some("alpha text"));
    assert!(
        carries_media(&response.items[1]),
        "middle item must carry the inline media block"
    );
    assert_eq!(response.items[2].output_text_ref(), Some("omega text"));

    let endpoint = stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
    let pair = crate::transform::ProtocolTransform::global()
        .bind(endpoint, endpoint)
        .expect("Gemini protocol pair");
    let formatted = pair
        .encode_response(&response)
        .expect("format accumulated response");
    assert_eq!(
        formatted["candidates"][0]["content"]["parts"],
        serde_json::json!([
            {"text": "alpha text"},
            image,
            {"text": "omega text"}
        ])
    );
}

#[test]
fn responses_terminal_output_preserves_text_call_text_order() {
    let chunk = serde_json::json!({
        "candidates": [{
            "content": {"role": "model", "parts": [
                {"text": "alpha text"},
                {"functionCall": {"id": "call_read", "name": "read", "args": {"path": "Cargo.toml"}}},
                {"text": "omega text"}
            ]},
            "finishReason": "STOP"
        }]
    });
    let deltas = GoogleStreamParser::new()
        .parse_chunk(&format!("data: {chunk}\n\n"))
        .expect("native Gemini stream");

    let mut formatter = crate::codec::open_responses::stream::ResponsesStreamFormatter::new();
    let events = formatter.format_deltas(&deltas);
    let completed = events
        .iter()
        .find(|event| event.event.as_deref() == Some("response.completed"))
        .expect("terminal response.completed event");
    let body: Value = serde_json::from_str(&completed.data).expect("completed JSON");
    let output = body["response"]["output"]
        .as_array()
        .expect("terminal output items");

    assert_eq!(
        output.len(),
        3,
        "terminal output must be exactly [message, function_call, message]"
    );
    for item in output {
        if item["type"] == "message" {
            assert!(
                item["content"]
                    .as_array()
                    .is_some_and(|content| !content.is_empty()),
                "terminal output must not contain empty message items"
            );
        }
    }
    assert_eq!(output[0]["type"], "message");
    let content_a = output[0]["content"].as_array().unwrap();
    assert_eq!(content_a.len(), 1);
    assert_eq!(content_a[0]["type"], "output_text");
    assert_eq!(content_a[0]["text"], "alpha text");
    assert_eq!(output[1]["type"], "function_call");
    assert_eq!(output[1]["call_id"], "call_read");
    assert_eq!(output[1]["name"], "read");
    assert_eq!(
        serde_json::from_str::<Value>(output[1]["arguments"].as_str().unwrap()).unwrap(),
        serde_json::json!({"path":"Cargo.toml"})
    );
    assert_eq!(output[2]["type"], "message");
    let content_b = output[2]["content"].as_array().unwrap();
    assert_eq!(content_b.len(), 1);
    assert_eq!(content_b[0]["type"], "output_text");
    assert_eq!(content_b[0]["text"], "omega text");
}

#[test]
fn responses_stream_encode_drops_unrepresentable_media_item() {
    let chunk = serde_json::json!({
        "candidates": [{
            "content": {"role": "model", "parts": [
                {"text": "alpha text"},
                {"inlineData": {"mimeType": "image/png", "data": "iVBORw0KGgoAAAANSUhEUgA"}},
                {"text": "omega text"}
            ]},
            "finishReason": "STOP"
        }]
    });
    let deltas = GoogleStreamParser::new()
        .parse_chunk(&format!("data: {chunk}\n\n"))
        .expect("native Gemini stream");

    let pair = crate::transform::ProtocolTransform::global()
        .bind(
            stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24,
            stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
        )
        .expect("Gemini to Responses protocol pair");
    let (_, mut encoder) = pair.stream().expect("stream session").into_parts();
    let events = encoder
        .encode_deltas(&deltas)
        .expect("Gemini inlineData is omitted from Responses output");
    let completed = events
        .iter()
        .find(|event| event.event.as_deref() == Some("response.completed"))
        .expect("completion preserved");
    let body: Value = serde_json::from_str(&completed.data).expect("completed JSON");
    let text: String = body["response"]["output"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|item| item["content"].as_array().into_iter().flatten())
        .filter_map(|part| part["text"].as_str())
        .collect();
    assert_eq!(text, "alpha textomega text");
    assert!(!completed.data.contains("iVBORw0KGgoAAAANSUhEUgA"));
}
