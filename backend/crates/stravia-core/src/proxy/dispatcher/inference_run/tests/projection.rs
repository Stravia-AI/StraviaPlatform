use super::*;

#[tokio::test]
async fn custom_provider_can_require_reasoning_content_on_every_assistant_turn() {
    use axum::Json;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use serde_json::{Value, json};

    let (captured_tx, mut captured_rx) = tokio::sync::mpsc::unbounded_channel();
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let captured_tx = captured_tx.clone();
            async move {
                let valid = body["messages"].as_array().unwrap().iter().all(|message| {
                    message["role"] != "assistant"
                        || message
                            .get("reasoning_content")
                            .is_some_and(Value::is_string)
                });
                captured_tx.send(body).unwrap();
                if valid {
                    Json(openai_response("accepted reasoning history")).into_response()
                } else {
                    (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error": {
                            "type": "invalid_request_error",
                            "message": "Every assistant message requires a string reasoning_content"
                        }})),
                    )
                        .into_response()
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let data_dir = tempfile::tempdir().unwrap();
    let gateway = Gateway::new(crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .unwrap();
    let model = "custom-reasoning-history";
    configure_route(&gateway, model, &[format!("http://{address}/v1")]).await;
    let provider = gateway.admin().list_providers().await.unwrap().remove(0);
    gateway
        .admin()
        .update_provider(
            &provider.id,
            crate::db::models::UpdateProvider {
                vendor_options: Some(serde_json::Map::from_iter([(
                    "ensure_reasoning_field".into(),
                    json!(true),
                )])),
                ..Default::default()
            },
        )
        .await
        .expect("save the base Custom reasoning compatibility option");

    let authorization = authorized_headers(&gateway)
        .await
        .get(header::AUTHORIZATION)
        .unwrap()
        .clone();
    let router = crate::proxy::server::create_router(gateway.clone());
    let response = router
        .clone()
        .oneshot(
            Request::post("/v1/chat/completions")
                .header("content-type", "application/json")
                .header(header::AUTHORIZATION, authorization)
                .body(Body::from(
                    json!({
                        "model": model,
                        "messages": [
                            {"role": "user", "content": "first question"},
                            {"role": "assistant", "content": "ordinary reply"},
                            {"role": "assistant", "content": "null reasoning", "reasoning_content": null},
                            {"role": "assistant", "content": "empty reasoning", "reasoning_content": ""},
                            {"role": "assistant", "content": "planning", "tool_calls": [
                                {"id": "call_weather", "type": "function", "function": {"name": "weather", "arguments": "{\"city\":\"Paris\"}"}},
                                {"id": "call_clock", "type": "function", "function": {"name": "clock", "arguments": "{}"}}
                            ]},
                            {"role": "tool", "tool_call_id": "call_weather", "content": "sunny"},
                            {"role": "tool", "tool_call_id": "call_clock", "content": "noon"},
                            {"role": "assistant", "content": "final reply", "reasoning_content": "  preserve this reasoning exactly\n"},
                            {"role": "user", "content": "continue"}
                        ]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let delivered = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&delivered)
    );
    let delivered: Value = serde_json::from_slice(&delivered).unwrap();
    assert_eq!(
        delivered["choices"][0]["message"]["content"],
        "accepted reasoning history"
    );

    let body = captured_rx.recv().await.unwrap();
    let messages = body["messages"].as_array().unwrap();
    for (content, reasoning) in [
        ("ordinary reply", ""),
        ("null reasoning", ""),
        ("empty reasoning", ""),
        ("planning", ""),
        ("final reply", "  preserve this reasoning exactly\n"),
    ] {
        let message = messages
            .iter()
            .find(|message| message["content"] == content)
            .unwrap_or_else(|| panic!("missing assistant turn {content}: {messages:?}"));
        assert_eq!(message["reasoning_content"], reasoning, "{content}");
    }
    let calls = messages
        .iter()
        .flat_map(|message| message["tool_calls"].as_array().into_iter().flatten())
        .map(|call| {
            (
                call["id"].as_str().unwrap(),
                (
                    call["function"]["name"].as_str().unwrap(),
                    serde_json::from_str::<Value>(call["function"]["arguments"].as_str().unwrap())
                        .unwrap(),
                ),
            )
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(
        calls,
        std::collections::BTreeMap::from([
            ("call_weather", ("weather", json!({"city": "Paris"}))),
            ("call_clock", ("clock", json!({}))),
        ])
    );
    for (id, result) in [("call_weather", "sunny"), ("call_clock", "noon")] {
        let message = messages
            .iter()
            .find(|message| message["role"] == "tool" && message["tool_call_id"] == id)
            .unwrap();
        assert_eq!(message["content"], result, "{id}");
    }
    assert!(
        messages
            .iter()
            .filter(|message| message["role"] != "assistant")
            .all(|message| !message
                .as_object()
                .unwrap()
                .contains_key("reasoning_content"))
    );
    drop(router);
    server.abort();
    close_test_gateway(gateway, data_dir).await;
}

#[tokio::test]
async fn custom_provider_round_trip_maps_the_supported_reasoning_field() {
    use axum::Json;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use serde_json::{Value, json};

    let (captured_tx, mut captured_rx) = tokio::sync::mpsc::unbounded_channel();
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let captured_tx = captured_tx.clone();
            async move {
                let messages = body["messages"].as_array().unwrap();
                let valid = messages.iter().all(|message| {
                    message["role"] != "assistant"
                        || (message["reasoning"].is_string()
                            && message.get("reasoning_content").is_none())
                });
                let final_turn = messages
                    .iter()
                    .any(|message| message["tool_call_id"] == "call_echo");
                captured_tx.send(body).unwrap();
                if !valid {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error": {
                            "type": "invalid_request_error",
                            "message": "Assistant history requires reasoning, not reasoning_content"
                        }})),
                    )
                        .into_response();
                }
                let mut response = openai_response(if final_turn { "finished" } else { "calling" });
                response["choices"][0]["message"]["reasoning"] = json!(if final_turn {
                    "done thinking"
                } else {
                    "  mapped thought\n"
                });
                if !final_turn {
                    response["choices"][0]["message"]["tool_calls"] = json!([{
                        "id": "call_echo",
                        "type": "function",
                        "function": {"name": "echo", "arguments": "{\"value\":\"yes\"}"}
                    }]);
                    response["choices"][0]["finish_reason"] = json!("tool_calls");
                }
                Json(response).into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let data_dir = tempfile::tempdir().unwrap();
    let gateway = Gateway::new(crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .unwrap();
    let model = "custom-reasoning-field";
    configure_route(&gateway, model, &[format!("http://{address}/v1")]).await;
    let provider = gateway.admin().list_providers().await.unwrap().remove(0);
    gateway
        .admin()
        .update_provider(
            &provider.id,
            crate::db::models::UpdateProvider {
                vendor_options: Some(serde_json::Map::from_iter([
                    ("reasoning_field".into(), json!("reasoning")),
                    ("ensure_reasoning_field".into(), json!(true)),
                ])),
                ..Default::default()
            },
        )
        .await
        .expect("save the selected upstream reasoning field");
    let authorization = authorized_headers(&gateway)
        .await
        .get(header::AUTHORIZATION)
        .unwrap()
        .clone();
    let router = crate::proxy::server::create_router(gateway.clone());
    let request = |messages: Value| {
        Request::post("/v1/chat/completions")
            .header("content-type", "application/json")
            .header(header::AUTHORIZATION, authorization.clone())
            .body(Body::from(
                json!({"model": model, "messages": messages}).to_string(),
            ))
            .unwrap()
    };
    let mut history = json!([
        {"role": "user", "content": "old question"},
        {"role": "assistant", "content": "foreign answer"},
        {"role": "user", "content": "call echo"}
    ]);
    let response = router
        .clone()
        .oneshot(request(history.clone()))
        .await
        .unwrap();
    let status = response.status();
    let delivered = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&delivered)
    );
    let delivered: Value = serde_json::from_slice(&delivered).unwrap();
    let assistant = delivered["choices"][0]["message"].clone();
    assert!(assistant["content"].as_str().unwrap().contains("calling"));
    assert_eq!(assistant["tool_calls"][0]["id"], "call_echo");
    let first = captured_rx.recv().await.unwrap();
    assert_eq!(first["messages"][1]["reasoning"], "");

    let messages = history.as_array_mut().unwrap();
    messages.push(assistant);
    messages.push(json!({"role": "tool", "tool_call_id": "call_echo", "content": "yes"}));
    messages.push(json!({"role": "user", "content": "finish"}));
    let response = router.clone().oneshot(request(history)).await.unwrap();
    let status = response.status();
    let delivered = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&delivered)
    );
    let delivered: Value = serde_json::from_slice(&delivered).unwrap();
    assert!(
        delivered["choices"][0]["message"]["content"]
            .as_str()
            .unwrap()
            .contains("finished")
    );
    let replayed = captured_rx.recv().await.unwrap();
    let messages = replayed["messages"].as_array().unwrap();
    assert!(messages.iter().any(|message| {
        message["role"] == "assistant" && message["reasoning"] == "  mapped thought\n"
    }));
    assert!(
        messages
            .iter()
            .filter(|message| message["role"] == "assistant")
            .all(|message| message["reasoning"].is_string()
                && message.get("reasoning_content").is_none())
    );
    assert!(messages.iter().any(|message| {
        message["role"] == "tool"
            && message["tool_call_id"] == "call_echo"
            && message["content"] == "yes"
    }));
    drop(router);
    server.abort();
    close_test_gateway(gateway, data_dir).await;
}

#[tokio::test]
async fn responses_delivered_protected_thinking_replay_preserves_parent() {
    use axum::Json;
    use axum::response::IntoResponse;
    use serde_json::{Value, json};

    for (readable, replay) in [
        (false, "echo"),
        (true, "echo"),
        (false, "stateless"),
        (true, "stateless"),
    ] {
        let parts = if readable {
            json!([{"text": "public summary", "thought": true, "thoughtSignature": "protected-signature"}, {"text": "answer"}])
        } else {
            json!([{"text": "", "thought": true, "thoughtSignature": "protected-signature"}, {"text": "answer"}])
        };
        let upstream = json!({"candidates": [{"content": {"role": "model", "parts": parts}, "finishReason": "STOP"}]});
        let upstream_requests = Arc::new(parking_lot::Mutex::new(Vec::<Value>::new()));
        let app = Router::new().fallback({
            let upstream_requests = Arc::clone(&upstream_requests);
            move |uri: axum::http::Uri, Json(body): Json<Value>| {
                let upstream = upstream.clone();
                let upstream_requests = Arc::clone(&upstream_requests);
                async move {
                    upstream_requests.lock().push(body);
                    if uri.path().contains("streamGenerateContent") {
                        (
                            [(header::CONTENT_TYPE, "text/event-stream")],
                            format!("data: {upstream}\n\n"),
                        )
                            .into_response()
                    } else {
                        Json(upstream).into_response()
                    }
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let data_dir = tempfile::tempdir().unwrap();
        let gateway = Gateway::new(crate::config::GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..Default::default()
        })
        .await
        .unwrap();
        let model = "protected-thinking-parent";
        configure_route_with_protocol(
            &gateway,
            model,
            &[format!("http://{address}")],
            "custom",
            "google-gemini",
        )
        .await;
        let headers = authorized_headers(&gateway).await;
        let authorization = headers.get(header::AUTHORIZATION).unwrap();
        let router = crate::proxy::server::create_router(gateway.clone());
        let mut events = gateway.observation.subscribe(0);
        let mut input = vec![json!({"role": "user", "content": "question"})];
        let mut parent = None;
        for stream in [true, false, true, false] {
            let response = router
                .clone()
                .oneshot(
                    Request::post("/v1/responses")
                        .header("content-type", "application/json")
                        .header(header::AUTHORIZATION, authorization.clone())
                        .body(Body::from(
                            json!({"model": model, "input": input, "stream": stream}).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
            let delivered: Value = if stream {
                std::str::from_utf8(&body)
                    .unwrap()
                    .lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .filter_map(|data| serde_json::from_str::<Value>(data).ok())
                    .find(|event| event["type"] == "response.completed")
                    .unwrap()["response"]
                    .clone()
            } else {
                serde_json::from_slice(&body).unwrap()
            };
            assert!(!delivered.to_string().contains("protected-signature"));
            let delivered_output = delivered["output"].as_array().unwrap().clone();
            let reasoning = delivered_output
                .iter()
                .filter(|item| item["type"] == "reasoning")
                .collect::<Vec<_>>();
            assert_eq!(reasoning.len(), 1, "{delivered}");
            assert!(
                reasoning[0]["encrypted_content"]
                    .as_str()
                    .is_some_and(|token| token.starts_with("<!-- Stravia Ref · ")),
                "readable={readable}, stream={stream}: {delivered}"
            );
            assert!(
                !reasoning[0]["content"].to_string().contains("<!--sh:")
                    && !reasoning[0]["summary"].to_string().contains("<!--sh:")
                    && !reasoning[0]["content"].to_string().contains("<!--sp:")
                    && !reasoning[0]["summary"].to_string().contains("<!--sp:")
                    && !reasoning[0]["content"]
                        .to_string()
                        .contains("<!-- Stravia ")
                    && !reasoning[0]["summary"]
                        .to_string()
                        .contains("<!-- Stravia ")
                    && !reasoning[0]["content"].to_string().contains("[Stravia · ")
                    && !reasoning[0]["summary"].to_string().contains("[Stravia · "),
                "readable={readable}, stream={stream}: {delivered}"
            );
            wait_for_observed_run_finish(&mut events).await;
            let forest = gateway
                .observation
                .query_forest(Default::default())
                .await
                .unwrap();
            let mut found = None;
            let mut user_inputs = 0;
            for interaction in forest.roots.iter().flat_map(|root| &root.interactions) {
                let detail = gateway
                    .observation
                    .get_interaction(&interaction.id, Default::default())
                    .await
                    .unwrap()
                    .unwrap();
                user_inputs += detail
                    .runs
                    .iter()
                    .flat_map(|run| &run.events)
                    .filter(|event| event.kind == "user_input_recorded")
                    .count();
                if let Some(run) = detail
                    .runs
                    .iter()
                    .find(|run| run.generation_node_id.as_deref() == delivered["id"].as_str())
                {
                    found = Some(run.generation_parent_id.clone());
                }
            }
            // Strict parent discovery compares the whole reasoning item, so a client that drops
            // the readable preview (`stateless`) starts a new root; the protected block is still
            // restored from the token, which the upstream request check below proves.
            if replay == "echo" || !readable {
                assert_eq!(
                    found.unwrap(),
                    parent,
                    "readable={readable}, replay={replay}, stream={stream}"
                );
                assert_eq!(
                    user_inputs, 1,
                    "full replay does not resubmit the original user delta"
                );
            }
            parent = delivered["id"].as_str().map(str::to_owned);
            for mut item in delivered_output {
                if replay == "stateless" && item["type"] == "reasoning" {
                    // Codex and the AI SDK (`store=false`) drop readable reasoning `content`.
                    item.as_object_mut().unwrap().remove("content");
                }
                input.push(item);
            }
            input.push(json!({"role": "assistant", "content": "continue"}));
        }
        let upstream_requests = upstream_requests.lock().clone();
        assert_eq!(
            upstream_requests.len(),
            4,
            "readable={readable}, replay={replay}"
        );
        for (turn, request) in upstream_requests.iter().enumerate().skip(1) {
            assert!(
                request.to_string().contains("protected-signature"),
                "readable={readable}, replay={replay}, turn={turn}: signature must be restored from the Marker token: {request}"
            );
        }
        server.abort();
    }
}

#[tokio::test]
async fn responses_thinking_paragraphs_replay_original_parts_through_chat() {
    use axum::Json;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use parking_lot::Mutex;
    use serde_json::{Value, json};

    fn snapshot(status: &str, output: Vec<Value>) -> Value {
        stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot(
            "resp-paragraphs",
            "provider-model",
            status,
            output,
            Value::Null,
            Value::Null,
            Value::Null,
        )
    }

    fn sse(items: &[Value]) -> String {
        let mut events = vec![json!({
            "type": "response.created", "response": snapshot("in_progress", Vec::new())
        })];
        for (output_index, item) in items.iter().enumerate() {
            let mut started = item.clone();
            started["summary"] = json!([]);
            started["content"] = json!([]);
            events.push(json!({
                "type": "response.output_item.added", "output_index": output_index,
                "item": started
            }));
            for (summary_index, part) in item["summary"].as_array().unwrap().iter().enumerate() {
                events.push(json!({
                    "type": "response.reasoning_summary_part.added", "output_index": output_index,
                    "item_id": item["id"], "summary_index": summary_index,
                    "part": {"type": "summary_text", "text": ""}
                }));
                let text = part["text"].as_str().unwrap();
                // An empty delta must not make a paragraph; splitting a bold heading must
                // not create a boundary inside the same semantic part either.
                for delta in [&text[..4], "", &text[4..]] {
                    events.push(json!({
                        "type": "response.reasoning_summary_text.delta", "output_index": output_index,
                        "item_id": item["id"], "summary_index": summary_index, "delta": delta
                    }));
                }
                events.push(json!({
                    "type": "response.reasoning_summary_text.done", "output_index": output_index,
                    "item_id": item["id"], "summary_index": summary_index, "text": text
                }));
                events.push(json!({
                    "type": "response.reasoning_summary_part.done", "output_index": output_index,
                    "item_id": item["id"], "summary_index": summary_index, "part": part
                }));
            }
            events.push(json!({
                "type": "response.output_item.done", "output_index": output_index, "item": item
            }));
        }
        events.push(json!({"type": "response.completed", "response": snapshot("completed", items.to_vec())}));
        let mut body = String::new();
        for (sequence, mut event) in events.into_iter().enumerate() {
            event["sequence_number"] = json!(sequence);
            body.push_str(&format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            ));
        }
        body.push_str("data: [DONE]\n\n");
        body
    }

    #[derive(Clone)]
    struct Fixture {
        requests: Arc<Mutex<Vec<Value>>>,
        items: Vec<Value>,
    }

    async fn handle(State(fixture): State<Fixture>, Json(body): Json<Value>) -> Response {
        let first = {
            let mut requests = fixture.requests.lock();
            requests.push(body.clone());
            requests.len() == 1
        };
        let items = if first { fixture.items } else { Vec::new() };
        if body["stream"] == true {
            ([(header::CONTENT_TYPE, "text/event-stream")], sse(&items)).into_response()
        } else {
            Json(snapshot("completed", items)).into_response()
        }
    }

    // Ignore transport-only friendly tags, not source whitespace. This models the
    // visible Markdown and also permits comparing independently generated references.
    fn visible(mut carrier: &str) -> String {
        let mut result = String::new();
        while let Some(start) = carrier
            .find("[Stravia · ")
            .or_else(|| carrier.find("[/Stravia]"))
        {
            result.push_str(&carrier[..start]);
            let end = carrier[start..]
                .find(']')
                .expect("closed friendly badge tag")
                + start
                + 1;
            carrier = &carrier[end..];
        }
        result.push_str(carrier);
        result
    }

    let parts = [
        " \r\n**First heading**\r\nbody with trailing space ",
        "**Second heading**\r\nsecond body ",
        "Full reasoning\r\nwith original whitespace \n",
        "**Public heading**\r\npublic body\r\n ",
    ];
    let items = vec![
        json!({
            "type": "reasoning", "id": "rs_protected",
            "summary": [
                {"type": "summary_text", "text": parts[0]},
                {"type": "summary_text", "text": parts[1]}
            ],
            "content": [{"type": "reasoning_text", "text": parts[2]}],
            "encrypted_content": "opaque-paragraph-cipher"
        }),
        json!({
            "type": "reasoning", "id": "rs_public",
            "summary": [{"type": "summary_text", "text": parts[3]}],
            "content": []
        }),
    ];
    let mut displays = Vec::new();
    for stream in [true, false] {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .route("/v1/responses", post(handle))
            .with_state(Fixture {
                requests: Arc::clone(&requests),
                items: items.clone(),
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let data_dir = tempfile::tempdir().unwrap();
        let gateway = Gateway::new(crate::config::GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..Default::default()
        })
        .await
        .unwrap();
        let model = "thinking-paragraph-replay";
        configure_route_with_protocol(
            &gateway,
            model,
            &[format!("http://{address}/v1")],
            "custom",
            "open-responses",
        )
        .await;
        let headers = authorized_headers(&gateway).await;
        let response = execute_protocol_request(
            gateway.clone(),
            model,
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            "/v1/chat/completions",
            stream,
        )
        .await;
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let message = if stream {
            let mut reasoning = String::new();
            let mut content = String::new();
            for data in std::str::from_utf8(&body)
                .unwrap()
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
            {
                if data == "[DONE]" {
                    continue;
                }
                let event: Value = serde_json::from_str(data).expect("Chat SSE JSON");
                let delta = &event["choices"][0]["delta"];
                if let Some(text) = delta["reasoning_content"].as_str() {
                    reasoning.push_str(text);
                }
                if let Some(text) = delta["content"].as_str() {
                    content.push_str(text);
                }
            }
            json!({"role": "assistant", "reasoning_content": reasoning, "content": content})
        } else {
            let response: Value = serde_json::from_slice(&body).unwrap();
            response["choices"][0]["message"].clone()
        };
        let reasoning = message["reasoning_content"]
            .as_str()
            .expect("visible thinking");
        let displayed = visible(reasoning);
        let mut previous_end = None;
        for part in parts {
            let start = displayed.find(part).unwrap_or_else(|| panic!("source bytes changed or delta boundary inserted: stream={stream}, {displayed:?}"));
            if let Some(end) = previous_end {
                let gap: &str = &displayed[end..start];
                assert!(
                    gap.contains("\n\n"),
                    "independent thinking parts require a Markdown paragraph: stream={stream}, gap={gap:?}, {displayed:?}"
                );
            }
            previous_end = Some(start + part.len());
        }
        let carriers = format!(
            "{reasoning}{}",
            message["content"].as_str().unwrap_or_default()
        );
        let unique_refs: std::collections::HashSet<String> =
            crate::history_marker::history_marker_references(&[
                stravia_runtime_contract::protocol::ir::AiItem::thinking(&carriers, None),
            ])
            .into_iter()
            .collect();
        assert_eq!(
            unique_refs.len(),
            2,
            "one recoverable marker per independent block, not per summary part: {carriers}"
        );
        displays.push(displayed);

        let request = stravia_protocol_codec::transform::ProtocolTransform::global()
            .bind(
                OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
                OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            )
            .unwrap()
            .decode_request(json!({
                "model": model,
                "messages": [
                    {"role": "user", "content": "test"}, message,
                    {"role": "user", "content": "continue"}
                ]
            }))
            .expect("decode the actual client assistant message");
        let response = execute_non_stream_request_with_headers(gateway, headers, request).await;
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let captured = requests.lock();
        assert_eq!(
            captured.len(),
            2,
            "one original generation and one continuation"
        );
        let input = captured[1]["input"].as_array().expect("Responses input");
        // Marker 恢复不携带可回放的上游条目 ID。REQUEST 中受保护推理只保留
        // summary 与密文，原 content 段落紧随其后降级为无推理 ID/meta 的正文；
        // 完整输入比较同时禁止展示用段落分隔符泄漏为额外文本。
        assert_eq!(
            input,
            &vec![
                json!({
                    "type": "message", "role": "user",
                    "content": [{"type": "input_text", "text": "test"}]
                }),
                json!({
                    "type": "reasoning",
                    "summary": items[0]["summary"],
                    "content": [],
                    "encrypted_content": items[0]["encrypted_content"]
                }),
                json!({
                    "type": "message", "role": "assistant",
                    "content": [{"type": "output_text", "text": parts[2]}]
                }),
                json!({
                    "type": "message", "role": "assistant",
                    "content": [{"type": "output_text", "text": parts[3]}]
                }),
                json!({
                    "type": "message", "role": "user",
                    "content": [{"type": "input_text", "text": "continue"}]
                }),
            ],
            "replay preserves original reasoning bytes and order without display-only whitespace: stream={stream}"
        );
        let upstream = captured[1].to_string();
        assert!(
            !upstream.contains(crate::history_marker::HISTORY_MARKER_PREFIX),
            "{upstream}"
        );
        assert!(
            !upstream.contains(crate::history_marker::PROJECTION_DELIMITER_PREFIX),
            "{upstream}"
        );
        server.abort();
    }
    assert_eq!(
        displays[0], displays[1],
        "streaming and unary Markdown agree"
    );
}

#[tokio::test]
async fn non_stream_projection_matches_ordered_content_and_replays_canonical_history() {
    let platform_round = serde_json::json!({
        "id": "chatcmpl-projected-platform",
        "object": "chat.completion",
        "created": 1,
        "model": "provider-model",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "reasoning_content": "R1",
                "content": "C1",
                "tool_calls": [{
                    "id": "platform-call",
                    "type": "function",
                    "function": {
                        "name": "stravia__ordered_tool",
                        "arguments": "{\"index\":1}"
                    }
                }]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": {
            "prompt_tokens": 1,
            "completion_tokens": 1,
            "total_tokens": 2
        }
    });
    let final_round = serde_json::json!({
        "id": "chatcmpl-projected-final",
        "object": "chat.completion",
        "created": 1,
        "model": "provider-model",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "reasoning_content": "R2",
                "content": "C2"
            },
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": 2,
            "completion_tokens": 2,
            "total_tokens": 4
        }
    });
    let (base_url, provider_calls, requests) = serve_openai_sequence_with_requests(vec![
        platform_round,
        final_round,
        openai_response("after replay"),
    ])
    .await;
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let tool_calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let (expose_tool_hook, _request_hook_rounds) = ExposeOrderedToolHook::counting();
    let gateway = crate::Gateway::builder(crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .hook(Arc::new(expose_tool_hook))
    .platform_tool(Arc::new(OrderedTool {
        calls: Arc::clone(&tool_calls),
    }))
    .build()
    .await
    .expect("Gateway");
    configure_route(&gateway, "projected-platform", &[base_url]).await;
    let headers = authorized_headers(&gateway).await;

    let initial_request = AiRequest::new(
        "projected-platform",
        vec![stravia_runtime_contract::protocol::ir::AiItem {
            role: stravia_runtime_contract::protocol::ir::Role::User,
            content: stravia_runtime_contract::protocol::ir::MessageContent::Text(
                "test".to_owned().into(),
            ),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }],
    );
    let response =
        execute_non_stream_request_with_headers(gateway.clone(), headers.clone(), initial_request)
            .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("projected response body");
    let body: serde_json::Value = serde_json::from_slice(&body).expect("projected response JSON");
    let reasoning = body["choices"][0]["message"]["reasoning_content"]
        .as_str()
        .expect("reasoning_content");
    let content = body["choices"][0]["message"]["content"]
        .as_str()
        .expect("content");
    let c1 = content.find("C1").expect("first Text");
    let platform_marker = content
        .find(crate::history_marker::HISTORY_MARKER_PREFIX)
        .expect("content-carried Platform Marker");
    let thinking_start = content
        .find("<!-- Stravia Thinking · ")
        .expect("content-carried Thinking start tag");
    let r2 = content.find("> R2").expect("quoted Post-Text Thinking");
    let thinking_end = content
        .find("<!-- /Stravia -->")
        .expect("content-carried Thinking end tag");
    let c2 = content.rfind("C2").expect("second Text");
    assert!(
        c1 < platform_marker
            && platform_marker < thinking_start
            && thinking_start < r2
            && r2 < thinking_end
            && thinking_end < c2,
        "{content}"
    );
    assert_eq!(
        content.matches("<!-- Stravia Thinking · ").count(),
        1,
        "{content}"
    );
    assert_eq!(content.matches("<!-- /Stravia -->").count(), 1, "{content}");
    assert!(!content.contains(":text:"), "{content}");
    assert_eq!(
        crate::history_marker::history_marker_references(&[
            stravia_runtime_contract::protocol::ir::AiItem::output_text(content),
        ])
        .len(),
        2,
        "{content}"
    );

    assert_eq!(provider_calls.load(Ordering::SeqCst), 2);
    let second_body: serde_json::Value = {
        let captured = requests.lock();
        serde_json::from_str(
            captured[1]
                .split_once("\r\n\r\n")
                .expect("provider request body")
                .1,
        )
        .expect("provider request JSON")
    };
    let messages = second_body["messages"]
        .as_array()
        .expect("provider messages");
    let call_index = messages
        .iter()
        .position(|message| {
            message["tool_calls"][0]["id"]
                .as_str()
                .is_some_and(|id| id == "platform-call")
        })
        .expect("canonical platform assistant message");
    let result_index = messages
        .iter()
        .position(|message| message["tool_call_id"] == "platform-call")
        .expect("canonical platform result message");
    assert_eq!(messages[call_index]["reasoning_content"], "R1");
    assert_eq!(messages[call_index]["content"], "C1");
    assert!(call_index < result_index, "{messages:?}");
    assert!(
        !second_body
            .to_string()
            .contains(crate::history_marker::HISTORY_MARKER_PREFIX)
    );
    assert!(
        !second_body
            .to_string()
            .contains(crate::history_marker::PROJECTION_DELIMITER_PREFIX)
    );

    let replay_request = stravia_protocol_codec::registry::ProtocolRegistry::global()
        .adapter(&OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1)
        .expect("OpenAI Chat adapter")
        .decode_request(serde_json::json!({
            "model": "projected-platform",
            "messages": [
                {"role": "user", "content": "test"},
                {
                    "role": "assistant",
                    "reasoning_content": reasoning,
                    "content": content
                },
                {"role": "user", "content": "continue"}
            ]
        }))
        .expect("client replay request");
    let replay_response =
        execute_non_stream_request_with_headers(gateway, headers, replay_request).await;
    if replay_response.status() != StatusCode::OK {
        let status = replay_response.status();
        let error = to_bytes(replay_response.into_body(), usize::MAX)
            .await
            .expect("replay error body");
        panic!("{status}: {}", String::from_utf8_lossy(&error));
    }
    assert_eq!(provider_calls.load(Ordering::SeqCst), 3);

    let captured = requests.lock();
    let replay_body = captured[2]
        .split_once("\r\n\r\n")
        .expect("replay provider request body")
        .1;
    let replay_body: serde_json::Value =
        serde_json::from_str(replay_body).expect("replay provider request JSON");
    let replay_messages = replay_body["messages"]
        .as_array()
        .expect("replay provider messages");
    let message_text = |message: &serde_json::Value| {
        message["content"]
            .as_str()
            .map(str::to_string)
            .or_else(|| {
                message["content"].as_array().map(|parts| {
                    parts
                        .iter()
                        .filter_map(|part| part["text"].as_str())
                        .collect::<String>()
                })
            })
            .unwrap_or_default()
    };
    let call = replay_messages
        .iter()
        .position(|message| message["tool_calls"][0]["id"] == "platform-call")
        .expect("replayed Platform ToolCall");
    let result = replay_messages
        .iter()
        .position(|message| message["tool_call_id"] == "platform-call")
        .expect("replayed Platform ToolResult");
    let r2 = replay_messages
        .iter()
        .position(|message| message["reasoning_content"] == "R2")
        .expect("replayed R2");
    assert_eq!(
        replay_messages[call]["reasoning_content"], "R1",
        "{replay_messages:?}"
    );
    assert_eq!(message_text(&replay_messages[call]), "C1");
    assert_eq!(message_text(&replay_messages[r2]), "C2");
    assert!(call < result && result < r2, "{replay_messages:?}");
    let replay_wire = replay_body.to_string();
    assert!(
        !replay_wire.contains(crate::history_marker::HISTORY_MARKER_PREFIX),
        "{replay_wire}"
    );
    assert!(
        !replay_wire.contains(crate::history_marker::PROJECTION_DELIMITER_PREFIX),
        "{replay_wire}"
    );
}

#[tokio::test]
async fn failed_platform_call_and_successful_retry_preserve_marker_and_result_order() {
    let platform_round = |id: &str, reasoning: &str, text: &str, call_id: &str, index: u64| {
        serde_json::json!({
            "id": id,
            "model": "provider-model",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "reasoning_content": reasoning,
                    "content": text,
                    "tool_calls": [{
                        "id": call_id,
                        "type": "function",
                        "function": {
                            "name": "stravia__ordered_tool",
                            "arguments": serde_json::json!({"index": index}).to_string()
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {
                "prompt_tokens": 1,
                "completion_tokens": 1,
                "total_tokens": 2
            }
        })
    };
    let (base_url, provider_calls, requests) = serve_openai_sequence_with_requests(vec![
        platform_round("retry-1", "R1", "attempt one", "platform-call-1", 1),
        platform_round("retry-2", "R2", "attempt two", "platform-call-2", 2),
        serde_json::json!({
            "id": "retry-final",
            "model": "provider-model",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "reasoning_content": "R3",
                    "content": "final answer"
                },
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 1,
                "completion_tokens": 1,
                "total_tokens": 2
            }
        }),
    ])
    .await;
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let tool_calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let (expose_tool_hook, _request_hook_rounds) = ExposeOrderedToolHook::counting();
    let gateway = crate::Gateway::builder(crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .hook(Arc::new(expose_tool_hook))
    .platform_tool(Arc::new(RetryingOrderedTool {
        calls: Arc::clone(&tool_calls),
    }))
    .build()
    .await
    .expect("Gateway");
    configure_route(&gateway, "platform-retry-order", &[base_url]).await;

    let response = execute_non_stream(gateway, "platform-retry-order").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("retry response body");
    let body: serde_json::Value = serde_json::from_slice(&body).expect("retry response JSON");
    let content = body["choices"][0]["message"]["content"]
        .as_str()
        .expect("retry content");
    let platform_positions = content
        .match_indices(crate::history_marker::HISTORY_MARKER_PREFIX)
        .map(|(position, _)| position)
        .collect::<Vec<_>>();
    let thinking_positions = content
        .match_indices("<!-- Stravia Thinking · ")
        .map(|(position, _)| position)
        .collect::<Vec<_>>();
    assert_eq!(platform_positions.len(), 2, "{content}");
    assert_eq!(thinking_positions.len(), 2, "{content}");
    let first_attempt = content
        .find("attempt one")
        .expect("first attempt narration");
    let second_reasoning = content.find("> R2").expect("retry reasoning");
    let second_attempt = content.find("attempt two").expect("retry narration");
    let final_reasoning = content.find("> R3").expect("final reasoning");
    let final_answer = content.find("final answer").expect("final answer");
    assert!(
        first_attempt < platform_positions[0]
            && platform_positions[0] < thinking_positions[0]
            && thinking_positions[0] < second_reasoning
            && second_reasoning < second_attempt
            && second_attempt < platform_positions[1]
            && platform_positions[1] < thinking_positions[1]
            && thinking_positions[1] < final_reasoning
            && final_reasoning < final_answer,
        "{content}"
    );
    assert_eq!(provider_calls.load(Ordering::SeqCst), 3);
    assert_eq!(*tool_calls.lock(), vec![1, 2]);

    let captured = requests.lock();
    let third_body = captured[2]
        .split_once("\r\n\r\n")
        .expect("third provider request body")
        .1;
    let third_body: serde_json::Value =
        serde_json::from_str(third_body).expect("third provider request JSON");
    let messages = third_body["messages"]
        .as_array()
        .expect("third provider messages");
    let call_1 = messages
        .iter()
        .position(|message| message["tool_calls"][0]["id"] == "platform-call-1")
        .expect("first Platform ToolCall");
    let result_1 = messages
        .iter()
        .position(|message| message["tool_call_id"] == "platform-call-1")
        .expect("failed Platform ToolResult");
    let call_2 = messages
        .iter()
        .position(|message| message["tool_calls"][0]["id"] == "platform-call-2")
        .expect("retry Platform ToolCall");
    let result_2 = messages
        .iter()
        .position(|message| message["tool_call_id"] == "platform-call-2")
        .expect("successful Platform ToolResult");
    assert!(
        call_1 < result_1 && result_1 < call_2 && call_2 < result_2,
        "{messages:?}"
    );
}

#[tokio::test]
async fn platform_stream_projects_post_text_thinking_into_ordered_content() {
    let (base_url, provider_calls) = serve_sse_sequence(vec![
        openai_sse_projected_platform_leg(),
        openai_sse_reasoning_and_text("R2", "C2", 22, 2),
    ])
    .await;
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let tool_calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let (expose_tool_hook, _request_hook_rounds) = ExposeOrderedToolHook::counting();
    let gateway = crate::Gateway::builder(crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .hook(Arc::new(expose_tool_hook))
    .platform_tool(Arc::new(OrderedTool {
        calls: Arc::clone(&tool_calls),
    }))
    .build()
    .await
    .expect("Gateway");
    configure_route(&gateway, "projected-platform-stream", &[base_url]).await;

    let response = execute_stream(gateway, "projected-platform-stream").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("projected stream body");
    let body = String::from_utf8(body.to_vec()).expect("UTF-8 stream");
    let mut runs = Vec::<(&str, String)>::new();
    for event in body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .filter_map(|data| serde_json::from_str::<serde_json::Value>(data).ok())
    {
        let delta = &event["choices"][0]["delta"];
        let next = delta["reasoning_content"]
            .as_str()
            .filter(|text| !text.is_empty())
            .map(|text| ("reasoning", text))
            .or_else(|| {
                delta["content"]
                    .as_str()
                    .filter(|text| !text.is_empty())
                    .map(|text| ("content", text))
            });
        let Some((kind, text)) = next else {
            continue;
        };
        if let Some((last_kind, bytes)) = runs.last_mut()
            && *last_kind == kind
        {
            bytes.push_str(text);
        } else {
            runs.push((kind, text.to_owned()));
        }
    }

    assert_eq!(
        runs.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(),
        vec!["reasoning", "content"],
        "{body}"
    );
    assert!(
        runs[1]
            .1
            .contains(crate::history_marker::HISTORY_MARKER_PREFIX),
        "{body}"
    );
    assert_eq!(
        runs[1].1.matches("<!-- Stravia Thinking · ").count(),
        1,
        "one Post-Text Thinking block must use one Preview start tag: {body}"
    );
    assert_eq!(
        runs[1].1.matches("<!-- /Stravia -->").count(),
        1,
        "one Post-Text Thinking block must use one Preview end tag: {body}"
    );
    let content = &runs[1].1;
    let c1 = content.find("C1").expect("first Text");
    let platform_marker = content
        .find(crate::history_marker::HISTORY_MARKER_PREFIX)
        .expect("Platform Marker");
    let thinking_start = content
        .find("<!-- Stravia Thinking · ")
        .expect("Thinking start tag");
    let preview = content.find("> R2").expect("quoted Thinking preview");
    let thinking_end = content.find("<!-- /Stravia -->").expect("Thinking end tag");
    let c2 = content.rfind("C2").expect("second Text");
    assert!(
        c1 < platform_marker
            && platform_marker < thinking_start
            && thinking_start < preview
            && preview < thinking_end
            && thinking_end < c2,
        "{body}"
    );
    assert_eq!(provider_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn post_text_thinking_without_tool_call_gets_its_own_ordered_marker() {
    let (base_url, provider_calls) =
        serve_sse_sequence(vec![openai_sse_text_thinking_text()]).await;
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let (expose_tool_hook, _request_hook_rounds) = ExposeOrderedToolHook::counting();
    let gateway = crate::Gateway::builder(crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .hook(Arc::new(expose_tool_hook))
    .platform_tool(Arc::new(OrderedTool {
        calls: Arc::new(parking_lot::Mutex::new(Vec::new())),
    }))
    .build()
    .await
    .expect("Gateway");
    configure_route(&gateway, "post-text-thinking", &[base_url]).await;

    let response = execute_stream(gateway, "post-text-thinking").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("Post-Text Thinking stream body");
    let body = String::from_utf8(body.to_vec()).expect("UTF-8 stream");
    let content = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .filter_map(|data| serde_json::from_str::<serde_json::Value>(data).ok())
        .filter_map(|event| {
            event["choices"][0]["delta"]["content"]
                .as_str()
                .map(str::to_owned)
        })
        .collect::<String>();

    let c1 = content.find("C1").expect("first Text");
    let thinking_start = content
        .find("<!-- Stravia Thinking · ")
        .expect("Thinking start tag");
    let preview = content.find("> R2").expect("quoted Thinking preview");
    let thinking_end = content.find("<!-- /Stravia -->").expect("Thinking end tag");
    let c2 = content.rfind("C2").expect("second Text");
    assert!(
        c1 < thinking_start
            && thinking_start < preview
            && preview < thinking_end
            && thinking_end < c2,
        "{body}"
    );
    assert_eq!(
        crate::history_marker::history_marker_references(&[
            stravia_runtime_contract::protocol::ir::AiItem::output_text(&content),
        ])
        .len(),
        1,
        "{body}"
    );
    assert_eq!(provider_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn platform_stream_projection_matrix_for_registered_generation_ingresses() {
    let protocols = [
        (
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            "/v1/chat/completions",
        ),
        (OPEN_RESPONSES_2026_04_24, "/v1/responses"),
        (ANTHROPIC_MESSAGES_2023_06_01, "/v1/messages"),
        (
            GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
            "/v1beta/models/test:streamGenerateContent",
        ),
    ];
    let responses = protocols
        .iter()
        .flat_map(|_| {
            [
                openai_sse_projected_platform_leg(),
                openai_sse_reasoning_and_text("R2", "C2", 22, 2),
            ]
        })
        .collect::<Vec<_>>();
    let (base_url, provider_calls) = serve_sse_sequence(responses).await;
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let tool_calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let (expose_tool_hook, _request_hook_rounds) = ExposeOrderedToolHook::counting();
    let gateway = crate::Gateway::builder(crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .hook(Arc::new(expose_tool_hook))
    .platform_tool(Arc::new(OrderedTool {
        calls: Arc::clone(&tool_calls),
    }))
    .build()
    .await
    .expect("Gateway");
    configure_route(&gateway, "platform-stream-matrix", &[base_url]).await;

    for (ingress, path) in protocols {
        let response = execute_protocol_request(
            gateway.clone(),
            "platform-stream-matrix",
            ingress,
            path,
            true,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK, "{ingress}");
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("protocol stream body");
        let body = String::from_utf8(body.to_vec()).expect("UTF-8 stream");
        let mut runs = Vec::<(&str, String)>::new();
        for event in body
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter(|data| *data != "[DONE]")
            .filter_map(|data| serde_json::from_str::<serde_json::Value>(data).ok())
        {
            let next = if ingress == OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1 {
                let delta = &event["choices"][0]["delta"];
                delta["reasoning_content"]
                    .as_str()
                    .map(|text| ("reasoning", text))
                    .or_else(|| delta["content"].as_str().map(|text| ("content", text)))
            } else if ingress == OPEN_RESPONSES_2026_04_24 {
                match event["type"].as_str() {
                    Some("response.reasoning.delta")
                    | Some("response.reasoning_text.delta")
                    | Some("response.reasoning_summary_text.delta") => {
                        event["delta"].as_str().map(|text| ("reasoning", text))
                    }
                    Some("response.output_text.delta") => {
                        event["delta"].as_str().map(|text| ("content", text))
                    }
                    _ => None,
                }
            } else if ingress == ANTHROPIC_MESSAGES_2023_06_01 {
                match event
                    .pointer("/delta/type")
                    .and_then(serde_json::Value::as_str)
                {
                    Some("thinking_delta") => event
                        .pointer("/delta/thinking")
                        .and_then(serde_json::Value::as_str)
                        .map(|text| ("reasoning", text)),
                    Some("text_delta") => event
                        .pointer("/delta/text")
                        .and_then(serde_json::Value::as_str)
                        .map(|text| ("content", text)),
                    _ => None,
                }
            } else {
                let part = event.pointer("/candidates/0/content/parts/0");
                part.and_then(|part| {
                    part["text"].as_str().map(|text| {
                        if part["thought"].as_bool() == Some(true) {
                            ("reasoning", text)
                        } else {
                            ("content", text)
                        }
                    })
                })
            };
            let Some((kind, text)) = next.filter(|(_, text)| !text.is_empty()) else {
                continue;
            };
            if let Some((last_kind, bytes)) = runs.last_mut()
                && *last_kind == kind
            {
                bytes.push_str(text);
            } else {
                runs.push((kind, text.to_owned()));
            }
        }

        if ingress == OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1 {
            assert_eq!(
                runs.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(),
                vec!["reasoning", "content"],
                "{ingress}: {body}"
            );
            assert!(
                runs[1].1.contains("C1")
                    && runs[1]
                        .1
                        .contains(crate::history_marker::HISTORY_MARKER_PREFIX)
                    && runs[1].1.contains("> R2")
                    && runs[1].1.ends_with("C2"),
                "{ingress}: {body}"
            );
        } else {
            assert_eq!(
                runs.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(),
                vec!["reasoning", "content", "reasoning", "content"],
                "{ingress}: {body}"
            );
            let first_thinking = &runs[0].1;
            assert_eq!(
                first_thinking, "R1",
                "lossless Thinking stays native: {body}"
            );
            if ingress == OPEN_RESPONSES_2026_04_24 {
                let terminal = body
                    .lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .filter_map(|data| serde_json::from_str::<serde_json::Value>(data).ok())
                    .find(|event| event["type"] == "response.completed")
                    .expect("Responses terminal output");
                let output = terminal["response"]["output"]
                    .as_array()
                    .expect("terminal items");
                let first = output
                    .iter()
                    .find(|item| item["type"] == "reasoning")
                    .expect("native terminal reasoning");
                assert!(
                    first
                        .get("encrypted_content")
                        .is_none_or(serde_json::Value::is_null),
                    "{body}"
                );
                assert!(
                    first
                        .get("signature")
                        .is_none_or(serde_json::Value::is_null),
                    "{body}"
                );
                let public = first["content"]
                    .as_array()
                    .expect("OUTPUT native reasoning content")
                    .iter()
                    .filter_map(|part| part["text"].as_str())
                    .collect::<String>();
                assert_eq!(
                    public.trim_matches('\n'),
                    first_thinking.trim_matches('\n'),
                    "stream and terminal public reasoning agree: {body}"
                );
            }
            assert_eq!(runs[1].1, "C1", "{ingress}: {body}");
            let has_platform_marker = if ingress == OPEN_RESPONSES_2026_04_24 {
                body.contains(crate::history_marker::HISTORY_MARKER_PREFIX)
            } else {
                body.contains(
                    stravia_runtime_contract::protocol::ir::STRAVIA_SIGNATURE_MARKER_PREFIX,
                )
            };
            assert!(
                has_platform_marker && runs[2].1.contains("R2"),
                "{ingress}: {body}"
            );
            assert_eq!(runs[3].1, "C2", "{ingress}: {body}");
        }
    }
    assert_eq!(provider_calls.load(Ordering::SeqCst), 8);
    assert_eq!(tool_calls.lock().len(), 4);
}

#[tokio::test]
async fn exposed_platform_tools_preserve_visible_text_and_thinking_order() {
    let (base_url, provider_calls) =
        serve_sse_sequence(vec![openai_sse_reasoning_and_text("R1", "C1", 11, 2)]).await;
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let tool_calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let (expose_tool_hook, _request_hook_rounds) = ExposeOrderedToolHook::counting();
    let gateway = crate::Gateway::builder(crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .hook(Arc::new(expose_tool_hook))
    .platform_tool(Arc::new(OrderedTool {
        calls: Arc::clone(&tool_calls),
    }))
    .build()
    .await
    .expect("Gateway");
    configure_route(&gateway, "non-platform-stream", &[base_url]).await;

    let response = execute_stream(gateway, "non-platform-stream").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("non-Platform stream body");
    let body = String::from_utf8(body.to_vec()).expect("UTF-8 stream");
    let visible = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .filter_map(|data| serde_json::from_str::<serde_json::Value>(data).ok())
        .filter_map(|event| {
            let delta = &event["choices"][0]["delta"];
            delta["reasoning_content"]
                .as_str()
                .map(|text| ("reasoning", text.to_owned()))
                .or_else(|| {
                    delta["content"]
                        .as_str()
                        .map(|text| ("content", text.to_owned()))
                })
        })
        .filter(|(_, text)| !text.is_empty())
        .collect::<Vec<_>>();

    let text_start = visible
        .iter()
        .position(|(kind, _)| *kind == "content")
        .unwrap();
    assert!(
        visible[..text_start]
            .iter()
            .all(|(kind, _)| *kind == "reasoning")
    );
    assert!(
        visible[..text_start]
            .iter()
            .any(|(_, text)| text.contains("R1"))
    );
    assert_eq!(
        &visible[text_start..],
        &[("content", "C1".to_string())],
        "{body}"
    );
    assert_eq!(provider_calls.load(Ordering::SeqCst), 1);
    assert!(tool_calls.lock().is_empty());
}

#[tokio::test]
async fn anthropic_redacted_thinking_replays_through_responses_downstream() {
    use axum::Json;
    use axum::extract::State;
    use axum::response::IntoResponse;
    use serde_json::{Value, json};

    #[derive(Clone)]
    struct Upstream {
        requests: Arc<parking_lot::Mutex<Vec<Value>>>,
        content: Vec<Value>,
        stop_reason: &'static str,
    }

    fn message(id: &str, content: &[Value], stop_reason: &str) -> Value {
        json!({
            "id": id, "type": "message", "role": "assistant", "model": "provider-model",
            "content": content, "stop_reason": stop_reason, "stop_sequence": null,
            "usage": {"input_tokens": 1, "output_tokens": 1}
        })
    }

    fn sse(id: &str, content: &[Value], stop_reason: &str) -> String {
        let mut events = vec![json!({
            "type": "message_start",
            "message": {
                "id": id, "type": "message", "role": "assistant", "model": "provider-model",
                "content": [], "stop_reason": null, "stop_sequence": null,
                "usage": {"input_tokens": 1, "output_tokens": 0}
            }
        })];
        for (index, block) in content.iter().enumerate() {
            match block["type"].as_str().unwrap() {
                "thinking" => {
                    events.push(json!({"type": "content_block_start", "index": index,
                        "content_block": {"type": "thinking", "thinking": "", "signature": ""}}));
                    if block["thinking"] != "" {
                        events.push(json!({"type": "content_block_delta", "index": index,
                            "delta": {"type": "thinking_delta", "thinking": block["thinking"]}}));
                    }
                    events.push(json!({"type": "content_block_delta", "index": index,
                        "delta": {"type": "signature_delta", "signature": block["signature"]}}));
                }
                "redacted_thinking" => events.push(json!({
                    "type": "content_block_start", "index": index, "content_block": block
                })),
                "text" => {
                    events.push(json!({"type": "content_block_start", "index": index,
                        "content_block": {"type": "text", "text": ""}}));
                    events.push(json!({"type": "content_block_delta", "index": index,
                        "delta": {"type": "text_delta", "text": block["text"]}}));
                }
                "tool_use" => {
                    events.push(json!({"type": "content_block_start", "index": index,
                        "content_block": {"type": "tool_use", "id": block["id"],
                            "name": block["name"], "input": {}}}));
                    events.push(json!({"type": "content_block_delta", "index": index,
                        "delta": {"type": "input_json_delta",
                            "partial_json": block["input"].to_string()}}));
                }
                other => panic!("unsupported fixture block {other}"),
            }
            events.push(json!({"type": "content_block_stop", "index": index}));
        }
        events.push(json!({"type": "message_delta",
            "delta": {"stop_reason": stop_reason, "stop_sequence": null},
            "usage": {"output_tokens": 2}}));
        events.push(json!({"type": "message_stop"}));
        events
            .into_iter()
            .map(|event| {
                format!(
                    "event: {}\ndata: {event}\n\n",
                    event["type"].as_str().unwrap()
                )
            })
            .collect()
    }

    async fn handle(
        State(upstream): State<Upstream>,
        Json(body): Json<Value>,
    ) -> axum::response::Response {
        let first = {
            let mut requests = upstream.requests.lock();
            requests.push(body.clone());
            requests.len() == 1
        };
        let (id, content, stop_reason) = if first {
            ("msg_first", upstream.content.clone(), upstream.stop_reason)
        } else {
            (
                "msg_second",
                vec![json!({"type": "text", "text": "done"})],
                "end_turn",
            )
        };
        if body["stream"] == true {
            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                sse(id, &content, stop_reason),
            )
                .into_response()
        } else {
            Json(message(id, &content, stop_reason)).into_response()
        }
    }

    let thinking =
        json!({"type": "thinking", "thinking": "visible reasoning", "signature": "SIG-VISIBLE"});
    let redacted = json!({"type": "redacted_thinking", "data": "OPAQUE-REDACTED"});
    let tool_use =
        json!({"type": "tool_use", "id": "toolu_read", "name": "read", "input": {"path": "a"}});
    let text = json!({"type": "text", "text": "answer"});
    let empty_thinking = json!({"type": "thinking", "thinking": "", "signature": "SIG-VISIBLE"});
    let scenarios = [
        (
            "signature-only+tool",
            vec![empty_thinking, tool_use.clone()],
            "tool_use",
        ),
        (
            "thinking+redacted+tool",
            vec![thinking.clone(), redacted.clone(), tool_use.clone()],
            "tool_use",
        ),
        (
            "redacted+thinking+tool",
            vec![redacted.clone(), thinking.clone(), tool_use.clone()],
            "tool_use",
        ),
        (
            "redacted+text",
            vec![redacted.clone(), text.clone()],
            "end_turn",
        ),
    ];

    for (name, content, stop_reason) in scenarios {
        for (stream, replay) in [
            (true, "echo"),
            (false, "echo"),
            (true, "stateless"),
            (false, "stateless"),
        ] {
            let name = format!("{name}/{replay}");
            let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let app = Router::new()
                .fallback(axum::routing::post(handle))
                .with_state(Upstream {
                    requests: Arc::clone(&requests),
                    content: content.clone(),
                    stop_reason,
                });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let data_dir = tempfile::tempdir().unwrap();
            let gateway = Gateway::new(crate::config::GatewayConfig {
                data_dir: data_dir.path().to_path_buf(),
                ..Default::default()
            })
            .await
            .unwrap();
            let model = "anthropic-redacted-replay";
            configure_route_with_protocol(
                &gateway,
                model,
                &[format!("http://{address}")],
                "custom",
                "anthropic-messages",
            )
            .await;
            let headers = authorized_headers(&gateway).await;
            let authorization = headers.get(header::AUTHORIZATION).unwrap();
            let router = crate::proxy::server::create_router(gateway.clone());
            let tools = json!([{"type": "function", "name": "read",
                "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}}]);
            let mut input = Vec::new();
            input.push(json!({"role": "user", "content": "question"}));
            for turn in 0..2 {
                let response = router
                    .clone()
                    .oneshot(
                        Request::post("/v1/responses")
                            .header("content-type", "application/json")
                            .header(header::AUTHORIZATION, authorization.clone())
                            .body(Body::from(
                                json!({"model": model, "input": input, "stream": stream, "tools": tools})
                                    .to_string(),
                            ))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let status = response.status();
                let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
                assert_eq!(
                    status,
                    StatusCode::OK,
                    "{name} stream={stream}: {}",
                    String::from_utf8_lossy(&body)
                );
                if turn == 1 {
                    break;
                }
                let delivered: Value = if stream {
                    std::str::from_utf8(&body)
                        .unwrap()
                        .lines()
                        .filter_map(|line| line.strip_prefix("data: "))
                        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
                        .find(|event| event["type"] == "response.completed")
                        .unwrap_or_else(|| {
                            panic!(
                                "{name}: no response.completed in {}",
                                String::from_utf8_lossy(&body)
                            )
                        })["response"]
                        .clone()
                } else {
                    serde_json::from_slice(&body).unwrap()
                };
                if stream {
                    let added = std::str::from_utf8(&body)
                        .unwrap()
                        .lines()
                        .filter_map(|line| line.strip_prefix("data: "))
                        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
                        .filter(|event| event["type"] == "response.output_item.added")
                        .map(|event| {
                            (
                                event["output_index"].as_u64().unwrap(),
                                event["item"]["type"].clone(),
                            )
                        })
                        .collect::<Vec<_>>();
                    let completed = delivered["output"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .enumerate()
                        .map(|(index, item)| (index as u64, item["type"].clone()))
                        .collect::<Vec<_>>();
                    assert_eq!(
                        added,
                        completed,
                        "{name} stream={stream}: streamed item positions must match completed history in {}",
                        String::from_utf8_lossy(&body)
                    );
                }
                let wire = delivered.to_string();
                assert!(
                    !wire.contains("OPAQUE-REDACTED"),
                    "{name} stream={stream}: {wire}"
                );
                assert!(
                    !wire.contains("SIG-VISIBLE"),
                    "{name} stream={stream}: {wire}"
                );
                let delivered_output = delivered["output"].as_array().unwrap().clone();
                let output_types = delivered_output
                    .iter()
                    .map(|item| item["type"].as_str().unwrap())
                    .collect::<Vec<_>>();
                let expected_types = content
                    .iter()
                    .map(|block| match block["type"].as_str().unwrap() {
                        "thinking" | "redacted_thinking" => "reasoning",
                        "tool_use" => "function_call",
                        "text" => "message",
                        other => panic!("unsupported fixture block {other}"),
                    })
                    .collect::<Vec<_>>();
                assert_eq!(
                    output_types, expected_types,
                    "{name} stream={stream}: client history must preserve upstream item order"
                );
                let reasoning_count = delivered_output
                    .iter()
                    .filter(|item| item["type"] == "reasoning")
                    .count();
                let protected_count = content
                    .iter()
                    .filter(|block| {
                        matches!(
                            block["type"].as_str(),
                            Some("thinking" | "redacted_thinking")
                        )
                    })
                    .count();
                assert_eq!(
                    reasoning_count, protected_count,
                    "{name} stream={stream}: one reasoning item per protected block: {wire}"
                );
                for item in delivered_output
                    .iter()
                    .filter(|item| item["type"] == "reasoning")
                {
                    assert!(
                        item["id"].as_str().is_some_and(|id| id.starts_with("rs_")),
                        "{name} stream={stream}: reasoning carrier id {}",
                        item["id"]
                    );
                    // Stateless clients echo only `encrypted_content`; the Marker must ride there.
                    assert!(
                        item["encrypted_content"]
                            .as_str()
                            .is_some_and(|token| token.starts_with("<!-- Stravia Ref · ")),
                        "{name} stream={stream}: marker token missing from {item}"
                    );
                    assert!(
                        !item["content"].to_string().contains("<!--sh:")
                            && !item["summary"].to_string().contains("<!--sh:")
                            && !item["content"].to_string().contains("<!--sp:")
                            && !item["summary"].to_string().contains("<!--sp:")
                            && !item["content"].to_string().contains("<!-- Stravia ")
                            && !item["summary"].to_string().contains("<!-- Stravia ")
                            && !item["content"].to_string().contains("[Stravia · ")
                            && !item["summary"].to_string().contains("[Stravia · "),
                        "{name} stream={stream}: marker text leaked into readable reasoning {item}"
                    );
                }
                for mut item in delivered_output {
                    if replay == "stateless" && item["type"] == "reasoning" {
                        // Codex and the AI SDK (`store=false`) drop readable reasoning `content`.
                        item.as_object_mut().unwrap().remove("content");
                    }
                    input.push(item);
                }
                if stop_reason == "tool_use" {
                    input.push(json!({"type": "function_call_output", "call_id": "toolu_read", "output": "ok"}));
                } else {
                    input.push(json!({"role": "user", "content": "continue"}));
                }
            }
            let requests = requests.lock().clone();
            assert_eq!(requests.len(), 2, "{name} stream={stream}");
            let assistant = requests[1]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .rev()
                .find(|message| message["role"] == "assistant");
            let replayed = assistant.map(|message| message["content"].clone());
            assert_eq!(
                replayed,
                Some(json!(content)),
                "{name} stream={stream}: upstream must receive the original protected blocks in order"
            );
            server.abort();
            close_test_gateway(gateway, data_dir).await;
        }
    }
}
