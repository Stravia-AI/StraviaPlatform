use super::*;

#[tokio::test]
async fn responses_failed_stream_retains_confirmed_hidden_round_usage() {
    for (current_usage, complete_hidden, expected_input) in [
        (
            Some(serde_json::json!({
                "prompt_tokens": 22, "completion_tokens": 2, "total_tokens": 24,
                "prompt_tokens_details": {"cached_tokens": 0},
                "completion_tokens_details": {"reasoning_tokens": 0}
            })),
            true,
            Some(33),
        ),
        (None, true, Some(11)),
        (
            Some(serde_json::json!({
                "prompt_tokens": 22, "completion_tokens": 2, "total_tokens": 24
            })),
            false,
            Some(33),
        ),
        (None, false, Some(11)),
        (Some(serde_json::json!({"prompt_tokens": 22})), false, None),
        (Some(serde_json::json!({"prompt_tokens": 0})), false, None),
    ] {
        let mut failing_leg = format!(
            "data: {}\n\n",
            serde_json::json!({
                "id": "failing-leg", "model": "provider-model",
                "choices": [{
                    "index": 0,
                    "delta": {"role": "assistant", "content": "partial answer"},
                    "finish_reason": null
                }]
            })
        );
        if let Some(usage) = current_usage {
            failing_leg.push_str(&format!(
                "data: {}\n\n",
                serde_json::json!({
                    "id": "failing-leg", "model": "provider-model",
                    "choices": [], "usage": usage
                })
            ));
        }
        failing_leg.push_str(&format!(
            "data: {}\n\n",
            serde_json::json!({
                "error": {"message": "later leg failed", "type": "server_error", "code": "server_error"}
            })
        ));
        let mut hidden_leg = openai_sse_platform_tool_call();
        if complete_hidden {
            hidden_leg = hidden_leg.replace(
                "\"total_tokens\":12",
                "\"total_tokens\":12,\"prompt_tokens_details\":{\"cached_tokens\":0},\"completion_tokens_details\":{\"reasoning_tokens\":0}",
            );
        }
        let (base_url, provider_calls) = serve_sse_sequence(vec![hidden_leg, failing_leg]).await;
        let directory = tempfile::tempdir().expect("temporary data directory");
        let (hook, _) = ExposeOrderedToolHook::counting();
        let tool_calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let gateway = Gateway::builder(crate::config::GatewayConfig {
            data_dir: directory.path().to_owned(),
            ..Default::default()
        })
        .hook(Arc::new(hook))
        .platform_tool(Arc::new(OrderedTool {
            calls: tool_calls.clone(),
        }))
        .build()
        .await
        .expect("gateway init");
        configure_route(&gateway, "failed-usage", &[base_url]).await;
        let mut request = AiRequest::new("failed-usage", Vec::new());
        request.stream.enabled = true;
        let response = execute_request_with_headers(
            gateway.clone(),
            authorized_headers(&gateway).await,
            request,
            OPEN_RESPONSES_2026_04_24,
            "/v1/responses",
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body");
        let body = std::str::from_utf8(&bytes).expect("SSE text");
        let events: Vec<serde_json::Value> = body
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|data| serde_json::from_str(data).ok())
            .collect();
        let failures: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "response.failed")
            .collect();
        assert_eq!(failures.len(), 1, "{body}");
        let failed = &failures[0]["response"];
        assert_eq!(failed["status"], "failed", "{body}");
        if let Some(input) = expected_input {
            let output = if input == 33 { 3 } else { 1 };
            assert_eq!(failed["usage"]["input_tokens"], input, "{body}");
            assert_eq!(failed["usage"]["output_tokens"], output, "{body}");
            assert_eq!(failed["usage"]["total_tokens"], input + output, "{body}");
        } else {
            // One of the confirmed rounds lacked required prompt/completion counts.
            assert!(failed["usage"].is_null(), "{body}");
        }
        assert_eq!(provider_calls.load(Ordering::SeqCst), 2);
        assert_eq!(*tool_calls.lock(), vec![1]);
        assert_eq!(
            failed["output"]
                .as_array()
                .expect("failed output")
                .iter()
                .filter(|item| item["type"] == "message")
                .count(),
            1,
            "{body}"
        );
        close_test_gateway(gateway, directory).await;
    }
}

#[tokio::test]
async fn responses_preserve_usage_certainty_without_hidden_rounds() {
    use stravia_runtime_contract::protocol::ir::Usage;

    let directory = tempfile::tempdir().expect("temporary data directory");
    let gateway = Gateway::new(crate::config::GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..Default::default()
    })
    .await
    .expect("gateway init");
    let headers = authorized_headers(&gateway).await;
    for (stream, known, details_known, input, output) in [
        (true, true, true, 73_379, 211),
        (false, true, true, 0, 0),
        (true, true, false, 490, 7),
        (false, true, false, 490, 7),
        (true, false, true, 490, 0),
    ] {
        let mut model_response = AiResponse::new("usage-response", "in-memory-model");
        model_response.push_output_text("finished");
        model_response.stop_reason = Some("stop".into());
        model_response.usage = Usage {
            prompt_tokens: input,
            completion_tokens: output,
            total_tokens: input + output,
            required_components_known: known,
            cache_read_tokens: details_known.then_some(0),
            reasoning_tokens: details_known.then_some(0),
            ..Usage::default()
        };
        let mut request = AiRequest::new("in-memory-model", Vec::new());
        request.stream.enabled = stream;
        let response = execute(RunInput {
            gateway: gateway.clone(),
            executor: Arc::new(crate::agent::InMemoryModelTurnExecutor::scripted([
                model_response,
            ])),
            headers: headers.clone(),
            envelope: RawEnvelope::new(
                Some(serde_json::json!({"model": "in-memory-model", "stream": stream})),
                HashMap::new(),
                "POST",
                "/v1/responses",
            ),
            request,
            ingress: OPEN_RESPONSES_2026_04_24,
            context: RequestContext::new(
                OPEN_RESPONSES_2026_04_24,
                std::time::Duration::from_secs(30),
            ),
        })
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body");
        let resource: serde_json::Value = if stream {
            std::str::from_utf8(&bytes)
                .expect("SSE text")
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .filter_map(|data| serde_json::from_str::<serde_json::Value>(data).ok())
                .find(|event| event["type"] == "response.completed")
                .expect("completed response")["response"]
                .clone()
        } else {
            serde_json::from_slice(&bytes).expect("response JSON")
        };
        if known {
            assert_eq!(resource["usage"]["input_tokens"], input);
            assert_eq!(resource["usage"]["output_tokens"], output);
            assert_eq!(resource["usage"]["total_tokens"], input + output);
            assert_eq!(
                resource["usage"]["input_tokens_details"]["cached_tokens"],
                0
            );
            assert_eq!(
                resource["usage"]["output_tokens_details"]["reasoning_tokens"],
                0
            );
        } else {
            assert!(resource["usage"].is_null(), "{resource}");
        }
    }
    close_test_gateway(gateway, directory).await;
}

#[tokio::test]
async fn edited_visible_reasoning_restores_the_authoritative_protected_block() {
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let config = crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    };
    let gateway = crate::Gateway::new(config.clone())
        .await
        .expect("gateway init");
    let (chat_url, chat_calls) =
        serve_openai_response(200, openai_response("continued without foreign ciphertext")).await;
    configure_route(&gateway, "opaque-chat-replay", &[chat_url]).await;
    let headers = authorized_headers(&gateway).await;
    let mut protected = AiResponse::new("protected-response", "in-memory-model");
    protected.push_reasoning("provider reasoning", Some("opaque-signature".into()));
    protected.push_reasoning(
        "second provider reasoning",
        Some("second-opaque-signature".into()),
    );
    protected.push_output_text("first answer");
    let mut final_response = AiResponse::new("final-response", "in-memory-model");
    final_response.push_output_text("second answer");
    let executor = crate::agent::InMemoryModelTurnExecutor::scripted([protected, final_response]);

    let first = execute(RunInput {
        gateway: gateway.clone(),
        executor: std::sync::Arc::new(executor.clone()),
        headers: headers.clone(),
        envelope: RawEnvelope::new(
            Some(serde_json::json!({"model": "in-memory-model"})),
            HashMap::new(),
            "POST",
            "/v1/chat/completions",
        ),
        request: AiRequest::new("in-memory-model", Vec::new()),
        ingress: OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        context: RequestContext::new(
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            std::time::Duration::from_secs(30),
        ),
    })
    .await;
    assert_eq!(first.status(), StatusCode::OK);
    let first_body: serde_json::Value = serde_json::from_slice(
        &to_bytes(first.into_body(), usize::MAX)
            .await
            .expect("first response body"),
    )
    .expect("first response JSON");
    let projected = first_body["choices"][0]["message"]["reasoning_content"]
        .as_str()
        .expect("projected assistant reasoning");
    assert_eq!(
        first_body["choices"][0]["message"]["content"],
        "first answer"
    );
    assert!(projected.contains("[Stravia · Thinking · "), "{projected}");
    assert!(projected.contains("[/Stravia]"), "{projected}");
    assert!(!projected.contains("<!--sh:"), "{projected}");
    assert!(!projected.contains("<!--sp:"), "{projected}");
    let references = crate::history_marker::history_marker_references(&[
        stravia_runtime_contract::protocol::ir::AiItem::thinking(projected, None),
    ]);
    assert_eq!(references.len(), 2, "{projected}");
    assert_ne!(references[0], references[1], "{projected}");
    assert!(!projected.contains("opaque-signature"), "{projected}");
    let edited = projected.replace("provider reasoning", "client-edited reasoning");
    shutdown_test_gateway(gateway).await;
    let gateway = crate::Gateway::new(config)
        .await
        .expect("gateway reconstruction");
    let continued = execute_non_stream_request_with_headers(
        gateway.clone(),
        headers.clone(),
        AiRequest::new(
            "opaque-chat-replay",
            vec![stravia_runtime_contract::protocol::ir::AiItem::thinking(
                edited.clone(),
                None,
            )],
        ),
    )
    .await;
    assert_eq!(continued.status(), StatusCode::OK);
    let continued_body = to_bytes(continued.into_body(), usize::MAX)
        .await
        .expect("Chat continuation body");
    assert!(
        String::from_utf8_lossy(&continued_body).contains("continued without foreign ciphertext"),
        "{}",
        String::from_utf8_lossy(&continued_body)
    );
    assert_eq!(chat_calls.load(Ordering::SeqCst), 1);

    let second = execute(RunInput {
        gateway: gateway.clone(),
        executor: std::sync::Arc::new(executor.clone()),
        headers,
        envelope: RawEnvelope::new(
            Some(serde_json::json!({"model": "in-memory-model"})),
            HashMap::new(),
            "POST",
            "/v1/chat/completions",
        ),
        request: AiRequest::new(
            "in-memory-model",
            vec![stravia_runtime_contract::protocol::ir::AiItem::thinking(
                edited, None,
            )],
        ),
        ingress: OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        context: RequestContext::new(
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            std::time::Duration::from_secs(30),
        ),
    })
    .await;
    assert_eq!(second.status(), StatusCode::OK);

    let requests = executor.requests();
    let restored = requests[1]
        .items
        .iter()
        .flat_map(|item| match &item.content {
            stravia_runtime_contract::protocol::ir::MessageContent::Blocks(blocks) => {
                blocks.as_slice()
            }
            stravia_runtime_contract::protocol::ir::MessageContent::Text(_) => &[],
        })
        .filter_map(|block| match block {
            stravia_runtime_contract::protocol::ir::ContentBlock::Thinking {
                thinking,
                signature,
            } => Some((thinking.as_str(), signature.as_deref())),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        restored,
        vec![
            ("provider reasoning", Some("opaque-signature")),
            ("second provider reasoning", Some("second-opaque-signature")),
        ],
        "all protected reasoning blocks are restored in order after Gateway reconstruction"
    );
    assert!(
        !requests[1]
            .items
            .iter()
            .any(|item| item.thinking_ref() == Some(("client-edited reasoning", None))),
        "client edits must not replace the authoritative protected block"
    );
    close_test_gateway(gateway, data_dir).await;
}

#[tokio::test]
async fn encrypted_reasoning_survives_target_switch_and_restart_for_original_target_replay() {
    use serde_json::{Value, json};

    fn responses(id: &str, output: Vec<Value>) -> Value {
        stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot(
            id,
            "provider-model",
            "completed",
            output,
            Value::Null,
            Value::Null,
            Value::Null,
        )
    }

    fn answer(text: &str) -> Value {
        json!({
            "type": "message",
            "id": "msg_answer",
            "role": "assistant",
            "status": "completed",
            "content": [{"type": "output_text", "text": text, "annotations": []}]
        })
    }

    fn captured_body(raw: &str) -> Value {
        serde_json::from_str(raw.split_once("\r\n\r\n").expect("HTTP body").1)
            .expect("upstream request JSON")
    }

    let (origin_url, origin_calls, origin_requests) = serve_openai_sequence_with_requests(vec![
        responses(
            "origin-first",
            vec![
                json!({
                    "type": "reasoning",
                    "id": "rs_visible",
                    "summary": [{"type": "summary_text", "text": "retained public summary"}],
                    "encrypted_content": "origin-visible-cipher"
                }),
                json!({
                    "type": "reasoning",
                    "id": "rs_opaque",
                    "summary": [],
                    "encrypted_content": "origin-opaque-cipher"
                }),
                answer("origin answer"),
            ],
        ),
        responses("origin-returned", vec![answer("resumed original target")]),
    ])
    .await;
    let (foreign_url, foreign_calls, foreign_requests) =
        serve_openai_sequence_with_requests(vec![responses(
            "foreign-response",
            vec![answer("foreign Responses answer")],
        )])
        .await;
    let (chat_url, chat_calls, chat_requests) =
        serve_openai_sequence_with_requests(vec![openai_response("foreign Chat answer")]).await;
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let config = crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    };
    let gateway = Gateway::new(config.clone()).await.expect("gateway init");
    configure_route_with_protocol(
        &gateway,
        "origin-replay",
        &[origin_url],
        "custom",
        "open-responses",
    )
    .await;
    configure_route_with_protocol(
        &gateway,
        "foreign-responses-replay",
        &[foreign_url],
        "custom",
        "open-responses",
    )
    .await;
    configure_route(&gateway, "foreign-chat-replay", &[chat_url]).await;
    let headers = authorized_headers(&gateway).await;
    let mut messages = vec![json!({"role": "user", "content": "start"})];
    for (model, expected) in [
        ("origin-replay", "origin answer"),
        ("foreign-responses-replay", "foreign Responses answer"),
        ("foreign-chat-replay", "foreign Chat answer"),
    ] {
        let request = stravia_protocol_codec::transform::ProtocolTransform::global()
            .bind(
                OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
                OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            )
            .expect("Chat protocol")
            .decode_request(json!({"model": model, "messages": messages}))
            .expect("client replay");
        let response =
            execute_non_stream_request_with_headers(gateway.clone(), headers.clone(), request)
                .await;
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("client response body");
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let body: Value = serde_json::from_slice(&body).expect("client response JSON");
        let message = body["choices"][0]["message"].clone();
        assert!(
            message["content"]
                .as_str()
                .unwrap_or_default()
                .contains(expected)
        );
        messages.push(message);
        messages.push(json!({"role": "user", "content": "continue"}));
    }
    // 同协议的其它部署可能接受原密文，乐观回放；其它协议必然拒绝，发送前剥离。
    for (captured, replays_cipher) in [(&foreign_requests, true), (&chat_requests, false)] {
        let requests = captured.lock();
        let body = captured_body(&requests[0]);
        let wire = body.to_string();
        assert!(wire.contains("retained public summary"), "{wire}");
        assert_eq!(
            wire.contains("origin-visible-cipher"),
            replays_cipher,
            "{wire}"
        );
        assert_eq!(
            wire.contains("origin-opaque-cipher"),
            replays_cipher,
            "{wire}"
        );
        assert!(!wire.contains("__stravia_thinking_source"), "{wire}");
    }
    shutdown_test_gateway(gateway).await;
    let gateway = Gateway::new(config).await.expect("gateway reconstruction");
    let request = stravia_protocol_codec::transform::ProtocolTransform::global()
        .bind(
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        )
        .expect("Chat protocol")
        .decode_request(json!({"model": "origin-replay", "messages": messages}))
        .expect("return to original Target");
    let response = execute_non_stream_request_with_headers(gateway.clone(), headers, request).await;
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("returned response body");
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert!(String::from_utf8_lossy(&body).contains("resumed original target"));
    {
        let requests = origin_requests.lock();
        let replay = captured_body(&requests[1]);
        let encrypted = replay["input"]
            .as_array()
            .expect("Responses input")
            .iter()
            .filter_map(|item| item.get("encrypted_content").and_then(Value::as_str))
            .collect::<Vec<_>>();
        assert_eq!(
            encrypted,
            vec!["origin-visible-cipher", "origin-opaque-cipher"]
        );
        let replay_wire = replay.to_string();
        assert!(replay_wire.contains("foreign Responses answer"));
        assert!(replay_wire.contains("foreign Chat answer"));
        assert!(!replay_wire.contains("__stravia_thinking_source"));
        assert_eq!(origin_calls.load(Ordering::SeqCst), 2);
        assert_eq!(foreign_calls.load(Ordering::SeqCst), 1);
        assert_eq!(chat_calls.load(Ordering::SeqCst), 1);
    }
    close_test_gateway(gateway, data_dir).await;
}

#[tokio::test]
async fn rejected_encrypted_reasoning_is_replayed_once_without_ciphertext_before_output() {
    use axum::{Json, Router, extract::State, response::IntoResponse, routing::post};
    use serde_json::{Value, json};

    #[derive(Clone)]
    struct Fixture {
        requests: Arc<parking_lot::Mutex<Vec<Value>>>,
        error_code: &'static str,
        stream_rejection: bool,
        output_before_rejection: bool,
    }

    async fn handle(State(fixture): State<Fixture>, Json(body): Json<Value>) -> Response {
        let first = {
            let mut requests = fixture.requests.lock();
            requests.push(body.clone());
            requests.len() == 1
        };
        if first {
            let error = json!({"error": {
                "type": "invalid_request_error",
                "code": fixture.error_code,
                "message": "Request cannot be accepted"
            }});
            if fixture.stream_rejection {
                let prefix = if fixture.output_before_rejection {
                    openai_responses_sse("already emitted")
                        .split("event: response.completed")
                        .next()
                        .unwrap()
                        .to_owned()
                } else {
                    String::new()
                };
                let event = json!({"type": "error", "error": error["error"]});
                return (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    format!("{prefix}event: error\ndata: {event}\n\n"),
                )
                    .into_response();
            }
            return (StatusCode::BAD_REQUEST, Json(error)).into_response();
        }
        if body["stream"] == true {
            return (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                openai_responses_sse("recovered"),
            )
                .into_response();
        }
        Json(
            stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot(
                "resp-recovered",
                "provider-model",
                "completed",
                vec![json!({
                    "type": "message", "id": "msg_recovered", "role": "assistant",
                    "status": "completed",
                    "content": [{"type": "output_text", "text": "recovered", "annotations": []}]
                })],
                Value::Null,
                Value::Null,
                Value::Null,
            ),
        )
        .into_response()
    }

    for (
        stream,
        error_code,
        stream_rejection,
        output_before_rejection,
        retry_budget,
        expected_calls,
    ) in [
        (false, "invalid_encrypted_content", false, false, 1, 2),
        (true, "invalid_encrypted_content", false, false, 1, 2),
        (true, "invalid_encrypted_content", true, false, 1, 2),
        (true, "invalid_encrypted_content", true, true, 1, 1),
        (false, "invalid_request_error", false, false, 1, 1),
        // 推理被拒不是 Target 故障：预算为 0 仍恢复。
        (false, "invalid_encrypted_content", false, false, 0, 2),
    ] {
        let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let app = Router::new()
            .route("/v1/responses", post(handle))
            .with_state(Fixture {
                requests: requests.clone(),
                error_code,
                stream_rejection,
                output_before_rejection,
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("local upstream");
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let data_dir = tempfile::tempdir().unwrap();
        let gateway = Gateway::new(crate::config::GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..Default::default()
        })
        .await
        .unwrap();
        configure_route_with_protocol(
            &gateway,
            "rejected-cipher-replay",
            &[format!("http://{address}/v1")],
            "custom",
            "open-responses",
        )
        .await;
        set_target_retry_budget(&gateway, "rejected-cipher-replay", retry_budget).await;
        let headers = authorized_headers(&gateway).await;
        let request = stravia_protocol_codec::transform::ProtocolTransform::global()
            .bind(OPEN_RESPONSES_2026_04_24, OPEN_RESPONSES_2026_04_24)
            .unwrap()
            .decode_request(json!({
                "model": "rejected-cipher-replay",
                "stream": stream,
                "input": [
                    {"type": "reasoning", "summary": [{"type": "summary_text", "text": "public summary"}],
                     "encrypted_content": "unusable-cipher"},
                    {"role": "user", "content": "continue"}
                ]
            }))
            .unwrap();
        let response = execute_request_with_headers(
            gateway.clone(),
            headers,
            request,
            OPEN_RESPONSES_2026_04_24,
            "/v1/responses",
        )
        .await;
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        {
            let requests = requests.lock();
            assert_eq!(
                requests.len(),
                expected_calls,
                "{}",
                String::from_utf8_lossy(&body)
            );
            assert!(requests[0].to_string().contains("unusable-cipher"));
            if expected_calls == 2 {
                assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
                assert!(String::from_utf8_lossy(&body).contains("recovered"));
                assert!(!requests[1].to_string().contains("unusable-cipher"));
                assert!(requests[1].to_string().contains("public summary"));
                assert!(requests[1].get("previous_response_id").is_none());
            } else if !output_before_rejection {
                assert_ne!(status, StatusCode::OK);
            }
        }
        server.abort();
        close_test_gateway(gateway, data_dir).await;
    }
}

/// 本地 Responses 上游：请求体含 `unusable-cipher` 时以 `invalid_encrypted_content`
/// 拒绝；`always_reject` 时一律拒绝。记录每次收到的请求体。
struct CipherRejectingUpstream {
    base_url: String,
    requests: Arc<parking_lot::Mutex<Vec<serde_json::Value>>>,
    server: tokio::task::JoinHandle<()>,
}

async fn serve_cipher_rejecting_upstream(always_reject: bool) -> CipherRejectingUpstream {
    use axum::{Json, Router, extract::State, response::IntoResponse, routing::post};
    use serde_json::{Value, json};

    type Fixture = (Arc<parking_lot::Mutex<Vec<Value>>>, bool);

    async fn handle(
        State((requests, always_reject)): State<Fixture>,
        Json(body): Json<Value>,
    ) -> Response {
        let rejected = always_reject || body.to_string().contains("unusable-cipher");
        requests.lock().push(body);
        if rejected {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {
                    "type": "invalid_request_error",
                    "code": "invalid_encrypted_content",
                    "message": "Encrypted content could not be verified"
                }})),
            )
                .into_response();
        }
        Json(
            stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot(
                "resp-accepted",
                "provider-model",
                "completed",
                vec![json!({
                    "type": "message", "id": "msg_accepted", "role": "assistant",
                    "status": "completed",
                    "content": [{"type": "output_text", "text": "accepted", "annotations": []}]
                })],
                Value::Null,
                Value::Null,
                Value::Null,
            ),
        )
        .into_response()
    }

    let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/v1/responses", post(handle))
        .with_state((requests.clone(), always_reject));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("local upstream");
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    CipherRejectingUpstream {
        base_url: format!("http://{address}/v1"),
        requests,
        server,
    }
}

/// 以 Responses 客户端发送一轮；`cipher` 为客户端自带（无来源记录）的推理密文。
async fn post_reasoning_turn(
    gateway: &Gateway,
    headers: &HeaderMap,
    model: &str,
    cipher: Option<&str>,
) -> (StatusCode, String) {
    use serde_json::json;

    let mut input = Vec::new();
    if let Some(cipher) = cipher {
        input.push(json!({
            "type": "reasoning",
            "summary": [{"type": "summary_text", "text": "public summary"}],
            "encrypted_content": cipher
        }));
    }
    input.push(json!({"role": "user", "content": "continue"}));
    let request = stravia_protocol_codec::transform::ProtocolTransform::global()
        .bind(OPEN_RESPONSES_2026_04_24, OPEN_RESPONSES_2026_04_24)
        .unwrap()
        .decode_request(json!({"model": model, "input": input}))
        .unwrap();
    let response = execute_request_with_headers(
        gateway.clone(),
        headers.clone(),
        request,
        OPEN_RESPONSES_2026_04_24,
        "/v1/responses",
    )
    .await;
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8_lossy(&body).into_owned())
}

async fn cipher_rejection_gateway(
    upstream: &CipherRejectingUpstream,
    model: &str,
) -> (Gateway, tempfile::TempDir) {
    let data_dir = tempfile::tempdir().unwrap();
    let gateway = Gateway::new(crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .unwrap();
    // 夹具 Target 默认重试预算为 0、冷却不为 0：任何一次 Target 失败都会让它冷却。
    configure_route_with_protocol(
        &gateway,
        model,
        std::slice::from_ref(&upstream.base_url),
        "custom",
        "open-responses",
    )
    .await;
    (gateway, data_dir)
}

#[tokio::test]
async fn rejected_reasoning_is_remembered_for_the_signing_scope() {
    let upstream = serve_cipher_rejecting_upstream(false).await;
    let (gateway, data_dir) = cipher_rejection_gateway(&upstream, "remembered-rejection").await;
    let headers = authorized_headers(&gateway).await;

    let (status, body) = post_reasoning_turn(
        &gateway,
        &headers,
        "remembered-rejection",
        Some("unusable-cipher-remembered"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(upstream.requests.lock().len(), 2);

    let (status, body) = post_reasoning_turn(
        &gateway,
        &headers,
        "remembered-rejection",
        Some("unusable-cipher-remembered"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    {
        let requests = upstream.requests.lock();
        assert_eq!(
            requests.len(),
            3,
            "remembered payload must not be rejected again"
        );
        let replay = requests[2].to_string();
        assert!(!replay.contains("unusable-cipher-remembered"), "{replay}");
        assert!(replay.contains("public summary"), "{replay}");
    }
    upstream.server.abort();
    close_test_gateway(gateway, data_dir).await;
}

#[tokio::test]
async fn rejected_reasoning_recovery_keeps_the_target_available() {
    let upstream = serve_cipher_rejecting_upstream(false).await;
    let (gateway, data_dir) = cipher_rejection_gateway(&upstream, "healthy-rejection").await;
    let headers = authorized_headers(&gateway).await;

    for turn in 0..3 {
        let cipher = format!("unusable-cipher-{turn}");
        let (status, body) =
            post_reasoning_turn(&gateway, &headers, "healthy-rejection", Some(&cipher)).await;
        assert_eq!(status, StatusCode::OK, "turn {turn}: {body}");
        assert_eq!(upstream.requests.lock().len(), 2 * (turn + 1));
    }
    let (status, body) = post_reasoning_turn(&gateway, &headers, "healthy-rejection", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(upstream.requests.lock().len(), 7);
    upstream.server.abort();
    close_test_gateway(gateway, data_dir).await;
}

#[tokio::test]
async fn persistent_reasoning_rejection_stops_once_nothing_is_left_to_strip() {
    let upstream = serve_cipher_rejecting_upstream(true).await;
    let (gateway, data_dir) = cipher_rejection_gateway(&upstream, "persistent-rejection").await;
    let headers = authorized_headers(&gateway).await;

    let (status, body) = post_reasoning_turn(
        &gateway,
        &headers,
        "persistent-rejection",
        Some("unusable-cipher-persistent"),
    )
    .await;
    assert_ne!(status, StatusCode::OK, "{body}");
    {
        // 首发被拒后剥离来源不明的密文重放一次；再被拒时已无可剥离的载荷，按原错误结束。
        let requests = upstream.requests.lock();
        assert_eq!(requests.len(), 2);
        assert!(
            requests[0]
                .to_string()
                .contains("unusable-cipher-persistent")
        );
        assert!(
            !requests[1]
                .to_string()
                .contains("unusable-cipher-persistent")
        );
    }
    upstream.server.abort();
    close_test_gateway(gateway, data_dir).await;
}

#[tokio::test]
async fn signed_reasoning_stream_replay_uses_one_preview_and_authoritative_marker() {
    let anthropic_stream = |response_id: &str, reasoning: &str, signature: &str, answer: &str| {
        format!(
            "event: message_start\ndata: {}\n\n\
             event: content_block_start\ndata: {}\n\n\
             event: content_block_delta\ndata: {}\n\n\
             event: content_block_delta\ndata: {}\n\n\
             event: content_block_stop\ndata: {}\n\n\
             event: content_block_start\ndata: {}\n\n\
             event: content_block_delta\ndata: {}\n\n\
             event: content_block_stop\ndata: {}\n\n\
             event: message_delta\ndata: {}\n\n\
             event: message_stop\ndata: {}\n\n",
            serde_json::json!({
                "type": "message_start",
                "message": {
                    "id": response_id,
                    "type": "message",
                    "role": "assistant",
                    "model": "provider-model",
                    "content": [],
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": {"input_tokens": 1, "output_tokens": 0}
                }
            }),
            serde_json::json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {"type": "thinking", "thinking": ""}
            }),
            serde_json::json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "thinking_delta", "thinking": reasoning}
            }),
            serde_json::json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "signature_delta", "signature": signature}
            }),
            serde_json::json!({"type": "content_block_stop", "index": 0}),
            serde_json::json!({
                "type": "content_block_start",
                "index": 1,
                "content_block": {"type": "text", "text": ""}
            }),
            serde_json::json!({
                "type": "content_block_delta",
                "index": 1,
                "delta": {"type": "text_delta", "text": answer}
            }),
            serde_json::json!({"type": "content_block_stop", "index": 1}),
            serde_json::json!({
                "type": "message_delta",
                "delta": {
                    "stop_reason": "end_turn",
                    "stop_sequence": null
                },
                "usage": {"output_tokens": 2}
            }),
            serde_json::json!({"type": "message_stop"})
        )
    };
    let (upstream_url, calls) = serve_sse_sequence(vec![
        anthropic_stream(
            "signed-first",
            "signed preview",
            "signed-opaque",
            "first answer",
        ),
        anthropic_stream(
            "signed-second",
            "continued reasoning",
            "signed-second-opaque",
            "second answer",
        ),
    ])
    .await;
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let gateway = Gateway::new(crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .expect("gateway init");
    configure_route_with_protocol(
        &gateway,
        "signed-chat-replay",
        &[upstream_url],
        "custom",
        "anthropic-messages",
    )
    .await;
    let headers = authorized_headers(&gateway).await;
    let mut first_request = AiRequest::new(
        "signed-chat-replay",
        vec![stravia_runtime_contract::protocol::ir::AiItem::output_text(
            "hello",
        )],
    );
    first_request.stream.enabled = true;
    let first = execute_request_with_headers(
        gateway.clone(),
        headers.clone(),
        first_request,
        OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        "/v1/chat/completions",
    )
    .await;
    assert_eq!(first.status(), StatusCode::OK);
    let first_body = String::from_utf8(
        to_bytes(first.into_body(), usize::MAX)
            .await
            .expect("first response body")
            .to_vec(),
    )
    .expect("UTF-8 first response");
    let projected = first_body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<serde_json::Value>(data).ok())
        .filter_map(|chunk| {
            chunk["choices"][0]["delta"]["reasoning_content"]
                .as_str()
                .map(str::to_owned)
        })
        .collect::<String>();
    assert_eq!(
        projected.matches("signed preview").count(),
        1,
        "{projected}"
    );
    assert_eq!(
        projected.matches("[Stravia · Thinking · ").count(),
        1,
        "signed preview must have one preview start tag: {projected}"
    );
    assert_eq!(
        projected.matches("[/Stravia]").count(),
        1,
        "signed preview must have one preview end tag: {projected}"
    );
    assert_eq!(
        crate::history_marker::history_marker_references(&[
            stravia_runtime_contract::protocol::ir::AiItem::thinking(&projected, None),
        ])
        .len(),
        1,
        "{projected}"
    );
    let preview_start = projected
        .find("[Stravia · Thinking · ")
        .expect("preview start tag");
    let preview_end = projected.find("[/Stravia]").expect("preview end tag");
    assert!(preview_start < preview_end, "{projected}");

    let mut second_request = AiRequest::new(
        "signed-chat-replay",
        vec![
            stravia_runtime_contract::protocol::ir::AiItem::output_text("hello"),
            stravia_runtime_contract::protocol::ir::AiItem::thinking(projected, None),
        ],
    );
    second_request.stream.enabled = true;
    let second = execute_request_with_headers(
        gateway.clone(),
        headers,
        second_request,
        OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        "/v1/chat/completions",
    )
    .await;
    assert_eq!(second.status(), StatusCode::OK);
    let second_body = String::from_utf8(
        to_bytes(second.into_body(), usize::MAX)
            .await
            .expect("second response body")
            .to_vec(),
    )
    .expect("UTF-8 second response");
    assert!(second_body.contains("second answer"), "{second_body}");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    close_test_gateway(gateway, data_dir).await;
}

#[tokio::test]
async fn protected_reasoning_replay_preserves_parallel_public_tool_calls() {
    let first_calls = [
        ("call_a", "glob"),
        ("call_b", "glob"),
        ("call_c", "glob"),
        ("call_d", "glob"),
        ("call_e", "glob"),
        ("call_f", "glob"),
    ]
    .into_iter()
    .map(
        |(id, name)| stravia_runtime_contract::protocol::ir::ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: "{}".into(),
        },
    )
    .collect::<Vec<_>>();
    let second_calls = [
        ("call_g", "glob"),
        ("call_h", "glob"),
        ("call_i", "glob"),
        ("call_j", "glob"),
        ("call_k", "glob"),
        ("call_l", "glob"),
        ("call_m", "glob"),
        ("call_n", "glob"),
    ]
    .into_iter()
    .map(
        |(id, name)| stravia_runtime_contract::protocol::ir::ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: "{}".into(),
        },
    )
    .collect::<Vec<_>>();
    let (base_url, _connections, provider_requests) = serve_responses_websocket_streams(vec![
        openai_responses_protected_parallel_tools_sse("resp-protected-first", &first_calls),
        openai_responses_protected_parallel_tools_sse("resp-protected-second", &second_calls),
        openai_responses_sse("finished"),
    ])
    .await;
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let config = crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    };
    let (expose_tool_hook, _request_hook_rounds) = ExposeOrderedToolHook::counting();
    let gateway = crate::Gateway::builder(config)
        .hook(Arc::new(expose_tool_hook))
        .platform_tool(Arc::new(OrderedTool {
            calls: Arc::new(parking_lot::Mutex::new(Vec::new())),
        }))
        .build()
        .await
        .expect("gateway init");
    let model = "protected-tool-history";
    configure_route_with_protocol(&gateway, model, &[base_url], "openai", "openai-compatible")
        .await;
    let headers = authorized_headers(&gateway).await;
    let tools = vec![stravia_runtime_contract::protocol::ir::ToolSpec {
        name: "glob".into(),
        description: Some("Find files".into()),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {}
        }),
        strict: None,
        defer_loading: None,
    }];
    let system = stravia_runtime_contract::protocol::ir::AiItem {
        role: stravia_runtime_contract::protocol::ir::Role::System,
        content: stravia_runtime_contract::protocol::ir::MessageContent::Text(std::sync::Arc::new(
            "repository instructions".into(),
        )),
        tool_calls: None,
        tool_call_id: None,
        meta: None,
    };
    let user = stravia_runtime_contract::protocol::ir::AiItem {
        role: stravia_runtime_contract::protocol::ir::Role::User,
        content: stravia_runtime_contract::protocol::ir::MessageContent::Text(std::sync::Arc::new(
            "inspect repository".into(),
        )),
        tool_calls: None,
        tool_call_id: None,
        meta: None,
    };
    let mut first_request = AiRequest::new(model, vec![system.clone(), user.clone()]);
    first_request.stream.enabled = true;
    first_request.tools = Some(tools.clone());
    let marker_from_stream = |body: &str| {
        if let Some(marker_start) = body.find("[Stravia · Thinking · ") {
            let marker_end = body[marker_start..]
                .find("[/Stravia]")
                .map(|offset| marker_start + offset + "[/Stravia]".len())
                .expect("badge thinking suffix");
            return body[marker_start..marker_end].to_owned();
        }
        if let Some(marker_start) = body.find("[Stravia · Ref · ") {
            let marker_end = body[marker_start..]
                .find(']')
                .map(|offset| marker_start + offset + 1)
                .expect("badge marker suffix");
            return body[marker_start..marker_end].to_owned();
        }
        let marker_start = body
            .find("<!-- Stravia Ref · ")
            .unwrap_or_else(|| panic!("projected marker content: {body}"));
        let marker_end = body[marker_start..]
            .find(" -->")
            .map(|offset| marker_start + offset + " -->".len())
            .expect("marker suffix");
        body[marker_start..marker_end].to_owned()
    };

    let first = execute_request_with_headers(
        gateway.clone(),
        headers.clone(),
        first_request,
        OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        "/v1/chat/completions",
    )
    .await;
    let first_status = first.status();
    let first_body = String::from_utf8(
        to_bytes(first.into_body(), usize::MAX)
            .await
            .expect("first response body")
            .to_vec(),
    )
    .expect("UTF-8 response");
    assert_eq!(first_status, StatusCode::OK, "{first_body}");
    let first_marker = marker_from_stream(&first_body);

    let first_assistant = stravia_runtime_contract::protocol::ir::AiItem {
        role: stravia_runtime_contract::protocol::ir::Role::Assistant,
        content: stravia_runtime_contract::protocol::ir::MessageContent::Blocks(vec![
            stravia_runtime_contract::protocol::ir::ContentBlock::Thinking {
                thinking: "inspect repository".into(),
                signature: None,
            },
            stravia_runtime_contract::protocol::ir::ContentBlock::Text {
                text: first_marker.into(),
                cache_control: None,
            },
        ]),
        tool_calls: Some(first_calls.clone()),
        tool_call_id: None,
        meta: None,
    };
    let mut first_history = vec![system.clone(), user.clone(), first_assistant];
    first_history.extend(first_calls.iter().map(|call| {
        stravia_runtime_contract::protocol::ir::AiItem::function_call_output(
            call.id.clone(),
            serde_json::Value::String(format!("{}-result", call.id)),
        )
    }));
    let mut second_request = AiRequest::new(model, first_history.clone());
    second_request.stream.enabled = true;
    second_request.tools = Some(tools.clone());
    let second = execute_request_with_headers(
        gateway.clone(),
        headers.clone(),
        second_request,
        OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        "/v1/chat/completions",
    )
    .await;
    let second_status = second.status();
    let second_body = String::from_utf8(
        to_bytes(second.into_body(), usize::MAX)
            .await
            .expect("second response body")
            .to_vec(),
    )
    .expect("UTF-8 response");
    assert_eq!(second_status, StatusCode::OK, "{second_body}");
    let second_marker = marker_from_stream(&second_body);

    let second_assistant = stravia_runtime_contract::protocol::ir::AiItem {
        role: stravia_runtime_contract::protocol::ir::Role::Assistant,
        content: stravia_runtime_contract::protocol::ir::MessageContent::Blocks(vec![
            stravia_runtime_contract::protocol::ir::ContentBlock::Thinking {
                thinking: "inspect more files".into(),
                signature: None,
            },
            stravia_runtime_contract::protocol::ir::ContentBlock::Text {
                text: second_marker.into(),
                cache_control: None,
            },
        ]),
        tool_calls: Some(second_calls.clone()),
        tool_call_id: None,
        meta: None,
    };
    let mut second_history = first_history;
    second_history.push(second_assistant);
    second_history.extend(second_calls.iter().map(|call| {
        stravia_runtime_contract::protocol::ir::AiItem::function_call_output(
            call.id.clone(),
            serde_json::Value::String(format!("{}-result", call.id)),
        )
    }));
    let mut third_request = AiRequest::new(model, second_history);
    third_request.stream.enabled = true;
    third_request.tools = Some(tools);
    let third = execute_request_with_headers(
        gateway.clone(),
        headers,
        third_request,
        OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        "/v1/chat/completions",
    )
    .await;
    assert_eq!(third.status(), StatusCode::OK);
    let _ = to_bytes(third.into_body(), usize::MAX)
        .await
        .expect("third response body");

    {
        let requests = provider_requests.lock();
        assert_eq!(requests.len(), 3);
        assert!(
            requests[1].get("previous_response_id").is_none(),
            "{}",
            requests[1]
        );
        assert_eq!(
            requests[1]["input"]
                .as_array()
                .expect("second Open Responses input")
                .iter()
                .filter(|item| item["type"] == "function_call")
                .filter_map(|item| item["call_id"].as_str())
                .collect::<Vec<_>>(),
            vec!["call_a", "call_b", "call_c", "call_d", "call_e", "call_f"]
        );
        assert_eq!(
            requests[2]["input"]
                .as_array()
                .expect("third Open Responses input")
                .iter()
                .filter(|item| item["type"] == "function_call")
                .filter_map(|item| item["call_id"].as_str())
                .collect::<Vec<_>>(),
            vec![
                "call_a", "call_b", "call_c", "call_d", "call_e", "call_f", "call_g", "call_h",
                "call_i", "call_j", "call_k", "call_l", "call_m", "call_n"
            ]
        );
        assert_eq!(
            requests[2]["input"]
                .as_array()
                .expect("third Open Responses input")
                .iter()
                .filter(|item| item["type"] == "function_call_output")
                .filter_map(|item| item["call_id"].as_str())
                .collect::<Vec<_>>(),
            vec![
                "call_a", "call_b", "call_c", "call_d", "call_e", "call_f", "call_g", "call_h",
                "call_i", "call_j", "call_k", "call_l", "call_m", "call_n"
            ]
        );
    }
    close_test_gateway(gateway, data_dir).await;
}

#[tokio::test]
async fn unary_completion_fills_canonical_response_defaults() {
    let mut upstream = openai_response("canonical defaults");
    upstream["id"] = serde_json::Value::String(String::new());
    upstream["model"] = serde_json::Value::String(String::new());
    upstream["choices"][0]["finish_reason"] = serde_json::Value::Null;
    let (upstream_url, _) = serve_openai_response(200, upstream).await;
    let data_dir = tempfile::tempdir().expect("temp data dir");
    let config = crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    };
    let gateway = Gateway::new(config).await.expect("gateway init");
    configure_route(&gateway, "canonical-defaults", &[upstream_url]).await;

    let response = execute_non_stream(gateway.clone(), "canonical-defaults").await;

    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("canonical response body");
    let body: serde_json::Value = serde_json::from_slice(&body).expect("canonical response JSON");
    assert!(
        body["id"]
            .as_str()
            .is_some_and(|response_id| !response_id.is_empty()),
        "{body}"
    );
    assert_eq!(body["model"], "provider-model", "{body}");
    assert_eq!(body["choices"][0]["finish_reason"], "stop", "{body}");
    close_test_gateway(gateway, data_dir).await;
}

#[tokio::test]
async fn open_responses_owns_response_identity_and_logical_model() {
    let (upstream_url, _) = serve_openai_response(200, openai_response("gateway identity")).await;
    let data_dir = tempfile::tempdir().expect("temp data dir");
    let config = crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    };
    let gateway = Gateway::new(config).await.expect("gateway init");
    configure_route(&gateway, "logical-model", &[upstream_url]).await;

    let response = execute_protocol_request(
        gateway.clone(),
        "logical-model",
        OPEN_RESPONSES_2026_04_24,
        "/v1/responses",
        false,
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("Open Responses body");
    let body: serde_json::Value = serde_json::from_slice(&body).expect("Open Responses JSON");
    assert!(
        body["id"]
            .as_str()
            .is_some_and(stravia_runtime_contract::identifier::is_valid_llm_id),
        "{body}"
    );
    assert_eq!(body["model"], "logical-model", "{body}");
    assert!(body.get("output_text").is_none(), "{body}");
    close_test_gateway(gateway, data_dir).await;
}

#[tokio::test]
async fn catalog_provider_without_dedicated_vendor_adapter_reaches_upstream() {
    let (upstream_base_url, provider_calls) =
        serve_openai_response(200, openai_response("catalog response")).await;
    let data_dir = tempfile::tempdir().expect("temp data dir");
    let config = crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    };
    let gateway = Gateway::new(config).await.expect("gateway init");
    let descriptors = gateway.vendor_plugins.descriptors();
    let catalog = gateway.provider_catalog.providers(&descriptors).await;
    let catalog_provider = catalog
        .providers
        .iter()
        .find(|provider| provider.id == "zhipuai-coding-plan")
        .expect("bundled Catalog contains Zhipu AI Coding Plan");
    let channel = catalog_provider
        .channels
        .iter()
        .find(|channel| channel.id == "default")
        .expect("Zhipu AI Coding Plan default channel");
    let provider = gateway
        .admin()
        .create_provider(CreateProvider {
            name: None,
            source: ProviderSourceInput::Catalog {
                provider_id: catalog_provider.id.clone(),
                channel_id: channel.id.clone(),
                fingerprint: channel.fingerprint.clone(),
                base_url_override: Some(upstream_base_url),
            },
            credential: ProviderCredentialInput::ApiKey {
                value: "test-key".into(),
            },
            vendor_options: Default::default(),
            proxy_mode: "none".into(),
        })
        .await
        .expect("create Catalog provider");
    gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            "glm-5",
            crate::provider_models::CreateManualProviderModel {
                metadata: serde_json::json!({
                    "id": "glm-5",
                    "name": "GLM-5",
                    "modalities": {"input": ["text"], "output": ["text"]},
                }),
                template_id: None,
            },
        )
        .await
        .expect("create test Provider Model");
    gateway
        .admin()
        .create_model(CreateRoute {
            purpose: crate::db::models::RoutePurpose::Inference,
            model_id: "gpt-5.4".into(),
            display_name: None,
            balance: None,
            targets: vec![crate::db::models::CreateTarget {
                provider_id: provider.id,
                worker_id: None,
                worker_engine_id: None,
                model: "glm-5".into(),
                enabled: true,
                priority: None,
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
                max_queue_wait_ms: None,
                config_mode: None,
                thinking_level_map: Vec::new(),
            }],
            default_thinking_level: None,
            billing: None,
        })
        .await
        .expect("create model route");

    let response = execute_non_stream(gateway.clone(), "gpt-5.4").await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(provider_calls.load(Ordering::SeqCst), 1);
    drop(response);
    close_test_gateway(gateway, data_dir).await;
}

#[tokio::test]
async fn hidden_rounds_are_iterative_and_platform_tools_keep_response_order() {
    let tool_round = serde_json::json!({
        "id": "chatcmpl-tools",
        "object": "chat.completion",
        "created": 1,
        "model": "provider-model",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [
                    {
                        "id": "call-1",
                        "type": "function",
                        "function": {
                            "name": "stravia__ordered_tool",
                            "arguments": "{\"index\":1}"
                        }
                    },
                    {
                        "id": "call-2",
                        "type": "function",
                        "function": {
                            "name": "stravia__ordered_tool",
                            "arguments": "{\"index\":2}"
                        }
                    }
                ]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": {
            "prompt_tokens": 1,
            "completion_tokens": 1,
            "total_tokens": 2
        }
    });
    let (base_url, provider_calls, provider_requests) =
        serve_openai_sequence_with_requests(vec![tool_round, openai_response("final response")])
            .await;
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let config = crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    };
    let tool_calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let (expose_tool_hook, request_hook_rounds) = ExposeOrderedToolHook::counting();
    let gateway = crate::Gateway::builder(config)
        .hook(Arc::new(expose_tool_hook))
        .platform_tool(Arc::new(OrderedTool {
            calls: tool_calls.clone(),
        }))
        .build()
        .await
        .expect("gateway init");
    configure_route(&gateway, "hidden-round-route", &[base_url]).await;

    let response = execute_non_stream(gateway.clone(), "hidden-round-route").await;

    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("hidden-round response body");
    let body = String::from_utf8_lossy(&body);
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("final response"), "{body}");
    let resource: serde_json::Value = serde_json::from_str(&body).expect("response JSON");
    assert_eq!(resource["usage"]["prompt_tokens"], 2);
    assert_eq!(resource["usage"]["completion_tokens"], 2);
    assert_eq!(resource["usage"]["total_tokens"], 4);
    assert_eq!(
        body.matches("[Stravia · Ref · ").count() + body.matches("<!-- Stravia Ref · ").count(),
        2,
        "each Platform execution must retain an independent Marker"
    );
    assert_eq!(provider_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        *request_hook_rounds.lock(),
        vec![0, 1],
        "each provider round must run Request Hook exactly once"
    );
    assert_eq!(*tool_calls.lock(), vec![1, 2]);
    {
        let provider_requests = provider_requests.lock();
        assert_eq!(provider_requests.len(), 2);
        assert!(
            provider_requests[1].contains("\"tool_call_id\":\"call-1\""),
            "{}",
            provider_requests[1]
        );
        assert!(
            provider_requests[1].contains("\"tool_call_id\":\"call-2\""),
            "{}",
            provider_requests[1]
        );
    }
    close_test_gateway(gateway, data_dir).await;
}

#[tokio::test]
async fn thinking_level_is_clamped_and_mapped_without_replaying_omitted_control() {
    let (base_url, calls, requests) = serve_openai_sequence_with_requests(vec![
        openai_response("clamped"),
        openai_response("omitted"),
        openai_response("off"),
    ])
    .await;
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let gateway = Gateway::new(crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .expect("Gateway");
    let model = "thinking-level-model";
    configure_route_with_protocol(&gateway, model, &[base_url], "custom", "openai-compatible")
        .await;
    let headers = authorized_headers(&gateway).await;

    for level in [
        Some(stravia_runtime_contract::thinking::ThinkingLevel::Max),
        None,
        Some(stravia_runtime_contract::thinking::ThinkingLevel::Off),
    ] {
        let mut user = stravia_runtime_contract::protocol::ir::AiItem::output_text("hello");
        user.role = stravia_runtime_contract::protocol::ir::Role::User;
        let mut request = AiRequest::new(model, vec![user]);
        request.reasoning.level = level;
        let response = execute_request_with_headers(
            gateway.clone(),
            headers.clone(),
            request,
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            "/v1/chat/completions",
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let _ = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("client response");
    }

    assert_eq!(calls.load(Ordering::SeqCst), 3);
    {
        let requests = requests.lock();
        assert!(requests[0].contains("\"reasoning_effort\":\"high\""));
        assert!(!requests[1].contains("reasoning_effort"));
        assert!(requests[2].contains("\"reasoning_effort\":\"none\""));
    }
    close_test_gateway(gateway, data_dir).await;
}

#[tokio::test]
async fn unrepresentable_thinking_mapping_uses_nearest_protocol_supported_level() {
    use stravia_runtime_contract::thinking::{TargetThinkingControl, ThinkingLevel};

    let (base_url, calls, requests) =
        serve_openai_sequence_with_requests(vec![openai_response("compatible thinking")]).await;
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let gateway = Gateway::new(crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .expect("Gateway");
    let model = "thinking-loss-model";
    let route_id =
        configure_route_with_protocol(&gateway, model, &[base_url], "custom", "openai-compatible")
            .await;
    let route = gateway
        .admin()
        .list_models()
        .await
        .expect("Routes")
        .into_iter()
        .find(|route| route.id == route_id)
        .expect("thinking Route");
    let mut map = route.targets[0].thinking_level_map.clone();
    for row in &mut map {
        row.control = match row.level {
            ThinkingLevel::Low => TargetThinkingControl::Effort {
                value: "low".into(),
            },
            ThinkingLevel::Medium => TargetThinkingControl::Effort {
                value: "unsupported-legacy-effort".into(),
            },
            ThinkingLevel::High => TargetThinkingControl::Effort {
                value: "high".into(),
            },
            _ => TargetThinkingControl::Hidden,
        };
    }
    gateway
        .storage
        .routes()
        .put(crate::db::models::PutRoute {
            purpose: route.purpose,
            id: Some(route.id.clone()),
            model_id: route.model_id.clone(),
            display_name: route.display_name.clone(),
            selection_strategy: route.balance.clone(),
            is_enabled: route.is_enabled,
            targets: Some(vec![CreateTarget {
                thinking_level_map: map,
                ..CreateTarget::from_target_config(&route.targets[0])
            }]),
            default_thinking_level: None,
            billing: None,
        })
        .await
        .expect("inject legacy unrepresentable map");
    gateway
        .model_cache
        .write()
        .await
        .reload(gateway.storage.routes())
        .await
        .expect("reload injected Route");

    let mut user = stravia_runtime_contract::protocol::ir::AiItem::output_text("hello");
    user.role = stravia_runtime_contract::protocol::ir::Role::User;
    let mut request = AiRequest::new(model, vec![user]);
    request.reasoning.level = Some(stravia_runtime_contract::thinking::ThinkingLevel::Medium);
    let response = execute_request_with_headers(
        gateway.clone(),
        authorized_headers(&gateway).await,
        request,
        OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        "/v1/chat/completions",
    )
    .await;
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("client response");
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let body: serde_json::Value = serde_json::from_slice(&body).expect("client response JSON");
    assert_eq!(
        body["choices"][0]["message"]["content"],
        "compatible thinking"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    {
        let requests = requests.lock();
        let request: serde_json::Value =
            serde_json::from_str(requests[0].split_once("\r\n\r\n").expect("HTTP body").1)
                .expect("upstream request JSON");
        assert_eq!(request["reasoning_effort"], "high", "{request}");
    }
    let persisted = gateway
        .admin()
        .list_models()
        .await
        .expect("persisted Routes")
        .into_iter()
        .find(|route| route.id == route_id)
        .expect("persisted thinking Route");
    let medium = persisted.targets[0]
        .thinking_level_map
        .iter()
        .find(|row| row.level == ThinkingLevel::Medium)
        .expect("persisted medium row");
    assert_eq!(
        medium.control,
        TargetThinkingControl::Effort {
            value: "unsupported-legacy-effort".into()
        }
    );
    close_test_gateway(gateway, data_dir).await;
}

#[tokio::test]
async fn explicit_thinking_is_omitted_when_the_route_opens_no_levels() {
    let (base_url, calls, requests) =
        serve_openai_sequence_with_requests(vec![openai_response("upstream defaults")]).await;
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let gateway = Gateway::new(crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .expect("Gateway");
    let model = "no-thinking-level-model";
    let route_id =
        configure_route_with_protocol(&gateway, model, &[base_url], "custom", "openai-compatible")
            .await;
    let route = gateway
        .admin()
        .list_models()
        .await
        .expect("Routes")
        .into_iter()
        .find(|route| route.id == route_id)
        .expect("no-thinking-level Route");
    let targets = route
        .targets
        .iter()
        .map(|target| {
            let mut map = target.thinking_level_map.clone();
            for row in &mut map {
                row.control = stravia_runtime_contract::thinking::TargetThinkingControl::Hidden;
            }
            crate::db::models::CreateTarget {
                thinking_level_map: map,
                ..crate::db::models::CreateTarget::from_target_config(target)
            }
        })
        .collect();
    gateway
        .admin()
        .update_model(
            &route.model_id,
            crate::db::models::UpdateRoute {
                targets: Some(targets),
                ..Default::default()
            },
        )
        .await
        .expect("close Thinking Levels");

    let mut user = stravia_runtime_contract::protocol::ir::AiItem::output_text("hello");
    user.role = stravia_runtime_contract::protocol::ir::Role::User;
    let mut request = AiRequest::new(model, vec![user]);
    request.reasoning.level = Some(stravia_runtime_contract::thinking::ThinkingLevel::Low);
    let response = execute_request_with_headers(
        gateway.clone(),
        authorized_headers(&gateway).await,
        request,
        OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        "/v1/chat/completions",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("client response");
    let body: serde_json::Value = serde_json::from_slice(&body).expect("client response JSON");
    assert_eq!(
        body["choices"][0]["message"]["content"],
        "upstream defaults"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    {
        let requests = requests.lock();
        assert_eq!(requests.len(), 1);
        let request: serde_json::Value =
            serde_json::from_str(requests[0].split_once("\r\n\r\n").expect("HTTP body").1)
                .expect("upstream request JSON");
        assert!(request.get("reasoning_effort").is_none(), "{request}");
    }
    close_test_gateway(gateway, data_dir).await;
}

#[tokio::test]
async fn failover_remaps_the_same_clamped_level_for_the_next_target() {
    let (failed_url, failed_calls) =
        serve_openai_response(500, serde_json::json!({"error": "retry"})).await;
    let (fallback_url, fallback_calls, fallback_requests) =
        serve_openai_sequence_with_requests(vec![openai_response("fallback")]).await;
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let gateway = Gateway::new(crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .expect("Gateway");
    let model = "thinking-failover-model";
    let route_id = configure_route_with_protocol(
        &gateway,
        model,
        &[failed_url, fallback_url],
        "custom",
        "openai-compatible",
    )
    .await;
    let route = gateway
        .admin()
        .list_models()
        .await
        .expect("Routes")
        .into_iter()
        .find(|route| route.id == route_id)
        .expect("thinking failover Route");
    let targets = route
        .targets
        .iter()
        .enumerate()
        .map(|(index, target)| {
            let mut map = target.thinking_level_map.clone();
            map.iter_mut()
                .find(|row| row.level == stravia_runtime_contract::thinking::ThinkingLevel::Medium)
                .expect("medium row")
                .control = stravia_runtime_contract::thinking::TargetThinkingControl::Effort {
                value: if index == 0 { "low" } else { "high" }.into(),
            };
            crate::db::models::CreateTarget {
                thinking_level_map: map,
                ..crate::db::models::CreateTarget::from_target_config(target)
            }
        })
        .collect();
    gateway
        .admin()
        .update_model(
            &route.model_id,
            crate::db::models::UpdateRoute {
                targets: Some(targets),
                ..Default::default()
            },
        )
        .await
        .expect("override per-Target thinking controls");

    let mut user = stravia_runtime_contract::protocol::ir::AiItem::output_text("hello");
    user.role = stravia_runtime_contract::protocol::ir::Role::User;
    let mut request = AiRequest::new(model, vec![user]);
    request.reasoning.level = Some(stravia_runtime_contract::thinking::ThinkingLevel::Medium);
    let response = execute_request_with_headers(
        gateway.clone(),
        authorized_headers(&gateway).await,
        request,
        OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        "/v1/chat/completions",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let _ = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("fallback response");
    assert_eq!(failed_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
    {
        let fallback_requests = fallback_requests.lock();
        assert!(fallback_requests[0].contains("\"reasoning_effort\":\"high\""));
    }
    close_test_gateway(gateway, data_dir).await;
}
