use super::*;
use stravia_runtime_contract::protocol::ir::AiResponse;
use stravia_runtime_contract::protocol::ir::AiStreamDelta;

#[test]
fn native_choices_keep_current_first_projection_and_private_alternates() {
    let extra = serde_json::json!({"index": 1, "message": {"content": "alternate"}, "finish_reason": "stop"});
    let mut response = OpenAIResponseParser
        .parse_response(serde_json::json!({
            "choices": [{"index": 0, "message": {"content": "first"}}, extra.clone()],
            "usage": {"prompt_tokens": 2, "completion_tokens": 3}
        }))
        .unwrap();
    response.items = vec![AiItem::output_text("edited")];
    let native = OpenAIResponseFormatter.format_response(&response);
    assert_eq!(native["choices"][0]["message"]["content"], "edited");
    assert_eq!(native["choices"][1], extra);
    assert!(native.get("__openai_native_choices").is_none());
    response.vendor.egress.remove("__openai_native_choices");
    assert_eq!(
        OpenAIResponseFormatter.format_response(&response)["choices"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn native_stream_choices_are_incremental_and_do_not_mix_canonical_text() {
    let mut parser = OpenAIStreamParser::new();
    let mut formatter = OpenAIStreamFormatter::new();
    let deltas = parser.parse_chunk(&data_sse(r#"{"id":"chat","model":"m","choices":[{"index":0,"delta":{"content":"first"}},{"index":1,"delta":{"content":"other"}}],"usage":{"prompt_tokens":2,"completion_tokens":3}}"#)).unwrap();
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
    assert!(events.iter().any(|event| serde_json::from_str::<Value>(&event.data).unwrap()["choices"][0]["delta"]["content"] == "other"));
    let deltas = parser
        .parse_chunk(&data_sse(
            r#"{"choices":[{"index":1,"delta":{"content":" next"},"finish_reason":"stop"}]}"#,
        ))
        .unwrap();
    assert!(
        deltas
            .iter()
            .all(|delta| matches!(delta, AiStreamDelta::Unknown { .. }))
    );
    let events = formatter.format_deltas(&deltas);
    assert_eq!(
        serde_json::from_str::<Value>(&events[0].data).unwrap()["choices"][0]["index"],
        1
    );
    let public: Vec<_> = deltas
        .into_iter()
        .filter(|delta| !matches!(delta, AiStreamDelta::Unknown { .. }))
        .collect();
    assert!(
        OpenAIStreamFormatter::new()
            .format_deltas(&public)
            .is_empty()
    );
}

#[test]
fn choice_terminal_waits_for_global_done_and_late_alternates() {
    let mut parser = OpenAIStreamParser::new();
    let mut formatter = OpenAIStreamFormatter::new();
    let first = parser
        .parse_chunk(&data_sse(
            r#"{"choices":[{"index":0,"delta":{"content":"first"},"finish_reason":"length"}]}"#,
        ))
        .unwrap();
    assert!(
        !first
            .iter()
            .any(|delta| matches!(delta, AiStreamDelta::Done { .. }))
    );
    assert!(
        formatter
            .format_deltas(&first)
            .iter()
            .all(|event| event.data != "[DONE]")
    );
    let extra = parser.parse_chunk(&data_sse(r#"{"choices":[{"index":1,"delta":{"content":"late"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":3}}"#)).unwrap();
    assert!(
        formatter
            .format_deltas(&extra)
            .iter()
            .any(|event| event.data.contains("late"))
    );
    let done = parser.parse_chunk(&data_sse("[DONE]")).unwrap();
    assert!(matches!(&done[0], AiStreamDelta::Done { stop_reason } if stop_reason == "length"));
    let events = formatter.format_deltas(&done);
    assert!(events.iter().all(|event| event.data != "[DONE]"));
    assert_eq!(formatter.format_done()[0].data, "[DONE]");
    assert!(formatter.format_done().is_empty());
    let mut incomplete = OpenAIStreamParser::new();
    incomplete
        .parse_chunk(&data_sse(
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
        ))
        .unwrap();
    assert!(
        !incomplete
            .finish()
            .unwrap()
            .iter()
            .any(|delta| matches!(delta, AiStreamDelta::Done { .. }))
    );
}

#[test]
fn reordered_unary_choices_keep_distinct_consumer_identities() {
    use crate::transform::ProtocolTransform;
    use stravia_runtime_contract::protocol::ids::OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1;

    let pair = ProtocolTransform::global()
        .bind(
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        )
        .unwrap();
    let response = pair.decode_response(serde_json::json!({
        "choices": [
            {"index": 1, "message": {"content": "one", "tool_calls": [
                {"id": "call-one", "type": "function", "function": {"name": "one", "arguments": "{\"one\":1}"}}
            ]}, "finish_reason": "tool_calls"},
            {"index": 0, "message": {"content": "zero", "tool_calls": [
                {"id": "call-zero", "type": "function", "function": {"name": "zero", "arguments": "{\"zero\":0}"}}
            ]}, "finish_reason": "tool_calls"}
        ]
    })).unwrap();
    let wire = pair.encode_response(&response).unwrap();
    let mut by_index = std::collections::BTreeMap::new();
    for choice in wire["choices"].as_array().unwrap() {
        assert!(
            by_index
                .insert(choice["index"].as_u64().unwrap(), &choice["message"])
                .is_none()
        );
    }
    for (index, label) in [(0, "zero"), (1, "one")] {
        let message = by_index[&index];
        assert_eq!(message["content"], label);
        assert_eq!(message["tool_calls"][0]["id"], format!("call-{label}"));
        assert_eq!(message["tool_calls"][0]["function"]["name"], label);
        let arguments: Value = serde_json::from_str(
            message["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(arguments, serde_json::json!({(label): index}));
    }
    assert!(!wire.to_string().contains("__openai_native"));
}

#[test]
fn first_arriving_choice_one_keeps_text_tools_and_terminals_separate() {
    use crate::transform::ProtocolTransform;
    use stravia_runtime_contract::protocol::ids::OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1;

    let upstream = [
        data_sse(r#"{"id":"chat","model":"m","choices":[{"index":1,"delta":{"content":"one","tool_calls":[{"index":0,"id":"call-one","function":{"name":"one","arguments":"{\"one\":"}}]}}]}"#),
        data_sse(r#"{"choices":[{"index":0,"delta":{"content":"zero","tool_calls":[{"index":0,"id":"call-zero","function":{"name":"zero","arguments":"{\"zero\":"}}]}},{"index":1,"delta":{"content":"!","tool_calls":[{"index":0,"function":{"arguments":"1}"}}]},"finish_reason":"tool_calls"}]}"#),
        data_sse(r#"{"choices":[{"index":0,"delta":{"content":"!","tool_calls":[{"index":0,"function":{"arguments":"0}"}}]},"finish_reason":"tool_calls"}]}"#),
        data_sse("[DONE]"),
    ].concat();
    for chunk_size in [1, 7, upstream.len()] {
        let pair = ProtocolTransform::global()
            .bind(
                OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
                OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            )
            .unwrap();
        let (mut decoder, mut encoder) = pair.stream().unwrap().into_parts();
        let mut events = Vec::new();
        for bytes in upstream.as_bytes().chunks(chunk_size) {
            let deltas = decoder.decode_chunk(bytes).unwrap();
            events.extend(encoder.encode_deltas(&deltas).unwrap());
        }
        events.extend(encoder.encode_deltas(&decoder.finish().unwrap()).unwrap());
        events.extend(encoder.finish().unwrap());
        // Model a client accumulating content and tool argument bytes by both
        // candidate index and tool index, rather than merely echoing frames.
        let mut text = std::collections::BTreeMap::<u64, String>::new();
        let mut tools = std::collections::BTreeMap::<(u64, u64), (String, String, String)>::new();
        let mut terminals = std::collections::BTreeMap::new();
        let mut done = false;
        for event in events {
            assert!(!done, "no candidate bytes may follow global DONE");
            assert!(!event.data.contains("__openai_native"));
            if event.data == "[DONE]" {
                done = true;
                continue;
            }
            let frame: Value = serde_json::from_str(&event.data).unwrap();
            for choice in frame["choices"].as_array().unwrap() {
                let index = choice["index"].as_u64().unwrap();
                if let Some(content) = choice["delta"]["content"].as_str() {
                    text.entry(index).or_default().push_str(content);
                }
                if let Some(calls) = choice["delta"]["tool_calls"].as_array() {
                    for call in calls {
                        let tool = tools
                            .entry((index, call["index"].as_u64().unwrap()))
                            .or_default();
                        if let Some(id) = call["id"].as_str() {
                            tool.0.push_str(id);
                        }
                        if let Some(name) = call["function"]["name"].as_str() {
                            tool.1.push_str(name);
                        }
                        if let Some(arguments) = call["function"]["arguments"].as_str() {
                            tool.2.push_str(arguments);
                        }
                    }
                }
                if let Some(reason) = choice["finish_reason"].as_str() {
                    assert!(terminals.insert(index, reason.to_string()).is_none());
                }
            }
        }
        assert!(done);
        assert_eq!(
            text,
            std::collections::BTreeMap::from([(0, "zero!".into()), (1, "one!".into())])
        );
        assert_eq!(
            tools,
            std::collections::BTreeMap::from([
                (
                    (0, 0),
                    ("call-zero".into(), "zero".into(), r#"{"zero":0}"#.into())
                ),
                (
                    (1, 0),
                    ("call-one".into(), "one".into(), r#"{"one":1}"#.into())
                ),
            ])
        );
        assert_eq!(
            terminals,
            std::collections::BTreeMap::from([(0, "tool_calls".into()), (1, "tool_calls".into())])
        );
    }
}

#[test]
fn native_alternate_choices_do_not_bypass_invalid_reasoning_or_tool_terminal() {
    assert!(OpenAIResponseParser.parse_response_with_reasoning_field(serde_json::json!({
        "choices": [{"message": {"content": "first"}}, {"message": {"reasoning_content": 42}}]
    }), Some("reasoning_content")).is_err());
    assert!(OpenAIStreamParser::new().parse_chunk(&data_sse(r#"{"choices":[{"index":0,"delta":{"content":"first"}},{"index":1,"delta":{},"finish_reason":"tool_calls"}]}"#)).is_err());
}

#[test]
fn tool_calls_terminal_requires_a_representable_unary_call() {
    use crate::codec::openai::compatible::chat_completions::OpenAIChatCompletionsV1;
    use crate::transform::ProtocolAdapter;

    for calls in [
        serde_json::json!([]),
        serde_json::json!([{"function": {"arguments": ""}}]),
    ] {
        assert!(
            OpenAIChatCompletionsV1
                .decode_response(serde_json::json!({
                    "choices": [{"message": {"content": "answer", "reasoning_content": "thought",
                        "tool_calls": calls}, "finish_reason": "tool_calls"}]
                }))
                .is_err()
        );
    }
    let response = OpenAIChatCompletionsV1
        .decode_response(serde_json::json!({
            "choices": [{"message": {"tool_calls": [{"id": "call", "function": {
                "name": "ping", "arguments": ""
            }}]}, "finish_reason": "tool_calls"}]
        }))
        .unwrap();
    assert_eq!(response.tool_calls().next().unwrap().arguments, "");
    let response = OpenAIChatCompletionsV1
        .decode_response(serde_json::json!({
            "choices": [{"message": {"reasoning_content": "thought"}, "finish_reason": "stop"}]
        }))
        .unwrap();
    assert!(response.tool_calls().next().is_none());
    assert!(response.reasoning_items().next().is_some());
}

#[test]
fn invalid_tool_terminal_preserves_content_and_tail_usage_before_one_error() {
    use crate::codec::openai::compatible::chat_completions::OpenAIChatCompletionsV1;
    use crate::transform::ProtocolTransform;

    let upstream = [
        data_sse(r#"{"id":"chat","model":"model","choices":[{"delta":{"content":"answer<","reasoning_content":"thought"},"finish_reason":null}]}"#),
        data_sse(r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#),
        data_sse(r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#),
        data_sse(r#"{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":1,"total_tokens":11}}"#),
        data_sse("[DONE]"),
        data_sse("[DONE]"),
    ].concat();
    for chunk_size in [1, 7, upstream.len()] {
        let mut decoder = ProtocolTransform::decode_stream_with(&OpenAIChatCompletionsV1).unwrap();
        let mut deltas = Vec::new();
        for chunk in upstream.as_bytes().chunks(chunk_size) {
            deltas.extend(decoder.decode_chunk(chunk).unwrap());
        }
        deltas.extend(decoder.finish().unwrap());
        assert!(
            !deltas
                .iter()
                .any(|delta| matches!(delta, AiStreamDelta::Done { .. }))
        );
        let text: String = deltas
            .iter()
            .filter_map(|delta| match delta {
                AiStreamDelta::TextDelta(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "answer<");
        assert!(
            deltas.iter().any(
                |delta| matches!(delta, AiStreamDelta::ThinkingDelta(text) if text == "thought")
            )
        );
        let errors: Vec<_> = deltas
            .iter()
            .enumerate()
            .filter_map(|(index, delta)| match delta {
                AiStreamDelta::StreamError { error } => Some((index, error)),
                _ => None,
            })
            .collect();
        assert_eq!(errors.len(), 1);
        let (error_index, error) = errors[0];
        assert!(error.status_code.is_none());
        assert!(error.raw.is_none());
        assert!(deltas[..error_index].iter().any(|delta| matches!(delta, AiStreamDelta::Usage(usage) if usage.prompt_tokens == 10 && usage.completion_tokens == 1)));
        assert_eq!(error_index, deltas.len() - 1);
    }
}

#[test]
fn streaming_usage_revisions_preserve_unknown_fields_and_accept_partial_zero() {
    use crate::accumulator::StreamResponseAccumulator;
    use crate::codec::openai::compatible::chat_completions::OpenAIChatCompletionsV1;
    use crate::transform::ProtocolTransform;

    // Exercise both ordinary choice frames and dedicated usage tail frames.
    for choices in [
        serde_json::json!([]),
        serde_json::json!([{"delta": {"content": "ok"}, "finish_reason": null}]),
    ] {
        for reports in [
            vec![
                serde_json::json!({"prompt_tokens": 20, "completion_tokens": 7, "prompt_tokens_details": {"cached_tokens": 5}, "completion_tokens_details": {"reasoning_tokens": 2}}),
                serde_json::json!({"prompt_tokens": 20, "completion_tokens": 7}),
                serde_json::json!({"completion_tokens": 0}),
                serde_json::json!({"prompt_tokens": null}),
                serde_json::json!({"prompt_tokens_details": {"cached_tokens": 5}, "completion_tokens_details": {"reasoning_tokens": null}}),
            ],
            vec![
                serde_json::json!({"completion_tokens": 0}),
                serde_json::json!({"prompt_tokens": 20, "prompt_tokens_details": {"cached_tokens": 5}, "completion_tokens_details": {"reasoning_tokens": 2}}),
            ],
        ] {
            let mut upstream = String::new();
            for report in reports {
                upstream.push_str(&data_sse(&serde_json::json!({"id": "chat", "model": "model", "choices": choices, "usage": report}).to_string()));
            }
            upstream.push_str(&data_sse("[DONE]"));
            for chunk_size in [1, 7, upstream.len()] {
                let mut decoder =
                    ProtocolTransform::decode_stream_with(&OpenAIChatCompletionsV1).unwrap();
                let mut accumulator = StreamResponseAccumulator::default();
                let mut formatter = OpenAIStreamFormatter::new();
                let mut events = Vec::new();
                for chunk in upstream.as_bytes().chunks(chunk_size) {
                    let deltas = decoder.decode_chunk(chunk).unwrap();
                    accumulator.apply_all(&deltas);
                    events.extend(formatter.format_deltas(&deltas));
                }
                let deltas = decoder.finish().unwrap();
                accumulator.apply_all(&deltas);
                events.extend(formatter.format_deltas(&deltas));
                let wire_usage = events
                    .iter()
                    .filter_map(|event| serde_json::from_str::<Value>(&event.data).ok())
                    .find_map(|event| event.get("usage").cloned())
                    .unwrap();
                assert_eq!(wire_usage["prompt_tokens"], 20);
                assert_eq!(wire_usage["completion_tokens"], 0);
                assert_eq!(wire_usage["total_tokens"], 20);
                assert_eq!(wire_usage["prompt_tokens_details"]["cached_tokens"], 5);
                assert_eq!(
                    wire_usage["completion_tokens_details"]["reasoning_tokens"],
                    2
                );
                let response = accumulator.into_ai_response();
                assert!(response.usage.required_components_known);
                assert_eq!(response.usage.prompt_tokens, 20);
                assert_eq!(response.usage.completion_tokens, 0);
                assert_eq!(response.usage.total_tokens, 20);
                assert_eq!(response.usage.cache_read_tokens, Some(5));
                assert_eq!(response.usage.reasoning_tokens, Some(2));
                assert_eq!(response.usage.cache_creation_tokens, None);
            }
        }
    }
}

#[test]
fn streaming_optional_usage_revisions_reach_formatter_without_erasing_known_fields() {
    use crate::accumulator::StreamResponseAccumulator;
    use crate::codec::openai::compatible::chat_completions::OpenAIChatCompletionsV1;
    use crate::transform::ProtocolTransform;

    let upstream = [
        data_sse(r#"{"choices":[],"usage":{"prompt_tokens":20,"completion_tokens":7,"prompt_tokens_details":{"cached_tokens":5},"completion_tokens_details":{"reasoning_tokens":2}}}"#),
        data_sse(r#"{"choices":[],"usage":{"completion_tokens_details":{"reasoning_tokens":3}}}"#),
        data_sse(r#"{"choices":[],"usage":{"completion_tokens":0}}"#),
        data_sse(r#"{"choices":[],"usage":{"prompt_tokens_details":{"cached_tokens":0}}}"#),
        data_sse(r#"{"choices":[],"usage":{"prompt_tokens":null,"prompt_tokens_details":{"cached_tokens":null},"completion_tokens_details":{"reasoning_tokens":null}}}"#),
        data_sse("[DONE]"),
    ].concat();
    let mut decoder = ProtocolTransform::decode_stream_with(&OpenAIChatCompletionsV1).unwrap();
    let mut deltas = decoder.decode_chunk(upstream.as_bytes()).unwrap();
    deltas.extend(decoder.finish().unwrap());
    let mut accumulator = StreamResponseAccumulator::default();
    accumulator.apply_all(&deltas);
    let response = accumulator.into_ai_response();
    assert!(response.usage.required_components_known);
    assert_eq!(response.usage.prompt_tokens, 20);
    assert_eq!(response.usage.completion_tokens, 0);
    assert_eq!(response.usage.cache_read_tokens, Some(0));
    assert_eq!(response.usage.reasoning_tokens, Some(3));
    assert_eq!(response.usage.cache_creation_tokens, None);
    let events = OpenAIStreamFormatter::new().format_deltas(&deltas);
    let wire_usage = events
        .iter()
        .filter_map(|event| serde_json::from_str::<Value>(&event.data).ok())
        .find_map(|event| event.get("usage").cloned())
        .unwrap();
    assert_eq!(wire_usage["prompt_tokens"], 20);
    assert_eq!(wire_usage["completion_tokens"], 0);
    assert_eq!(wire_usage["total_tokens"], 20);
    assert_eq!(wire_usage["prompt_tokens_details"]["cached_tokens"], 0);
    assert_eq!(
        wire_usage["completion_tokens_details"]["reasoning_tokens"],
        3
    );
}

#[test]
fn streaming_optional_only_usage_does_not_invent_required_wire_counters() {
    use crate::accumulator::StreamResponseAccumulator;
    use crate::codec::openai::compatible::chat_completions::OpenAIChatCompletionsV1;
    use crate::transform::ProtocolTransform;

    for (required, known, expected_input, expected_output, expected_total) in [
        (serde_json::json!({}), false, None, None, None),
        (
            serde_json::json!({"prompt_tokens": 20}),
            false,
            Some(20),
            None,
            None,
        ),
        (
            serde_json::json!({"completion_tokens": 7}),
            false,
            None,
            Some(7),
            None,
        ),
        (
            serde_json::json!({"completion_tokens": 0}),
            false,
            None,
            None,
            None,
        ),
        (
            serde_json::json!({"prompt_tokens": 0, "completion_tokens": 0}),
            true,
            Some(0),
            Some(0),
            Some(0),
        ),
    ] {
        let upstream = [
            data_sse(r#"{"choices":[],"usage":{"prompt_tokens_details":{"cached_tokens":5},"completion_tokens_details":{"reasoning_tokens":2}}}"#),
            data_sse(&serde_json::json!({"choices": [], "usage": required}).to_string()),
            data_sse(r#"{"choices":[],"usage":{"completion_tokens_details":{"reasoning_tokens":0}}}"#),
            data_sse("[DONE]"),
        ].concat();
        let mut decoder = ProtocolTransform::decode_stream_with(&OpenAIChatCompletionsV1).unwrap();
        let mut deltas = decoder.decode_chunk(upstream.as_bytes()).unwrap();
        deltas.extend(decoder.finish().unwrap());
        let mut accumulator = StreamResponseAccumulator::default();
        accumulator.apply_all(&deltas);
        let response = accumulator.into_ai_response();
        assert_eq!(response.usage.required_components_known, known);
        assert_eq!(response.usage.cache_read_tokens, Some(5));
        assert_eq!(response.usage.reasoning_tokens, Some(0));
        assert_eq!(response.usage.cache_creation_tokens, None);
        let events = OpenAIStreamFormatter::new().format_deltas(&deltas);
        let wire_usage = events
            .iter()
            .filter_map(|event| serde_json::from_str::<Value>(&event.data).ok())
            .find_map(|event| event.get("usage").cloned())
            .unwrap();
        for (key, expected) in [
            ("prompt_tokens", expected_input),
            ("completion_tokens", expected_output),
            ("total_tokens", expected_total),
        ] {
            assert_eq!(wire_usage.get(key).cloned(), expected.map(Value::from));
        }
        assert_eq!(wire_usage["prompt_tokens_details"]["cached_tokens"], 5);
        assert_eq!(
            wire_usage["completion_tokens_details"]["reasoning_tokens"],
            0
        );
    }
}

#[test]
fn invalid_tool_terminal_at_eof_preserves_known_zero_usage_and_is_not_repeated() {
    let mut parser = OpenAIStreamParser::new();
    let mut deltas = parser.parse_chunk(&[
        data_sse(r#"{"choices":[{"delta":{"reasoning_content":"thought","tool_calls":[{"index":0,"function":{"arguments":""}}]},"finish_reason":"tool_calls"}]}"#),
        data_sse(r#"{"choices":[],"usage":{"prompt_tokens":0,"completion_tokens":0,"total_tokens":0}}"#),
    ].concat()).unwrap();
    assert!(!deltas.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::Done { .. } | AiStreamDelta::StreamError { .. }
    )));
    deltas.extend(parser.finish().unwrap());
    assert!(deltas.iter().any(|delta| matches!(delta, AiStreamDelta::Usage(usage) if usage.required_components_known && usage.prompt_tokens == 0 && usage.completion_tokens == 0)));
    assert!(matches!(
        deltas.last(),
        Some(AiStreamDelta::StreamError { .. })
    ));
    assert!(parser.finish().unwrap().is_empty());
    assert!(parser.parse_chunk(&data_sse("[DONE]")).unwrap().is_empty());
}

#[test]
fn tool_terminal_and_thinking_only_stop_remain_successful() {
    for (frames, reason) in [
        (
            vec![
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call","function":{"name":"","arguments":""}}]}}]}"#,
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"ping","arguments":""}}]},"finish_reason":"tool_calls"}]}"#,
            ],
            "tool_calls",
        ),
        (
            vec![
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call","function":{"arguments":""}}]},"finish_reason":"tool_calls"}]}"#,
            ],
            "tool_calls",
        ),
        (
            vec![
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#,
            ],
            "tool_calls",
        ),
        (
            vec![
                r#"{"choices":[{"delta":{"reasoning_content":"thought"},"finish_reason":"stop"}]}"#,
            ],
            "stop",
        ),
    ] {
        let mut parser = OpenAIStreamParser::new();
        let mut deltas = Vec::new();
        for frame in frames {
            deltas.extend(parser.parse_chunk(&data_sse(frame)).unwrap());
        }
        deltas.extend(parser.parse_chunk(&data_sse("[DONE]")).unwrap());
        deltas.extend(parser.finish().unwrap());
        assert!(deltas.iter().any(
            |delta| matches!(delta, AiStreamDelta::Done { stop_reason } if stop_reason == reason)
        ));
        assert!(
            !deltas
                .iter()
                .any(|delta| matches!(delta, AiStreamDelta::StreamError { .. }))
        );
    }
}

#[test]
fn configured_reasoning_field_stream_replays_only_the_selected_text() {
    use crate::accumulator::StreamResponseAccumulator;
    use crate::codec::openai::compatible::chat_completions::OpenAIChatCompletionsV1;
    use crate::transform::{ProtocolAdapter, ProtocolTransform};

    let adapter = OpenAIChatCompletionsV1::with_response_reasoning_field("analysis_text");
    let mut decoder = ProtocolTransform::decode_stream_with(&adapter).unwrap();
    let upstream = [
        data_sse(r#"{"id":"chatcmpl-selected","model":"model","choices":[{"delta":{"role":"assistant","analysis_text":null,"reasoning_content":"ignore legacy"},"finish_reason":null}]}"#),
        data_sse(r#"{"choices":[{"delta":{"analysis_text":"  actual "},"finish_reason":null}]}"#),
        data_sse(r#"{"choices":[{"delta":{"analysis_text":"thought\n","reasoning":"ignore alternative","content":"answer"},"finish_reason":null}]}"#),
        data_sse(r#"{"choices":[{"delta":{"analysis_text":""},"finish_reason":"stop"}]}"#),
        data_sse("[DONE]"),
    ].concat();
    let mut accumulator = StreamResponseAccumulator::default();
    let mut thinking_deltas = String::new();
    for bytes in upstream.as_bytes().chunks(7) {
        let deltas = decoder.decode_chunk(bytes).unwrap();
        for delta in &deltas {
            if let AiStreamDelta::ThinkingDelta(text) = delta {
                thinking_deltas.push_str(text);
            }
        }
        accumulator.apply_all(&deltas);
    }
    accumulator.apply_all(&decoder.finish().unwrap());
    assert_eq!(thinking_deltas, "  actual thought\n");
    let response = accumulator.into_ai_response();
    let public = OpenAIChatCompletionsV1.encode_response(&response);
    assert_eq!(
        public["choices"][0]["message"]["reasoning_content"],
        "  actual thought\n"
    );
    assert_eq!(public["choices"][0]["message"]["content"], "answer");
    let history = client_history_output_item(&response);
    let request = stravia_runtime_contract::protocol::ir::AiRequest::new("model", vec![history]);
    let (wire, _) = OpenAIChatCompletionsV1.encode_request(request).unwrap();
    assert_eq!(
        wire["messages"][0]["reasoning_content"],
        "  actual thought\n"
    );
}

#[test]
fn configured_reasoning_field_keeps_missing_null_and_empty_distinct() {
    use crate::codec::openai::compatible::chat_completions::OpenAIChatCompletionsV1;
    use crate::transform::ProtocolAdapter;

    let adapter = OpenAIChatCompletionsV1::with_response_reasoning_field("analysis_text");
    for field in [None, Some(Value::Null), Some(serde_json::json!(""))] {
        let mut message = serde_json::json!({
            "role": "assistant",
            "content": "answer",
            "reasoning_content": "do not read this unselected field"
        });
        if let Some(value) = &field {
            message["analysis_text"] = value.clone();
        }
        let response = adapter
            .decode_response(serde_json::json!({
                "id": "chatcmpl-selected-empty",
                "model": "model",
                "choices": [{"message": message, "finish_reason": "stop"}]
            }))
            .unwrap();
        assert!(response.reasoning_items().next().is_none());
        let public = OpenAIChatCompletionsV1.encode_response(&response);
        assert_eq!(
            public["choices"][0]["message"].get("reasoning_content"),
            field.as_ref()
        );
        assert_eq!(public["choices"][0]["message"]["content"], "answer");
    }
}

#[test]
fn configured_reasoning_field_rejects_structured_values_in_unary_and_streaming_responses() {
    use crate::codec::openai::compatible::chat_completions::OpenAIChatCompletionsV1;
    use crate::transform::{ProtocolAdapter, ProtocolTransform};

    let adapter = OpenAIChatCompletionsV1::with_response_reasoning_field("analysis_text");
    adapter
        .decode_response(serde_json::json!({
            "id": "chatcmpl-invalid-selected",
            "model": "model",
            "choices": [{
                "message": {"role": "assistant", "analysis_text": {"text": "not a string"}},
                "finish_reason": "stop"
            }]
        }))
        .expect_err("a configured string field must not silently discard structured reasoning");
    let mut decoder = ProtocolTransform::decode_stream_with(&adapter).unwrap();
    decoder
        .decode_chunk(data_sse(r#"{"id":"chatcmpl-invalid-selected","model":"model","choices":[{"delta":{"analysis_text":{"text":"not a string"}},"finish_reason":null}]}"#).as_bytes())
        .expect_err("streaming must enforce the same configured string carrier");
}

#[test]
fn explicit_empty_reasoning_survives_response_history_and_request() {
    use crate::codec::open_responses::adapter::OpenResponses20260424;
    use crate::codec::openai::compatible::chat_completions::OpenAIChatCompletionsV1;
    use crate::transform::ProtocolAdapter;

    let response = OpenAIChatCompletionsV1
        .decode_response(serde_json::json!({
            "id": "chatcmpl-empty-reasoning",
            "model": "model",
            "choices": [{
                "message": {"role": "assistant", "content": "OK", "reasoning": ""},
                "finish_reason": "stop"
            }]
        }))
        .unwrap();
    assert!(response.reasoning_items().next().is_none());
    let formatted = OpenAIChatCompletionsV1.encode_response(&response);
    let request = OpenAIChatCompletionsV1
        .decode_request(serde_json::json!({
            "model": "model",
            "messages": [
                {"role": "user", "content": "Reply OK."},
                formatted["choices"][0]["message"].clone(),
                {"role": "user", "content": "Continue."}
            ]
        }))
        .unwrap();
    let (wire, _) = OpenAIChatCompletionsV1.encode_request(request).unwrap();
    assert_eq!(
        wire["messages"][1].get("reasoning_content"),
        Some(&serde_json::json!("")),
        "明确为空的推理字段必须能被客户端保存并回传"
    );
    let responses = OpenResponses20260424.encode_response(&response);
    assert_eq!(
        responses["output"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["message"]
    );
}

#[test]
fn missing_and_null_reasoning_remain_distinct_in_client_history() {
    use crate::codec::openai::compatible::chat_completions::OpenAIChatCompletionsV1;
    use crate::transform::ProtocolAdapter;

    for (extra, expected) in [
        (serde_json::json!({}), None),
        (
            serde_json::json!({"reasoning_content": null}),
            Some(Value::Null),
        ),
    ] {
        let mut message = serde_json::json!({"role": "assistant", "content": "OK"});
        message
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let response = OpenAIChatCompletionsV1
            .decode_response(serde_json::json!({
                "id": "chatcmpl-nullable",
                "model": "model",
                "choices": [{"message": message, "finish_reason": "stop"}]
            }))
            .unwrap();
        assert!(response.reasoning_items().next().is_none());
        let formatted = OpenAIChatCompletionsV1.encode_response(&response);
        assert_eq!(
            formatted["choices"][0]["message"].get("reasoning_content"),
            expected.as_ref()
        );
        let history = client_history_output_item(&response);
        let request =
            stravia_runtime_contract::protocol::ir::AiRequest::new("model", vec![history]);
        let (wire, _) = OpenAIChatCompletionsV1.encode_request(request).unwrap();
        assert_eq!(
            wire["messages"][0].get("reasoning_content"),
            expected.as_ref()
        );
    }
}

#[test]
fn explicit_empty_reasoning_survives_tool_only_response_history() {
    use crate::codec::openai::compatible::chat_completions::OpenAIChatCompletionsV1;
    use crate::transform::ProtocolAdapter;

    let response = OpenAIChatCompletionsV1
        .decode_response(serde_json::json!({
            "id": "chatcmpl-empty-tool",
            "model": "model",
            "choices": [{
                "message": {
                    "role": "assistant", "content": null, "reasoning_content": "",
                    "tool_calls": [{
                        "id": "call_echo", "type": "function",
                        "function": {"name": "echo", "arguments": "{\"value\":\"OK\"}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        }))
        .unwrap();
    assert!(response.reasoning_items().next().is_none());
    let history = client_history_output_item(&response);
    let mut request =
        stravia_runtime_contract::protocol::ir::AiRequest::new("model", vec![history]);
    request.items.push(
        OpenAIChatCompletionsV1
            .decode_request(serde_json::json!({
                "model": "model",
                "messages": [{"role": "tool", "tool_call_id": "call_echo", "content": "OK"}]
            }))
            .unwrap()
            .items
            .remove(0),
    );
    let (wire, _) = OpenAIChatCompletionsV1.encode_request(request).unwrap();
    assert_eq!(wire["messages"][0]["reasoning_content"], "");
    assert_eq!(wire["messages"][0]["tool_calls"][0]["id"], "call_echo");
    assert_eq!(wire["messages"][1]["tool_call_id"], "call_echo");
}

#[test]
fn explicit_reasoning_field_keeps_a_legitimate_empty_assistant_message() {
    use crate::codec::openai::compatible::chat_completions::OpenAIChatCompletionsV1;
    use crate::transform::ProtocolAdapter;

    let request = OpenAIChatCompletionsV1
        .decode_request(serde_json::json!({
            "model": "model",
            "messages": [
                {"role": "user", "content": "Continue."},
                {"role": "assistant", "content": "", "reasoning_content": ""},
                {"role": "user", "content": "Finish."}
            ]
        }))
        .unwrap();
    let (wire, _) = OpenAIChatCompletionsV1.encode_request(request).unwrap();
    assert_eq!(wire["messages"][1]["role"], "assistant");
    assert_eq!(wire["messages"][1]["content"], "");
    assert_eq!(
        wire["messages"][1].get("reasoning_content"),
        Some(&serde_json::json!(""))
    );
    assert_eq!(wire["messages"][2]["role"], "user");
}

#[test]
fn chunked_empty_reasoning_stream_preserves_the_replayable_field() {
    use crate::accumulator::StreamResponseAccumulator;
    use crate::codec::openai::compatible::chat_completions::OpenAIChatCompletionsV1;
    use crate::transform::{ProtocolAdapter, ProtocolTransform};
    use stravia_runtime_contract::protocol::ids::OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1;

    let pair = ProtocolTransform::global()
        .bind(
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        )
        .unwrap();
    let (mut decoder, mut encoder) = pair.stream().unwrap().into_parts();
    let upstream = [
        data_sse(r#"{"id":"chatcmpl-empty-stream","model":"model","choices":[{"delta":{"role":"assistant","reasoning":""},"finish_reason":null}]}"#),
        data_sse(r#"{"choices":[{"delta":{"content":"OK"},"finish_reason":null}]}"#),
        data_sse(r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#),
        data_sse("[DONE]"),
    ].concat();
    let mut accumulator = StreamResponseAccumulator::default();
    let mut public_events = Vec::new();
    for bytes in upstream.as_bytes().chunks(7) {
        let deltas = decoder.decode_chunk(bytes).unwrap();
        accumulator.apply_all(&deltas);
        public_events.extend(encoder.encode_deltas(&deltas).unwrap());
    }
    let deltas = decoder.finish().unwrap();
    accumulator.apply_all(&deltas);
    public_events.extend(encoder.encode_deltas(&deltas).unwrap());
    public_events.extend(encoder.finish().unwrap());
    let explicit_field = public_events
        .iter()
        .filter_map(|event| serde_json::from_str::<Value>(&event.data).ok())
        .find_map(|event| event.pointer("/choices/0/delta/reasoning_content").cloned());
    assert_eq!(explicit_field, Some(serde_json::json!("")));
    let response = accumulator.into_ai_response();
    assert!(response.reasoning_items().next().is_none());
    let history = client_history_output_item(&response);
    let request = stravia_runtime_contract::protocol::ir::AiRequest::new("model", vec![history]);
    let (wire, _) = OpenAIChatCompletionsV1.encode_request(request).unwrap();
    assert_eq!(wire["messages"][0]["reasoning_content"], "");
}

#[test]
fn actual_stream_reasoning_takes_precedence_over_an_initial_null_field() {
    use crate::accumulator::StreamResponseAccumulator;
    use crate::codec::openai::compatible::chat_completions::OpenAIChatCompletionsV1;
    use crate::transform::{ProtocolAdapter, ProtocolTransform};
    use stravia_runtime_contract::protocol::ids::OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1;

    let pair = ProtocolTransform::global()
        .bind(
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        )
        .unwrap();
    let (mut decoder, mut encoder) = pair.stream().unwrap().into_parts();
    let upstream = [
        data_sse(r#"{"id":"chatcmpl-real-stream","model":"model","choices":[{"delta":{"role":"assistant","reasoning":null},"finish_reason":null}]}"#),
        data_sse(r#"{"choices":[{"delta":{"reasoning_content":"  actual thought\n"},"finish_reason":null}]}"#),
        data_sse(r#"{"choices":[{"delta":{"reasoning_content":""},"finish_reason":null}]}"#),
        data_sse(r#"{"choices":[{"delta":{"reasoning_content":null,"content":"OK"},"finish_reason":"stop"}]}"#),
        data_sse("[DONE]"),
    ].concat();
    let mut accumulator = StreamResponseAccumulator::default();
    let deltas = decoder.decode_chunk(upstream.as_bytes()).unwrap();
    let live_fields = encoder
        .encode_deltas(&deltas)
        .unwrap()
        .into_iter()
        .filter_map(|event| serde_json::from_str::<Value>(&event.data).ok())
        .filter_map(|event| {
            event["choices"][0]["delta"]
                .get("reasoning_content")
                .cloned()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        live_fields,
        vec![Value::Null, serde_json::json!("  actual thought\n")]
    );
    accumulator.apply_all(&deltas);
    accumulator.apply_all(&decoder.finish().unwrap());
    let response = accumulator.into_ai_response();
    let formatted = OpenAIChatCompletionsV1.encode_response(&response);
    assert_eq!(
        formatted["choices"][0]["message"]["reasoning_content"],
        "  actual thought\n"
    );
    let history = client_history_output_item(&response);
    let request = stravia_runtime_contract::protocol::ir::AiRequest::new("model", vec![history]);
    let (wire, _) = OpenAIChatCompletionsV1.encode_request(request).unwrap();
    assert_eq!(
        wire["messages"][0]["reasoning_content"],
        "  actual thought\n"
    );
}

#[test]
fn client_history_normalizer_keeps_public_reasoning_unsigned_and_native_thinking_signed() {
    use crate::codec::anthropic::messages::stream::normalize_client_history_item;
    use stravia_runtime_contract::protocol::ir::AiItem;

    let mut reasoning = AiItem::reasoning(
        vec!["Public summary".to_string()],
        vec!["Public detail".to_string()],
        Some("responses-cipher-not-an-anthropic-signature".to_string()),
    );
    normalize_client_history_item(&mut reasoning);
    let (text, signature) = reasoning.thinking_ref().expect("public Thinking history");
    assert!(text.contains("Public summary"));
    assert!(text.contains("Public detail"));
    assert_eq!(
        signature, None,
        "Responses cipher is not an Anthropic signature"
    );
    assert!(!text.contains("responses-cipher-not-an-anthropic-signature"));

    let mut native = AiItem::thinking("Native thinking", Some("native-signature".to_string()));
    normalize_client_history_item(&mut native);
    assert_eq!(
        native.thinking_ref(),
        Some(("Native thinking", Some("native-signature")))
    );
}

#[test]
fn formatters_emit_cached_prompt_token_details() {
    let mut response = AiResponse::new("chatcmpl-cache", "model");
    response.usage = Usage {
        prompt_tokens: 100,
        completion_tokens: 20,
        required_components_known: true,
        cache_read_tokens: Some(80),
        cache_creation_tokens: Some(10),
        reasoning_tokens: Some(0),
        ..Usage::default()
    };
    let formatted = OpenAIResponseFormatter.format_response(&response);
    assert_eq!(formatted["usage"]["prompt_tokens"], 100);
    assert_eq!(
        formatted["usage"]["completion_tokens_details"]["reasoning_tokens"],
        0
    );
    assert_eq!(
        formatted["usage"]["prompt_tokens_details"]["cached_tokens"],
        80
    );
    assert!(
        formatted["usage"]["prompt_tokens_details"]
            .get("cache_creation_tokens")
            .is_none()
    );

    let mut formatter = OpenAIStreamFormatter::new();
    let events = formatter.format_deltas(&[
        AiStreamDelta::Usage(response.usage),
        AiStreamDelta::Done {
            stop_reason: "stop".into(),
        },
    ]);
    let terminal: Value = serde_json::from_str(&events[0].data).unwrap();
    assert_eq!(terminal["usage"]["prompt_tokens"], 100);
    assert_eq!(
        terminal["usage"]["completion_tokens_details"]["reasoning_tokens"],
        0
    );
    assert_eq!(
        terminal["usage"]["prompt_tokens_details"]["cached_tokens"],
        80
    );
}

fn data_sse(json: &str) -> String {
    format!("data: {json}\n\n")
}

#[test]
fn stream_formatter_encodes_canonical_stream_error() {
    let mut formatter = OpenAIStreamFormatter::new();
    let events = formatter.format_deltas(&[AiStreamDelta::StreamError {
        error: stravia_runtime_contract::protocol::ir::AiError::new(
            stravia_runtime_contract::protocol::ir::AiErrorKind::StreamMidError,
            "stream aborted",
        ),
    }]);

    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event, None);
    let body: Value = serde_json::from_str(&events[0].data).expect("error JSON");
    assert_eq!(body["error"]["type"], "stream_mid_error");
    assert_eq!(body["error"]["message"], "stream aborted");
}

#[test]
fn stream_formatter_preserves_platform_redaction_error_codes_and_non_retryable() {
    use stravia_runtime_contract::protocol::ir::{AiError, AiErrorKind};
    use stravia_runtime_contract::redaction::{
        PLATFORM_REDACTION_ERROR_MARKER, platform_redaction_stream_error_raw,
    };

    let cases = [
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
    ];

    for (kind, status, code) in cases {
        let mut formatter = OpenAIStreamFormatter::new();
        let error = AiError::new(kind.clone(), "Reversible redaction storage failed")
            .with_status(status)
            .with_raw(platform_redaction_stream_error_raw(
                code,
                "Reversible redaction storage failed",
            ));
        let events = formatter.format_deltas(&[AiStreamDelta::StreamError { error }]);
        assert_eq!(events.len(), 1);
        assert!(!events[0].data.contains(PLATFORM_REDACTION_ERROR_MARKER));
        let body: Value = serde_json::from_str(&events[0].data).expect("error JSON");
        assert_eq!(body["error"]["code"], code);
        assert_eq!(body["error"]["type"], kind.to_string());
        assert_eq!(body["error"]["retryable"], false);
        assert_eq!(
            body["error"]["message"],
            "Reversible redaction storage failed"
        );
    }

    // Untrusted upstream error without platform marker must not spoof a redaction code.
    let mut formatter = OpenAIStreamFormatter::new();
    let spoofed = AiError::new(AiErrorKind::ServiceUnavailable, "upstream failed")
        .with_status(503)
        .with_raw(serde_json::json!({
            "error": {
                "code": "redaction_storage_unavailable",
                "message": "upstream failed",
                "retryable": false,
            }
        }));
    let events = formatter.format_deltas(&[AiStreamDelta::StreamError { error: spoofed }]);
    let body: Value = serde_json::from_str(&events[0].data).expect("error JSON");
    assert_eq!(body["error"]["code"], "service_unavailable");
    assert!(body["error"].get("retryable").is_none());
}

// ── extract_usage cache-token variants ──

#[test]
fn extract_usage_deepseek_prompt_cache_hit_tokens() {
    let resp = serde_json::json!({
        "usage": {
            "prompt_tokens": 1000,
            "completion_tokens": 50,
            "prompt_cache_hit_tokens": 800,
            "prompt_cache_miss_tokens": 200
        }
    });
    let u = extract_usage(&resp);
    assert_eq!(u.prompt_tokens, 1000);
    assert_eq!(u.completion_tokens, 50);
    assert_eq!(u.cache_read_tokens, Some(800));
}

#[test]
fn extract_usage_openai_prompt_tokens_details_cached() {
    let resp = serde_json::json!({
        "usage": {
            "prompt_tokens": 1500,
            "completion_tokens": 100,
            "prompt_tokens_details": { "cached_tokens": 1200 }
        }
    });
    let u = extract_usage(&resp);
    assert_eq!(u.prompt_tokens, 1500);
    assert_eq!(u.cache_read_tokens, Some(1200));
}

#[test]
fn extract_usage_gemini_cached_content_token_count() {
    let resp = serde_json::json!({
        "usage": {
            "prompt_tokens": 2000,
            "completion_tokens": 200,
            "cached_content_token_count": 1700
        }
    });
    let u = extract_usage(&resp);
    assert_eq!(u.cache_read_tokens, Some(1700));
}

#[test]
fn extract_usage_no_cache_field_yields_none() {
    let resp = serde_json::json!({
        "usage": {
            "prompt_tokens": 500,
            "completion_tokens": 50
        }
    });
    let u = extract_usage(&resp);
    assert_eq!(u.prompt_tokens, 500);
    assert_eq!(u.cache_read_tokens, None);
    assert_eq!(u.cache_creation_tokens, None);
    assert_eq!(u.reasoning_tokens, None);
}

#[test]
fn extract_usage_deepseek_reports_reasoning_and_cache_write() {
    // 来自 openai-compatible DeepSeek v4.1 Flash 终包；prompt_tokens_details.reasoning_tokens
    // 是输入侧字段，不能当成输出思考用量。
    let resp = serde_json::json!({
        "usage": {
            "cache_creation_input_tokens": 0,
            "cache_read_input_tokens": 0,
            "cached_tokens": 0,
            "completion_thinking_tokens": 251,
            "completion_tokens": 264,
            "completion_tokens_details": {
                "accepted_prediction_tokens": 0,
                "audio_tokens": 0,
                "cached_tokens": 0,
                "reasoning_tokens": 251,
                "rejected_prediction_tokens": 0
            },
            "prompt_cache_hit_tokens": 0,
            "prompt_cache_miss_tokens": 531,
            "prompt_cache_write_tokens": 0,
            "prompt_tokens": 531,
            "prompt_tokens_details": {
                "accepted_prediction_tokens": 0,
                "audio_tokens": 0,
                "cached_tokens": 0,
                "reasoning_tokens": 0,
                "rejected_prediction_tokens": 0
            },
            "total_tokens": 795
        }
    });
    let u = extract_usage(&resp);
    assert_eq!(u.prompt_tokens, 531);
    assert_eq!(u.completion_tokens, 264);
    assert_eq!(u.total_tokens, 795);
    assert_eq!(u.cache_read_tokens, Some(0));
    assert_eq!(u.cache_creation_tokens, Some(0));
    assert_eq!(u.reasoning_tokens, Some(251));
}

#[test]
fn extract_usage_openai_completion_tokens_details_reasoning() {
    let resp = serde_json::json!({
        "usage": {
            "prompt_tokens": 10,
            "completion_tokens": 20,
            "completion_tokens_details": { "reasoning_tokens": 7 }
        }
    });
    let u = extract_usage(&resp);
    assert_eq!(u.reasoning_tokens, Some(7));
    assert_eq!(u.cache_creation_tokens, None);
}

// ── OpenAIResponseParser ──

#[test]
fn test_parse_response_basic() {
    let resp = serde_json::json!({
        "id": "chatcmpl-1",
        "model": "gpt-4o",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7}
    });
    let r = OpenAIResponseParser.parse_response(resp).unwrap();
    assert_eq!(r.output_text(), "hi");
    assert_eq!(r.stop_reason.as_deref(), Some("stop"));
    assert_eq!(r.usage.prompt_tokens, 5);
    assert_eq!(r.usage.completion_tokens, 2);
}

#[test]
fn test_parse_response_unwraps_gateway_envelope() {
    // ClinePass (api.cline.bot) wraps non-streaming completions in
    // `{"success": true, "data": {…completion…}}`.
    let resp = serde_json::json!({
        "data": {
            "id": "chatcmpl-env",
            "model": "cline-pass/deepseek-v4.1-flash",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "enveloped answer"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 2523, "completion_tokens": 83, "total_tokens": 2606}
        },
        "success": true
    });
    let r = OpenAIResponseParser.parse_response(resp).unwrap();
    assert_eq!(r.output_text(), "enveloped answer");
    assert_eq!(r.stop_reason.as_deref(), Some("stop"));
    assert_eq!(r.usage.prompt_tokens, 2523);
    assert_eq!(r.usage.completion_tokens, 83);
}

#[test]
fn test_parse_response_envelope_failure_is_error() {
    let resp = serde_json::json!({
        "success": false,
        "error": {"message": "model unavailable"}
    });
    let err = OpenAIResponseParser.parse_response(resp).unwrap_err();
    assert!(err.to_string().contains("model unavailable"), "{err}");
}

#[test]
fn test_parse_response_with_reasoning_content() {
    let resp = serde_json::json!({
        "id": "chatcmpl-2",
        "model": "deepseek-r1",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": "answer",
                "reasoning_content": "my reasoning"
            },
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
    });
    let r = OpenAIResponseParser.parse_response(resp).unwrap();
    assert_eq!(r.output_text(), "answer");
    assert_eq!(
        r.reasoning_items().next().map(|(text, _)| text),
        Some("my reasoning")
    );
}

// ── OpenAIStreamParser – tool call streaming ──

#[test]
fn chat_tool_indices_are_dense_and_stable_across_interleaved_fragments() {
    let mut formatter = OpenAIStreamFormatter::new();
    let start = |index, name: &str| AiStreamDelta::ToolCallStart {
        index,
        id: format!("call_{name}"),
        name: name.into(),
        format: Default::default(),
    };
    let fragment = |index, arguments: &str| AiStreamDelta::ToolCallDelta {
        index,
        arguments: arguments.into(),
    };
    let mut events = formatter.format_deltas(&[
        AiStreamDelta::ThinkingDelta("plan".into()),
        start(7, "read"),
        fragment(7, "{"),
        start(2, "list"),
    ]);
    events.extend(formatter.format_deltas(&[fragment(2, "{}"), fragment(7, "}")]));
    let calls = events
        .iter()
        .filter_map(|event| {
            let chunk: Value = serde_json::from_str(&event.data).unwrap();
            let call = chunk.pointer("/choices/0/delta/tool_calls/0")?;
            Some((
                call["index"].as_u64().unwrap(),
                call["function"]["arguments"].as_str().unwrap().to_owned(),
            ))
        })
        .collect::<Vec<_>>();
    assert_eq!(
        calls,
        [(0, ""), (0, "{"), (1, ""), (1, "{}"), (0, "}")]
            .map(|(index, text)| (index, text.to_owned()))
    );
}

#[test]
fn test_stream_tool_call_fragments() {
    // First chunk carries id + name with empty arguments.
    // Subsequent chunks carry only argument fragments (no id).
    let chunks = [
            data_sse(r#"{"id":"chatcmpl-1","model":"gpt-4o","choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":null}]}"#),
            data_sse(r#"{"id":"chatcmpl-1","model":"gpt-4o","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_abc","type":"function","function":{"name":"get_weather","arguments":""}}]},"finish_reason":null}]}"#),
            data_sse(r#"{"id":"chatcmpl-1","model":"gpt-4o","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"cit"}}]},"finish_reason":null}]}"#),
            data_sse(r#"{"id":"chatcmpl-1","model":"gpt-4o","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"y\":\"Paris\"}"}}]},"finish_reason":null}]}"#),
            data_sse(r#"{"id":"chatcmpl-1","model":"gpt-4o","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#),
            data_sse("[DONE]"),
        ]
        .concat();

    let mut parser = OpenAIStreamParser::new();
    let deltas = parser.parse_chunk(&chunks).unwrap();

    let has_tool_start = deltas
            .iter()
            .any(|d| matches!(d, AiStreamDelta::ToolCallStart { id, name, .. } if id == "call_abc" && name == "get_weather"));
    assert!(
        has_tool_start,
        "expected ToolCallStart with id+name, got: {deltas:?}"
    );

    let args: String = deltas
        .iter()
        .filter_map(|d| {
            if let AiStreamDelta::ToolCallDelta { arguments, .. } = d {
                Some(arguments.as_str())
            } else {
                None
            }
        })
        .collect();
    assert!(
        args.contains("Paris"),
        "tool call arguments fragments not accumulated: {args}"
    );
}

#[test]
fn empty_name_continuations_stay_one_tool_call() {
    // DeepSeek 兼容网关会在同一 index 的续包里重复 "name":""，这不是新的 tool call。
    let chunks = [
            data_sse(r#"{"id":"chatcmpl-ds","model":"deepseek-v4.1-flash","choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":null}]}"#),
            data_sse(r#"{"id":"chatcmpl-ds","model":"deepseek-v4.1-flash","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_00_read","type":"function","function":{"name":"read","arguments":""}}]},"finish_reason":null}]}"#),
            data_sse(r#"{"id":"chatcmpl-ds","model":"deepseek-v4.1-flash","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{","name":""}}]},"finish_reason":null}]}"#),
            data_sse(r#"{"id":"chatcmpl-ds","model":"deepseek-v4.1-flash","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"path\"","name":""}}]},"finish_reason":null}]}"#),
            data_sse(r#"{"id":"chatcmpl-ds","model":"deepseek-v4.1-flash","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":":\".\"}","name":""}}]},"finish_reason":null}]}"#),
            data_sse(r#"{"id":"chatcmpl-ds","model":"deepseek-v4.1-flash","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#),
            data_sse("[DONE]"),
        ]
        .concat();

    let mut parser = OpenAIStreamParser::new();
    let deltas = parser.parse_chunk(&chunks).unwrap();

    let starts: Vec<_> = deltas
        .iter()
        .filter_map(|delta| match delta {
            AiStreamDelta::ToolCallStart {
                index, id, name, ..
            } => Some((*index, id.as_str(), name.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        starts,
        vec![(0, "call_00_read", "read")],
        "empty name continuations must not start new tool calls: {deltas:?}"
    );

    let args: String = deltas
        .iter()
        .filter_map(|delta| match delta {
            AiStreamDelta::ToolCallDelta {
                index: 0,
                arguments,
            } => Some(arguments.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(args, r#"{"path":"."}"#);
}

#[test]
fn test_stream_think_tags_across_chunks() {
    // <think> and </think> may span chunk boundaries.
    let chunks = [
            data_sse(r#"{"id":"chatcmpl-2","model":"qwen3","choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":null}]}"#),
            data_sse(r#"{"id":"chatcmpl-2","model":"qwen3","choices":[{"index":0,"delta":{"content":"<think>rea"},"finish_reason":null}]}"#),
            data_sse(r#"{"id":"chatcmpl-2","model":"qwen3","choices":[{"index":0,"delta":{"content":"soning</think>answer"},"finish_reason":null}]}"#),
            data_sse(r#"{"id":"chatcmpl-2","model":"qwen3","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#),
            data_sse("[DONE]"),
        ]
        .concat();

    let mut parser = OpenAIStreamParser::new();
    let mut deltas = parser.parse_chunk(&chunks).unwrap();
    deltas.extend(parser.finish().unwrap());

    let reasoning: Vec<_> = deltas
        .iter()
        .filter_map(|d| {
            if let AiStreamDelta::ThinkingDelta(t) = d {
                Some(t.as_str())
            } else {
                None
            }
        })
        .collect();
    let full_reasoning = reasoning.concat();
    assert!(
        full_reasoning.contains("reasoning"),
        "expected reasoning content in ThinkingDelta, got: {full_reasoning}"
    );

    let text: Vec<_> = deltas
        .iter()
        .filter_map(|d| {
            if let AiStreamDelta::TextDelta(t) = d {
                Some(t.as_str())
            } else {
                None
            }
        })
        .collect();
    assert!(
        text.iter().any(|t| t.contains("answer")),
        "expected 'answer' in TextDelta, got: {text:?}"
    );
}

#[test]
fn test_stream_no_think_tags() {
    let chunks = [
            data_sse(r#"{"id":"chatcmpl-3","model":"gpt-4o","choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":null}]}"#),
            data_sse(r#"{"id":"chatcmpl-3","model":"gpt-4o","choices":[{"index":0,"delta":{"content":"hello"},"finish_reason":null}]}"#),
            data_sse(r#"{"id":"chatcmpl-3","model":"gpt-4o","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#),
            data_sse("[DONE]"),
        ]
        .concat();

    let mut parser = OpenAIStreamParser::new();
    let mut deltas = parser.parse_chunk(&chunks).unwrap();
    deltas.extend(parser.finish().unwrap());

    let has_text = deltas
        .iter()
        .any(|d| matches!(d, AiStreamDelta::TextDelta(t) if t.contains("hello")));
    let has_reasoning = deltas
        .iter()
        .any(|d| matches!(d, AiStreamDelta::ThinkingDelta(_)));
    assert!(has_text, "expected TextDelta('hello'), got: {deltas:?}");
    assert!(
        !has_reasoning,
        "should not have ThinkingDelta when no think tags, got: {deltas:?}"
    );
}
#[test]
fn test_extract_reasoning_mlx_field_name() {
    // mlx-lm uses "reasoning" instead of "reasoning_content".
    // Both field names must produce a reasoning delta.
    let msg =
        serde_json::json!({"role": "assistant", "content": "answer", "reasoning": "my reasoning"});
    let extracted = extract_reasoning_from_message(&msg);
    assert_eq!(
        extracted.as_deref(),
        Some("my reasoning"),
        "extract_reasoning_from_message must accept 'reasoning' field name (mlx-lm compat)"
    );
}

#[test]
fn test_parse_response_with_reasoning_field() {
    // Non-streaming response from mlx-lm: message has "reasoning" not "reasoning_content".
    let resp = serde_json::json!({
        "id": "chatcmpl-mlx",
        "model": "qwen3-35b",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": "final answer",
                "reasoning": "step by step thinking"
            },
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
    });
    let r = OpenAIResponseParser.parse_response(resp).unwrap();
    assert_eq!(r.output_text(), "final answer");
    assert_eq!(
        r.reasoning_items().next().map(|(text, _)| text),
        Some("step by step thinking"),
        "parse_response must extract reasoning from 'reasoning' field (mlx-lm compat)"
    );
}

#[test]
fn test_format_response_includes_reasoning_content() {
    // The response formatter must emit reasoning_content when it is present.
    let mut internal = AiResponse::new("chatcmpl-test", "qwen3");
    internal.push_output_text("visible text".to_string());
    internal.push_reasoning("hidden chain of thought", None);
    internal.stop_reason = Some("stop".to_string());
    internal.usage = Usage {
        prompt_tokens: 10,
        completion_tokens: 5,
        ..Usage::default()
    };
    let formatted = OpenAIResponseFormatter.format_response(&internal);
    let msg = &formatted["choices"][0]["message"];
    assert_eq!(msg["content"].as_str(), Some("visible text"));
    assert_eq!(
        msg["reasoning_content"].as_str(),
        Some("hidden chain of thought"),
        "format_response must include reasoning_content in the message"
    );
}

#[test]
fn test_stream_reasoning_field_from_mlx() {
    // Streaming SSE chunks from mlx-lm use "reasoning" in the delta.
    let chunks = [
            data_sse(r#"{"id":"chatcmpl-mlx","model":"qwen3","choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":null}]}"#),
            data_sse(r#"{"id":"chatcmpl-mlx","model":"qwen3","choices":[{"index":0,"delta":{"content":"final ","reasoning":"thinking"},"finish_reason":null}]}"#),
            data_sse(r#"{"id":"chatcmpl-mlx","model":"qwen3","choices":[{"index":0,"delta":{"content":"answer","reasoning":" done"},"finish_reason":null}]}"#),
            data_sse(r#"{"id":"chatcmpl-mlx","model":"qwen3","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#),
            data_sse("[DONE]"),
        ]
        .concat();

    let mut parser = OpenAIStreamParser::new();
    let mut deltas = parser.parse_chunk(&chunks).unwrap();
    deltas.extend(parser.finish().unwrap());

    let reasoning: String = deltas
        .iter()
        .filter_map(|d| {
            if let AiStreamDelta::ThinkingDelta(t) = d {
                Some(t.as_str())
            } else {
                None
            }
        })
        .collect();
    assert!(
        reasoning.contains("thinking"),
        "expected 'thinking' in ThinkingDelta, got: {reasoning}"
    );
    assert!(
        reasoning.contains("done"),
        "expected 'done' in ThinkingDelta, got: {reasoning}"
    );

    let text: String = deltas
        .iter()
        .filter_map(|d| {
            if let AiStreamDelta::TextDelta(t) = d {
                Some(t.as_str())
            } else {
                None
            }
        })
        .collect();
    assert!(
        text.contains("final answer"),
        "expected 'final answer' in TextDelta, got: {text:?}"
    );
}

#[test]
fn test_stream_finish_reason_empty_string_ignored() {
    let chunks = [
            data_sse(r#"{"id":"chatcmpl-zh","model":"claude-opus-4p7","choices":[{"index":0,"delta":{"role":"assistant","content":""},"finish_reason":""}]}"#),
            data_sse(r#"{"id":"chatcmpl-zh","model":"claude-opus-4p7","choices":[{"index":0,"delta":{"content":"Hello!"},"finish_reason":""}]}"#),
            data_sse(r#"{"id":"chatcmpl-zh","model":"claude-opus-4p7","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#),
            data_sse("[DONE]"),
        ]
        .concat();

    let mut parser = OpenAIStreamParser::new();
    let deltas = parser.parse_chunk(&chunks).unwrap();

    let done_count = deltas
        .iter()
        .filter(|d| matches!(d, AiStreamDelta::Done { .. }))
        .count();
    assert_eq!(
        done_count, 1,
        "expected exactly 1 Done, got {done_count}: {deltas:?}"
    );

    let done = deltas
        .iter()
        .find_map(|d| {
            if let AiStreamDelta::Done { stop_reason } = d {
                Some(stop_reason.clone())
            } else {
                None
            }
        })
        .unwrap();
    assert_eq!(done, "stop", "Done stop_reason must be 'stop'");
}

#[test]
fn test_stream_duplicate_done_only_one_emitted() {
    let chunks = [
            data_sse(r#"{"id":"chatcmpl-mi","model":"mimo-v2.5","choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":null}]}"#),
            data_sse(r#"{"id":"chatcmpl-mi","model":"mimo-v2.5","choices":[{"index":0,"delta":{"content":"Hi"},"finish_reason":null}]}"#),
            data_sse(r#"{"id":"chatcmpl-mi","model":"mimo-v2.5","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#),
            data_sse("[DONE]"),
        ]
        .concat();

    let mut parser = OpenAIStreamParser::new();
    let deltas = parser.parse_chunk(&chunks).unwrap();

    let done_count = deltas
        .iter()
        .filter(|d| matches!(d, AiStreamDelta::Done { .. }))
        .count();
    assert_eq!(
        done_count, 1,
        "expected exactly 1 Done (finish_reason + [DONE] deduped), got {done_count}: {deltas:?}"
    );
}

#[test]
fn openai_stream_formatter_text_item_done_does_not_close_active_plain_text_tool() {
    use stravia_runtime_contract::protocol::ir::{AiItem, ToolArgumentsFormat, ToolCall};

    let mut formatter = OpenAIStreamFormatter::new();
    let mut events = Vec::new();
    events.extend(formatter.format_deltas(&[
        AiStreamDelta::ToolCallStart {
            index: 0,
            id: "c_plain".into(),
            name: "exec".into(),
            format: ToolArgumentsFormat::PlainText,
        },
        AiStreamDelta::ToolCallDelta {
            index: 0,
            arguments: "echo ".into(),
        },
        // Output item 0 is a text message; its ItemDone must NOT prematurely close tool index 0.
        AiStreamDelta::ItemDone {
            index: 0,
            item: AiItem::output_text("thinking done"),
        },
        AiStreamDelta::ToolCallDelta {
            index: 0,
            arguments: "hi".into(),
        },
        AiStreamDelta::ToolCallComplete {
            index: 0,
            tool_call: ToolCall::plain_text("c_plain", "exec", "echo hi"),
        },
    ]));

    let mut args = String::new();
    for ev in events {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&ev.data)
            && let Some(piece) = v.pointer("/choices/0/delta/tool_calls/0/function/arguments")
            && let Some(s) = piece.as_str()
        {
            args.push_str(s);
        }
    }
    let parsed: serde_json::Value =
        serde_json::from_str(&args).expect("reconstructed wrapped JSON arguments must be valid");
    assert_eq!(parsed, serde_json::json!({"input": "echo hi"}));
}
