use super::*;

mod metadata;

#[tokio::test]
async fn protocol_violations_never_cool_the_target_before_or_after_commit() {
    use serde_json::{Value, json};
    use stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (_dir, gateway, key) =
        gateway_with_protocol_url("protocol-test", true, None, "open-responses", url).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(tokio::sync::Notify::new());
    let server = tokio::spawn({
        let calls = calls.clone();
        let release = release.clone();
        async move {
            let resource = |status| {
                response_resource_snapshot(
                    "resp_test",
                    "upstream-model",
                    status,
                    vec![],
                    Value::Null,
                    Value::Null,
                    Value::Null,
                )
            };
            let event = |name: &str, seq, mut payload: Value| {
                payload["type"] = json!(name);
                payload["sequence_number"] = json!(seq);
                format!("event: {name}\ndata: {payload}\n\n")
            };
            for attempt in 0..=18 {
                let (mut socket, _) = listener.accept().await.unwrap();
                drain_test_http_request(&mut socket).await;
                calls.fetch_add(1, Ordering::SeqCst);
                let mut prefix = event(
                    "response.created",
                    0,
                    json!({"response":resource("in_progress")}),
                );
                let committed = (6..12).contains(&attempt);
                if committed {
                    let data = json!({"output_index":0,"item":{"type":"configuration_update","reasoning":{"effort":"high"}}});
                    prefix += &event("response.output_item.added", 1, data.clone());
                    prefix += &event("response.output_item.done", 2, data);
                }
                let tail = if attempt == 18 {
                    event(
                        "response.completed",
                        1,
                        json!({"response":resource("completed")}),
                    )
                } else {
                    event(
                        "response.output_item.added",
                        if committed { 3 } else { 1 },
                        json!({"output_index":usize::from(committed),"item":{"type":"unknown_bare_call","id":"bad"}}),
                    )
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{prefix}",
                    prefix.len() + tail.len()
                );
                socket.write_all(head.as_bytes()).await.unwrap();
                if committed {
                    release.notified().await;
                }
                socket.write_all(tail.as_bytes()).await.unwrap();
            }
        }
    });
    let execute = |purpose| {
        use stravia_runtime_contract::protocol::ir::{AiItem, MessageContent, Role};
        let mut request = AiRequest::new(
            "protocol-test",
            vec![AiItem {
                role: Role::User,
                content: MessageContent::Text("hello".to_owned().into()),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            }],
        );
        request.stream.enabled = true;
        let mut input = TurnInput::new(Principal::new(key.id.clone()), request);
        input.purpose = purpose;
        gateway.model_turn.execute(input)
    };
    // 六次提交前、六次提交后、六次独立压缩；三条失败路径都不应消耗预算。
    for attempt in 1..=18 {
        let result = execute(if attempt > 12 {
            ModelTurnPurpose::Compact
        } else {
            ModelTurnPurpose::Generation
        })
        .await;
        let error = if !(7..=12).contains(&attempt) {
            result.err().expect("protocol violation before output")
        } else {
            let mut turn = result.expect("first item commits the stream");
            release.notify_one();
            turn.output
                .by_ref()
                .collect::<Vec<_>>()
                .await
                .pop()
                .unwrap()
                .unwrap_err()
        };
        assert_eq!(error.code, "STRAVIA_STREAM_PARSE_ERROR");
        assert_eq!(error.upstream_status, Some(502));
        assert_eq!(calls.load(Ordering::SeqCst), attempt);
    }
    let turn = execute(ModelTurnPurpose::Generation)
        .await
        .expect("Target remains eligible");
    assert!(matches!(
        turn.output.collect::<Vec<_>>().await.last(),
        Some(Ok(CanonicalEvent::Completed(_)))
    ));
    server.await.unwrap();
}

#[tokio::test]
async fn execute_fails_over_before_canonical_output_and_returns_the_locked_target() {
    let (failed_url, failed_calls) =
        serve_openai_status(500, serde_json::json!({"error": {"message": "retry"}})).await;
    let (fallback_url, fallback_calls) = serve_openai_response(serde_json::json!({
        "id": "chatcmpl-fallback",
        "object": "chat.completion",
        "created": 1,
        "model": "upstream-model",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "fallback"},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 3, "completion_tokens": 4, "total_tokens": 7}
    }))
    .await;
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let (gateway, key_id, [_, fallback_id]) =
        failover_fixture(&data_dir, "failover-model", failed_url, fallback_url, 0).await;
    let turn = gateway
        .model_turn
        .execute(TurnInput::new(
            Principal::new(key_id),
            AiRequest::new("failover-model", Vec::new()),
        ))
        .await
        .expect("fallback Model Turn");
    let locked_provider = turn.route.provider_id.clone();
    let events = turn.output.collect::<Vec<_>>().await;

    assert_eq!(locked_provider, fallback_id);
    assert_eq!(failed_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
    assert!(
        events
            .iter()
            .any(|event| { matches!(event, Ok(CanonicalEvent::Delta(_))) })
    );
    assert!(matches!(
        events.last(),
        Some(Ok(CanonicalEvent::Completed(response)))
            if response.output_text() == "fallback"
    ));
}

async fn failover_fixture(
    data_dir: &tempfile::TempDir,
    model: &str,
    primary_url: String,
    fallback_url: String,
    retry_budget: i32,
) -> (Gateway, String, [String; 2]) {
    let gateway = Gateway::new(GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .expect("Gateway");
    let admin = gateway.admin();
    let mut providers = Vec::new();
    for (name, base_url) in [("primary", primary_url), ("fallback", fallback_url)] {
        let provider = admin
            .create_provider(CreateProvider {
                name: Some(name.into()),
                source: ProviderSourceInput::Custom {
                    vendor: "custom".into(),
                    channel: "default".into(),
                    protocol: Some("openai-compatible".into()),
                    base_url,
                    models_source: None,
                    static_models: None,
                },
                credential: ProviderCredentialInput::ApiKey {
                    value: "test-provider-key".into(),
                },
                vendor_options: Default::default(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            })
            .await
            .expect("Provider");
        providers.push(provider);
    }
    for provider in &providers {
        add_test_provider_model(&gateway, &provider.id).await;
    }
    admin
        .create_model(CreateRoute {
            purpose: crate::db::models::RoutePurpose::Inference,
            model_id: model.into(),
            display_name: None,
            balance: Some("traffic_equalization".into()),
            targets: providers
                .iter()
                .enumerate()
                .map(|(index, provider)| CreateTarget {
                    enabled: true,
                    provider_id: provider.id.clone(),
                    worker_id: None,
                    worker_engine_id: None,
                    model: "upstream-model".into(),
                    priority: Some((providers.len() - index) as i32),
                    first_token_timeout_ms: None,
                    target_retry_budget: Some(retry_budget),
                    target_cooldown_ms: None,
                    max_queue_wait_ms: None,
                    config_mode: None,
                    thinking_level_map: Vec::new(),
                })
                .collect(),
            default_thinking_level: None,
            billing: None,
        })
        .await
        .expect("Model");
    let key = admin
        .create_api_key(crate::db::models::CreateApiKey {
            project_id: None,
            key: None,
            name: "Failover key".into(),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: false,
            spend_reset_policy: None,
            spend_limit: None,
        })
        .await
        .expect("API key");

    (
        gateway,
        key.id,
        [providers[0].id.clone(), providers[1].id.clone()],
    )
}

#[tokio::test]
async fn http_continuation_not_retained_by_zdr_replays_full_request_once() {
    let (base_url, captured) = serve_zdr_then_responses_stream().await;
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let gateway = Gateway::new(GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .expect("Gateway");
    let admin = gateway.admin();
    let provider = admin
        .create_provider(CreateProvider {
            name: Some("ZDR".into()),
            source: ProviderSourceInput::Custom {
                vendor: "xai".into(),
                channel: "default".into(),
                protocol: Some("open-responses".into()),
                base_url,
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::ApiKey {
                value: "test-provider-key".into(),
            },
            vendor_options: Default::default(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await
        .expect("Provider");
    add_test_provider_model(&gateway, &provider.id).await;
    admin
        .create_model(CreateRoute {
            purpose: crate::db::models::RoutePurpose::Inference,
            model_id: "zdr-model".into(),
            display_name: None,
            balance: None,
            targets: vec![CreateTarget {
                provider_id: provider.id,
                worker_id: None,
                worker_engine_id: None,
                model: "upstream-model".into(),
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
        .expect("Model");
    let key = admin
        .create_api_key(crate::db::models::CreateApiKey {
            project_id: None,
            key: None,
            name: "ZDR key".into(),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: false,
            spend_reset_policy: None,
            spend_limit: None,
        })
        .await
        .expect("API key");
    let executor = LiveModelTurnExecutor::new(
        gateway,
        crate::router::continuation::ScriptedContinuation::hit("resp-zdr"),
    );
    let mut request = AiRequest::new(
        "zdr-model",
        vec![stravia_runtime_contract::protocol::ir::AiItem {
            role: stravia_runtime_contract::protocol::ir::Role::User,
            content: stravia_runtime_contract::protocol::ir::MessageContent::Text(
                "follow-up".to_owned().into(),
            ),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }],
    );
    request.stream.enabled = true;
    request.meta.source_protocol =
        Some(stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24);

    let turn = executor
        .execute(TurnInput::new(Principal::new(key.id), request))
        .await
        .expect("ZDR continuation falls back to full replay");
    let events = turn.output.collect::<Vec<_>>().await;
    assert!(matches!(
        events.last(),
        Some(Ok(CanonicalEvent::Completed(response)))
            if response.id == "resp-replayed"
    ));

    let captured = captured.lock();
    assert_eq!(captured.len(), 2);
    assert_eq!(captured[0]["previous_response_id"], "resp-zdr");
    assert!(captured[1].get("previous_response_id").is_none());
}

#[tokio::test]
async fn execute_does_not_fail_over_after_the_first_canonical_delta() {
    let (partial_url, partial_calls) = serve_incomplete_openai_stream(6).await;
    let (fallback_url, fallback_calls) = serve_openai_response(serde_json::json!({
        "id": "chatcmpl-fallback",
        "object": "chat.completion",
        "created": 1,
        "model": "upstream-model",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "must not run"},
            "finish_reason": "stop"
        }]
    }))
    .await;
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let (gateway, key_id, [primary_id, fallback_id]) =
        failover_fixture(&data_dir, "stream-lock-model", partial_url, fallback_url, 5).await;
    let mut request = AiRequest::new("stream-lock-model", Vec::new());
    request.stream.enabled = true;

    for failure_count in 1..=6 {
        let turn = gateway
            .model_turn
            .execute(TurnInput::new(
                Principal::new(key_id.clone()),
                request.clone(),
            ))
            .await
            .expect("streaming Model Turn locks the first Target");
        assert_eq!(turn.route.provider_id, primary_id);
        let mut output = turn.output;
        let events = output.by_ref().collect::<Vec<_>>().await;

        assert!(events.iter().any(
            |event| matches!(event, Ok(CanonicalEvent::Delta(AiStreamDelta::TextDelta(text))) if text == "partial")
        ));
        assert!(matches!(
            events.last(),
            Some(Err(ModelTurnError { code, .. })) if code == "upstream_stream_error"
        ));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Ok(CanonicalEvent::Completed(_))))
        );
        for _ in 0..3 {
            assert!(output.next().await.is_none());
        }
        assert_eq!(partial_calls.load(Ordering::SeqCst), failure_count);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 0);
    }
    let recovered = gateway
        .model_turn
        .execute(TurnInput::new(
            Principal::new(key_id),
            AiRequest::new("stream-lock-model", Vec::new()),
        ))
        .await
        .expect("sixth failure makes the next request choose fallback");
    assert_eq!(recovered.route.provider_id, fallback_id);
    let events = recovered.output.collect::<Vec<_>>().await;
    assert!(matches!(
        events.last(),
        Some(Ok(CanonicalEvent::Completed(_)))
    ));
    assert_eq!(partial_calls.load(Ordering::SeqCst), 6);
    assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn clean_empty_stream_eof_caps_same_target_retries_and_fails_over() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind cohere provider");
    let address = listener.local_addr().expect("cohere address");
    let primary_calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&primary_calls);
    tokio::spawn(async move {
        for _ in 0..6 {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let mut request = vec![0_u8; 16 * 1024];
            let _ = socket.read(&mut request).await.expect("read request");
            observed.fetch_add(1, Ordering::SeqCst);
            let frame =
                "event: message-start\ndata: {\"type\":\"message-start\",\"id\":\"msg-empty\"}\n\n";
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{frame}",
                frame.len()
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write empty stream");
        }
    });
    let primary_url = format!("http://{address}/v2");
    let (fallback_url, fallback_calls) = serve_openai_response(serde_json::json!({
        "id": "chatcmpl-fallback",
        "object": "chat.completion",
        "created": 1,
        "model": "upstream-model",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "fallback"},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 3, "completion_tokens": 4, "total_tokens": 7}
    }))
    .await;
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let gateway = Gateway::new(GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .expect("Gateway");
    let admin = gateway.admin();
    let primary = admin
        .create_provider(CreateProvider {
            name: Some("primary-cohere".into()),
            source: ProviderSourceInput::Custom {
                vendor: "cohere".into(),
                channel: "default".into(),
                protocol: Some("cohere".into()),
                base_url: primary_url,
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::ApiKey {
                value: "test-provider-key".into(),
            },
            vendor_options: Default::default(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await
        .expect("primary Provider");
    let fallback = admin
        .create_provider(CreateProvider {
            name: Some("fallback-openai".into()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".into(),
                channel: "default".into(),
                protocol: Some("openai-compatible".into()),
                base_url: fallback_url,
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::ApiKey {
                value: "test-provider-key".into(),
            },
            vendor_options: Default::default(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await
        .expect("fallback Provider");
    for provider in [&primary, &fallback] {
        add_test_provider_model(&gateway, &provider.id).await;
    }
    admin
        .create_model(CreateRoute {
            purpose: crate::db::models::RoutePurpose::Inference,
            model_id: "empty-eof-failover-model".into(),
            display_name: None,
            balance: Some("traffic_equalization".into()),
            targets: vec![
                CreateTarget {
                    enabled: true,
                    provider_id: primary.id.clone(),
                    worker_id: None,
                    worker_engine_id: None,
                    model: "upstream-model".into(),
                    priority: Some(2),
                    first_token_timeout_ms: None,
                    target_retry_budget: Some(5),
                    target_cooldown_ms: None,
                    max_queue_wait_ms: None,
                    config_mode: None,
                    thinking_level_map: Vec::new(),
                },
                CreateTarget {
                    enabled: true,
                    provider_id: fallback.id.clone(),
                    worker_id: None,
                    worker_engine_id: None,
                    model: "upstream-model".into(),
                    priority: Some(1),
                    first_token_timeout_ms: None,
                    target_retry_budget: Some(0),
                    target_cooldown_ms: None,
                    max_queue_wait_ms: None,
                    config_mode: None,
                    thinking_level_map: Vec::new(),
                },
            ],
            default_thinking_level: None,
            billing: None,
        })
        .await
        .expect("Model");
    let key = admin
        .create_api_key(crate::db::models::CreateApiKey {
            project_id: None,
            key: None,
            name: "Empty EOF failover key".into(),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: false,
            spend_reset_policy: None,
            spend_limit: None,
        })
        .await
        .expect("API key");

    let mut request = AiRequest::new("empty-eof-failover-model", Vec::new());
    request.stream.enabled = true;
    let turn = gateway
        .model_turn
        .execute(TurnInput::new(Principal::new(key.id), request))
        .await
        .expect("clean empty EOF should retry once and fail over");
    assert_eq!(turn.route.provider_id, fallback.id);
    let events = turn.output.collect::<Vec<_>>().await;
    assert!(matches!(
        events.last(),
        Some(Ok(CanonicalEvent::Completed(response))) if response.output_text() == "fallback"
    ));
    assert_eq!(primary_calls.load(Ordering::SeqCst), 2);
    assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
}
