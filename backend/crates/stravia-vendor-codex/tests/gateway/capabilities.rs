use super::*;
use crate::vendor_plugin_artifacts::install_distributed_vendor_plugin;
use stravia_admin::GatewayAdminExt;
use stravia_core::db::models::UpsertOAuthCredential;

#[tokio::test]
async fn manually_installed_codex_component_reuses_one_connection_for_search_and_image()
-> anyhow::Result<()> {
    let harness = TestHarness::new().await?;
    install_distributed_vendor_plugin(&harness.gateway, "openai-codex").await?;
    let descriptor = harness
        .gateway
        .admin()
        .list_vendor_metadata()
        .await?
        .into_iter()
        .map(|card| card.descriptor)
        .find(|descriptor| descriptor.provider_id == "openai-codex")
        .expect("manually installed OpenAI Codex provider profile");
    let codex = descriptor
        .channels
        .iter()
        .find(|channel| channel.id == "codex")
        .expect("Codex channel");
    assert!(codex.capabilities.contains(&Capability::Infer));
    assert!(codex.capabilities.contains(&Capability::Search));
    assert!(codex.capabilities.contains(&Capability::MediaImage));

    let upstream = LocalUpstream::start().await?;
    let provider = harness
        .gateway
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: "Local Codex component".into(),
            vendor: Some("openai-codex".into()),
            protocol: "open-responses".into(),
            base_url: upstream.url.clone(),
            preset_key: Some("openai".into()),
            channel: Some("codex".into()),
            models_source: None,
            static_models: Some("gpt-5.4".into()),
            api_key: String::new(),
            adapter_credentials: "{}".into(),
            vendor_options: "{}".into(),
            auth_mode: "oauth".into(),
            proxy_mode: "none".to_string(),
        })
        .await?;
    harness
        .gateway
        .storage
        .oauth_credentials()
        .upsert(
            &provider.id,
            UpsertOAuthCredential {
                driver_key: "openai-codex".into(),
                scheme: "oauth_auth_code_pkce".into(),
                access_token: "controlled-codex-token-not-production".into(),
                resource_url: Some(upstream.url.clone()),
                ..UpsertOAuthCredential::default()
            },
        )
        .await?;
    // Static IDs do not prove hosted image support; declare the fixture's
    // capabilities explicitly instead of relying on model-name inference.
    harness
        .gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            "gpt-5.4",
            CreateManualProviderModel {
                metadata: json!({
                    "id": "gpt-5.4",
                    "name": "GPT-5.4",
                    "capabilities": ["infer", "search", "media_image"],
                    "modalities": {"input": ["text", "image"], "output": ["text", "image"]},
                    "limit": {"context": 272000, "output": 128000},
                    "cost": {"input": 2.5, "output": 15.0}
                }),
                template_id: None,
            },
        )
        .await?;
    let route = create_route(
        &harness.gateway,
        "codex-multi-capability",
        vec![(&provider, "gpt-5.4", 10)],
        0,
        stravia_core::db::models::RoutePurpose::Inference,
    )
    .await?;
    let search_route = create_route(
        &harness.gateway,
        "codex-search-capability",
        vec![(&provider, "gpt-5.4", 10)],
        0,
        stravia_core::db::models::RoutePurpose::WebSearch,
    )
    .await?;
    let image_route = create_route(
        &harness.gateway,
        "codex-image-capability",
        vec![(&provider, "gpt-5.4", 10)],
        0,
        stravia_core::db::models::RoutePurpose::ImageGeneration,
    )
    .await?;
    configure_external_search(&harness.gateway, &search_route.model_id).await?;
    configure_image_generation(&harness.gateway, &image_route.model_id).await?;
    harness
        .allow_routes(vec![route.id.to_string(), image_route.id.to_string()])
        .await?;

    upstream
        .push_responses_stream(
            stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot(
                "resp_infer_fixture", "gpt-5.4", "completed",
                vec![json!({
                    "id":"msg_infer_fixture","type":"message","role":"assistant","status":"completed",
                    "content":[{"type":"output_text","text":"Codex inference completed","annotations":[]}]
                })],
                Value::Null,
                Value::Null,
                json!({
                    "input_tokens":2,"input_tokens_details":{"cached_tokens":0},
                    "output_tokens":3,"output_tokens_details":{"reasoning_tokens":0},
                    "total_tokens":5
                }),
            ),
        )
        .await;
    let turn_context = json!({
        "installation_id":"spoofed-installation",
        "session_id":"spoofed-session",
        "thread_id":"spoofed-thread",
        "window_id":"spoofed-window",
        "turn_id":"spoofed-turn",
        "custom_hint":"native-consumer-context"
    })
    .to_string();
    let declared_headers = [
        ("X-CODEX-BETA-FEATURES", "native-beta"),
        ("X-CODEX-INSTALLATION-ID", "client-installation"),
        ("X-CODEX-TURN-METADATA", turn_context.as_str()),
        ("X-CODEX-TURN-STATE", "native-turn-state"),
        ("X-CODEX-WINDOW-ID", "raw-window"),
    ];
    let mut infer_request = reqwest::Client::new()
        .post(harness.endpoint.trim_end_matches("/mcp").to_owned() + "/v1/responses")
        .bearer_auth(&harness.token)
        .header("cookie", "client-session=never-upstream")
        .header("idempotency-key", "public-client-request")
        .header("x-session-id", "shared-client-session")
        .header("session_id", "lower-priority-client-session")
        .header("x-client-request-id", "independent-request-correlation")
        .header("x-undeclared-plugin-context", "never-upstream");
    for (name, value) in &declared_headers {
        infer_request = infer_request.header(*name, *value);
    }
    let inferred = infer_request
        .json(&json!({
            "model":route.model_id,
            "input":"Codex inference through Wasm",
            "temperature":0.2,
            "top_p":0.9,
            "max_output_tokens":256,
            "parallel_tool_calls":false,
            "metadata":{"verification":"canonical-final"},
            "prompt_cache_key":"canonical-final-smoke",
            "prompt_cache_retention":"24h",
            "store":false
        }))
        .send()
        .await?;
    let infer_status = inferred.status();
    let infer_body: Value = inferred.json().await?;
    assert!(infer_status.is_success(), "{infer_body}");
    assert!(
        infer_body["output"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| {
                item["content"].as_array().is_some_and(|content| {
                    content
                        .iter()
                        .any(|part| part["text"] == "Codex inference completed")
                })
            }))
    );

    upstream
        .push_responses_stream(
            stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot(
                "resp_child_fixture", "gpt-5.4", "completed",
                vec![json!({
                    "id":"msg_child_fixture","type":"message","role":"assistant","status":"completed",
                    "content":[{"type":"output_text","text":"Follow-up retained full history","annotations":[]}]
                })],
                Value::Null,
                Value::Null,
                json!({
                    "input_tokens":8,"input_tokens_details":{"cached_tokens":0},
                    "output_tokens":4,"output_tokens_details":{"reasoning_tokens":0},
                    "total_tokens":12
                }),
            ),
        )
        .await;
    let child = reqwest::Client::new()
        .post(harness.endpoint.trim_end_matches("/mcp").to_owned() + "/v1/responses")
        .bearer_auth(&harness.token)
        .header("x-session-id", "shared-client-session")
        .header("x-client-request-id", "child-request-correlation")
        .json(&json!({
            "model":route.model_id,
            "previous_response_id":infer_body["id"],
            "input":"Continue the prior Codex exchange",
            "store":false
        }))
        .send()
        .await?;
    let child_status = child.status();
    let child_body: Value = child.json().await?;
    assert!(child_status.is_success(), "{child_body}");
    assert!(child_body["output"].as_array().is_some_and(|items| {
        items.iter().any(|item| {
            item["content"].as_array().is_some_and(|content| {
                content
                    .iter()
                    .any(|part| part["text"] == "Follow-up retained full history")
            })
        })
    }));

    upstream
        .push_responses_stream(json!({
            "id":"resp_search_fixture",
            "status":"completed",
            "output":[{
                "type":"message",
                "role":"assistant",
                "content":[{
                    "type":"output_text",
                    "text":"Verified",
                    "annotations":[{
                        "type":"url_citation",
                        "start_index":0,
                        "end_index":8,
                        "url":SOURCE_URL,
                        "title":"Verified source"
                    }]
                }]
            }, {"type":"web_search_call","id":"search_fixture","status":"completed"}],
            "usage":{"input_tokens":3,"output_tokens":5,"total_tokens":8}
        }))
        .await;
    let searched = completed_search(
        terminal_search(
            &harness.gateway,
            Principal::new(harness.key_id.clone()),
            "Codex hosted search through Wasm",
            None,
            CancellationToken::new(),
        )
        .await,
    );
    assert!(searched.report.answer.contains("Verified"));
    assert_eq!(searched.report.sources[0].url, SOURCE_URL);

    upstream
        .push_json(
            "/images/generations",
            StatusCode::OK,
            json!({
                "created": 1796832188,
                "background": "opaque",
                "data": [{
                    "b64_json": PNG_BASE64,
                    "generation_id": "image_fixture"
                }],
                "model": "gpt-5.4",
                "output_format": "png",
                "quality": "auto",
                "size": "auto",
                "usage": {"input_tokens": 4, "output_tokens": 6, "total_tokens": 10}
            }),
        )
        .await;
    let client = harness.connect().await;
    let generated = call_generate(
        &client,
        &image_route.model_id,
        json!({"type":"image","input":{"prompt":"Codex hosted image"}}),
    )
    .await;
    assert_ne!(generated.is_error, Some(true), "{generated:?}");
    let image = generated.structured_content.expect("Codex image result");
    assert_eq!(image["mime_type"], "image/png");
    assert_eq!(image["media"], json!({"width":1,"height":1}));
    let reference = image["path"]
        .as_str()
        .expect("Codex output Artifact Reference")
        .to_owned();

    upstream
        .push_json(
            "/images/edits",
            StatusCode::OK,
            json!({
                "created": 1796832189,
                "background": "opaque",
                "data": [{
                    "b64_json": PNG_BASE64,
                    "generation_id": "image_edit_fixture"
                }],
                "model": "gpt-5.4",
                "output_format": "png",
                "quality": "auto",
                "size": "auto",
                "usage": {"input_tokens": 7, "output_tokens": 6, "total_tokens": 13}
            }),
        )
        .await;
    let edited = call_generate(
        &client,
        &image_route.model_id,
        json!({
            "type":"image",
            "input":{"prompt":"Edit the owned Codex image","reference_images":[reference]}
        }),
    )
    .await;
    assert_ne!(edited.is_error, Some(true), "{edited:?}");
    assert_eq!(
        edited.structured_content.expect("Codex edited image")["mime_type"],
        "image/png"
    );

    let (_, other_token) = harness.create_key("Isolated Codex consumer").await?;
    upstream
        .push_responses_stream(
            stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot(
                "resp_isolated_fixture", "gpt-5.4", "completed",
                vec![json!({
                    "id":"msg_isolated_fixture","type":"message","role":"assistant","status":"completed",
                    "content":[{"type":"output_text","text":"Isolated consumer completed","annotations":[]}]
                })],
                Value::Null,
                Value::Null,
                json!({
                    "input_tokens":2,"input_tokens_details":{"cached_tokens":0},
                    "output_tokens":3,"output_tokens_details":{"reasoning_tokens":0},
                    "total_tokens":5
                }),
            ),
        )
        .await;
    let isolated = reqwest::Client::new()
        .post(harness.endpoint.trim_end_matches("/mcp").to_owned() + "/v1/responses")
        .bearer_auth(&other_token)
        .header("x-session-id", "shared-client-session")
        .header("session_id", "lower-priority-client-session")
        .header("x-client-request-id", "other-request-correlation")
        .json(&json!({"model":route.model_id,"input":"Isolated Codex consumer"}))
        .send()
        .await?;
    let isolated_status = isolated.status();
    let isolated_body: Value = isolated.json().await?;
    assert!(isolated_status.is_success(), "{isolated_body}");
    assert!(isolated_body["output"].as_array().is_some_and(|items| {
        items.iter().any(|item| {
            item["content"].as_array().is_some_and(|content| {
                content
                    .iter()
                    .any(|part| part["text"] == "Isolated consumer completed")
            })
        })
    }));

    let requests = upstream.requests().await;
    assert_eq!(requests.len(), 6);
    let paths: Vec<&str> = requests
        .iter()
        .map(|request| request.path.as_str())
        .collect();
    assert_eq!(
        paths,
        [
            "/responses",
            "/responses",
            "/responses",
            "/images/generations",
            "/images/edits",
            "/responses",
        ]
    );
    let spoofed = [
        "shared-client-session",
        "lower-priority-client-session",
        "spoofed-session",
        "spoofed-thread",
        "raw-window",
        "spoofed-window",
    ];
    let mut turn_ids = Vec::with_capacity(requests.len());
    for request in &requests {
        let turn: Value = serde_json::from_str(request.headers["x-codex-turn-metadata"].to_str()?)?;
        for field in ["session_id", "thread_id", "window_id"] {
            let identity = turn[field].as_str().expect("turn metadata identity");
            assert!(!spoofed.contains(&identity));
        }
        let turn_id = turn["turn_id"].as_str().expect("turn_id").to_owned();
        assert_ne!(turn_id, "spoofed-turn");
        assert!(turn.get("custom_hint").is_none());
        if request.path == "/responses" {
            for (header, key) in [
                ("session-id", "session_id"),
                ("thread-id", "thread_id"),
                ("x-codex-window-id", "x-codex-window-id"),
                ("x-codex-turn-metadata", "x-codex-turn-metadata"),
            ] {
                let identity = request.headers[header].to_str()?;
                assert_eq!(request.body["client_metadata"][key], identity);
                assert!(!spoofed.contains(&identity));
            }
            assert_eq!(
                turn["session_id"],
                request.body["client_metadata"]["session_id"]
            );
            assert_eq!(
                turn["thread_id"],
                request.body["client_metadata"]["thread_id"]
            );
            assert_eq!(
                turn["window_id"],
                request.body["client_metadata"]["x-codex-window-id"]
            );
            assert_eq!(turn["turn_id"], request.body["client_metadata"]["turn_id"]);
        } else {
            assert_eq!(
                request.headers["x-codex-image-turn-id"].to_str()?,
                turn_id.as_str()
            );
        }
        turn_ids.push(turn_id);
        assert!(!request.headers.contains_key("session_id"));
        assert!(!request.headers.contains_key("x-session-id"));
        assert!(!request.headers.contains_key("idempotency-key"));
    }
    let infer_turn: Value =
        serde_json::from_str(requests[0].headers["x-codex-turn-metadata"].to_str()?)?;
    // 0.172.0 只在 client_metadata 与 turn metadata 中携带 installation ID，不再发送同名请求头。
    let installation_id = requests[0].body["client_metadata"]["x-codex-installation-id"]
        .as_str()
        .expect("installation ID in client_metadata")
        .to_owned();
    uuid::Uuid::parse_str(&installation_id)?;
    assert_ne!(installation_id, "client-installation");
    assert_eq!(infer_turn["installation_id"], installation_id);
    assert!(infer_turn.get("custom_hint").is_none());
    for request in &requests {
        let turn: Value = serde_json::from_str(request.headers["x-codex-turn-metadata"].to_str()?)?;
        assert_eq!(turn["installation_id"], installation_id);
        assert!(!request.headers.contains_key("x-codex-installation-id"));
        if request.path == "/responses" {
            assert_eq!(
                request.body["client_metadata"]["x-codex-installation-id"],
                installation_id
            );
            assert_eq!(
                request
                    .headers
                    .get("x-codex-beta-features")
                    .and_then(|value| value.to_str().ok()),
                Some("remote_compaction_v2"),
                "client beta features never reach upstream"
            );
            assert_ne!(
                request
                    .headers
                    .get("x-codex-turn-state")
                    .and_then(|value| value.to_str().ok()),
                Some("native-turn-state")
            );
        }
    }
    for header in ["session-id", "thread-id", "x-codex-window-id"] {
        assert_eq!(
            requests[0].headers[header], requests[1].headers[header],
            "HTTP continuation retains the same principal-scoped session"
        );
        assert_ne!(requests[0].headers[header], requests[5].headers[header]);
    }
    for (index, turn_id) in turn_ids.iter().enumerate() {
        for earlier in &turn_ids[..index] {
            assert_ne!(turn_id, earlier);
        }
    }
    assert_eq!(
        requests[0]
            .headers
            .get("authorization")
            .and_then(|value| value.to_str().ok()),
        Some("Bearer controlled-codex-token-not-production"),
    );
    assert!(!requests[0].headers.contains_key("cookie"));
    assert!(
        !requests[0]
            .headers
            .contains_key("x-undeclared-plugin-context")
    );
    assert_eq!(requests[0].body["model"], "gpt-5.4");
    for unsupported in [
        "metadata",
        "prompt_cache_retention",
        "temperature",
        "top_p",
        "max_output_tokens",
    ] {
        assert!(
            requests[0].body.get(unsupported).is_none(),
            "unsupported native control: {unsupported}"
        );
    }
    assert_eq!(requests[0].body["parallel_tool_calls"], false);
    assert_eq!(
        requests[0].body["prompt_cache_key"],
        "canonical-final-smoke"
    );
    assert!(requests[1].body.get("previous_response_id").is_none());
    let child_history = requests[1].body["input"].as_array().expect("full history");
    for text in [
        "Codex inference through Wasm",
        "Codex inference completed",
        "Continue the prior Codex exchange",
    ] {
        assert!(
            child_history.iter().any(|item| {
                item["content"]
                    .as_array()
                    .is_some_and(|content| content.iter().any(|part| part["text"] == text))
            }),
            "missing HTTP continuation history: {text}"
        );
    }
    assert_eq!(requests[2].body["model"], "gpt-5.4");
    assert!(
        requests[2].body["tools"]
            .as_array()
            .is_some_and(|tools| { tools.iter().any(|tool| tool["type"] == "web_search") })
    );
    assert_eq!(requests[3].body["model"], "gpt-5.4");
    assert_eq!(requests[3].body["prompt"], "Codex hosted image");
    assert_eq!(requests[3].body["background"], "opaque");
    assert_eq!(requests[3].body["size"], "auto");
    assert_eq!(requests[3].body["quality"], "auto");
    assert!(requests[3].body.get("images").is_none());
    assert_eq!(requests[4].body["model"], "gpt-5.4");
    assert_eq!(requests[4].body["prompt"], "Edit the owned Codex image");
    assert_eq!(requests[4].body["background"], "opaque");
    assert_eq!(
        requests[4].body["images"],
        json!([{"image_url": format!("data:image/png;base64,{PNG_BASE64}")}])
    );
    Ok(())
}

struct CodexContinuationUpstream {
    url: String,
    state: Arc<CodexContinuationState>,
    task: tokio::task::JoinHandle<()>,
}

struct CodexContinuationState {
    handshakes: Mutex<Vec<HeaderMap>>,
    frames: Mutex<Vec<(usize, Value)>>,
    shutdown: tokio::sync::watch::Sender<bool>,
}

impl Drop for CodexContinuationUpstream {
    fn drop(&mut self) {
        self.state.shutdown.send_replace(true);
        self.task.abort();
    }
}

impl CodexContinuationUpstream {
    async fn start() -> anyhow::Result<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let (shutdown, _) = tokio::sync::watch::channel(false);
        let state = Arc::new(CodexContinuationState {
            handshakes: Mutex::new(Vec::new()),
            frames: Mutex::new(Vec::new()),
            shutdown,
        });
        let app = Router::new()
            .route(
                "/responses",
                axum::routing::get(codex_continuation_websocket),
            )
            .with_state(Arc::clone(&state));
        let task = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve local Codex continuation upstream");
        });
        Ok(Self {
            url: format!("http://{address}"),
            state,
            task,
        })
    }
}

async fn codex_continuation_websocket(
    State(state): State<Arc<CodexContinuationState>>,
    headers: HeaderMap,
    upgrade: axum::extract::ws::WebSocketUpgrade,
) -> impl IntoResponse {
    let socket = {
        let mut handshakes = state.handshakes.lock().await;
        let socket = handshakes.len();
        handshakes.push(headers);
        socket
    };
    let mut shutdown = state.shutdown.subscribe();
    upgrade.on_upgrade(move |mut websocket| async move {
        loop {
            let message = tokio::select! {
                _ = shutdown.changed() => break,
                message = websocket.recv() => message,
            };
            let Some(Ok(axum::extract::ws::Message::Text(text))) = message else {
                break;
            };
            let frame: Value = serde_json::from_str(&text).expect("Codex response.create JSON");
            let ordinal = {
                let mut frames = state.frames.lock().await;
                let ordinal = frames.len();
                frames.push((socket, frame));
                ordinal
            };
            // Accept full replays too: the regression must detect lost reuse even when
            // the host's fallback still produces a successful public response.
            let output = if ordinal < 2 {
                json!({
                    "id":format!("fc_codex_{ordinal}"), "type":"function_call",
                    "status":"completed", "call_id":format!("call_codex_{ordinal}"),
                    "name":"lookup", "arguments":format!("{{\"step\":{ordinal}}}")
                })
            } else {
                json!({
                    "id":"msg_codex_final", "type":"message", "role":"assistant",
                    "status":"completed", "content":[{
                        "type":"output_text", "text":"Both tool results received", "annotations":[]
                    }]
                })
            };
            let completed =
                stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot(
                    &format!("resp_codex_{ordinal}"), "gpt-5.4", "completed",
                    vec![output.clone()], Value::Null, Value::Null,
                    json!({"input_tokens":2,"output_tokens":3,"total_tokens":5,
                        "input_tokens_details":{"cached_tokens":0},
                        "output_tokens_details":{"reasoning_tokens":0}}),
                );
            let mut created = completed.clone();
            created["status"] = json!("in_progress");
            created["output"] = json!([]);
            created["usage"] = Value::Null;
            let mut added = output.clone();
            added["status"] = json!("in_progress");
            let mut events = vec![json!({"type":"response.created","response":created})];
            if output["type"] == "function_call" {
                added["arguments"] = json!("");
                events.push(json!({"type":"response.output_item.added","output_index":0,"item":added}));
                events.push(json!({"type":"response.function_call_arguments.delta",
                    "output_index":0,"item_id":output["id"],"delta":output["arguments"]}));
                events.push(json!({"type":"response.function_call_arguments.done",
                    "output_index":0,"item_id":output["id"],"arguments":output["arguments"]}));
            } else {
                added["content"] = json!([]);
                events.push(json!({"type":"response.output_item.added","output_index":0,"item":added}));
                let part = &output["content"][0];
                let mut empty_part = part.clone();
                empty_part["text"] = json!("");
                events.push(json!({"type":"response.content_part.added","output_index":0,
                    "content_index":0,"item_id":output["id"],"part":empty_part}));
                events.push(json!({"type":"response.output_text.delta","output_index":0,
                    "content_index":0,"item_id":output["id"],"delta":part["text"]}));
                events.push(json!({"type":"response.output_text.done","output_index":0,
                    "content_index":0,"item_id":output["id"],"text":part["text"]}));
                events.push(json!({"type":"response.content_part.done","output_index":0,
                    "content_index":0,"item_id":output["id"],"part":part}));
            }
            events.push(json!({"type":"response.output_item.done","output_index":0,"item":output}));
            events.push(json!({"type":"response.completed","response":completed}));
            for (sequence, mut event) in events.into_iter().enumerate() {
                event["sequence_number"] = sequence.into();
                if websocket.send(axum::extract::ws::Message::Text(event.to_string().into())).await.is_err() {
                    return;
                }
            }
        }
    })
}

#[tokio::test]
async fn manually_installed_codex_component_continues_client_tool_results_on_one_websocket()
-> anyhow::Result<()> {
    let harness = TestHarness::new().await?;
    install_distributed_vendor_plugin(&harness.gateway, "openai-codex").await?;
    let upstream = CodexContinuationUpstream::start().await?;
    let provider = harness.gateway.storage.providers().create(CreateProviderRecord {
        name: "Local Codex tool continuation".into(),
        vendor: Some("openai-codex".into()),
        protocol: "open-responses".into(),
        base_url: upstream.url.clone(),
        preset_key: Some("openai".into()),
        channel: Some("codex".into()),
        models_source: None,
        static_models: Some("gpt-5.4".into()),
        api_key: String::new(),
        adapter_credentials: "{}".into(),
        vendor_options: json!({
            "websocket_url":format!("{}/responses", upstream.url.replacen("http://", "ws://", 1))
        }).to_string(),
        auth_mode: "oauth".into(),
        proxy_mode: "none".to_string(),
    }).await?;
    harness
        .gateway
        .storage
        .oauth_credentials()
        .upsert(
            &provider.id,
            UpsertOAuthCredential {
                driver_key: "openai-codex".into(),
                scheme: "oauth_auth_code_pkce".into(),
                access_token: "controlled-codex-continuation-token".into(),
                resource_url: Some(upstream.url.clone()),
                ..UpsertOAuthCredential::default()
            },
        )
        .await?;
    seed_provider_scope(
        &harness.gateway.config.data_dir,
        "openai",
        br#"{
        "gpt-5.4": {
            "id":"gpt-5.4", "name":"GPT-5.4", "tool_call":true,
            "modalities":{"input":["text"],"output":["text"]},
            "limit":{"context":272000,"output":128000},
            "cost":{"input":2.5,"output":15.0}
        }
    }"#,
    )?;
    harness
        .gateway
        .admin()
        .sync_provider_models(&provider.id)
        .await?;
    let route = create_route(
        &harness.gateway,
        "codex-client-tool-continuation",
        vec![(&provider, "gpt-5.4", 10)],
        0,
        stravia_core::db::models::RoutePurpose::Inference,
    )
    .await?;
    harness.allow_routes(vec![route.id.to_string()]).await?;

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;
    let mut history = vec![json!({"role":"user","content":"Look up both steps, then summarize."})];
    let mut tool_results = Vec::new();
    let follow_up = "Now give a short follow-up.";
    for turn in 0..4 {
        let response = client
            .post(harness.endpoint.trim_end_matches("/mcp").to_owned() + "/v1/responses")
            .bearer_auth(&harness.token)
            .header("x-session-id", "codex-client-tool-session")
            .header("x-client-request-id", format!("codex-tool-request-{turn}"))
            .header(
                "x-codex-turn-metadata",
                json!({"turn_id":format!("client-turn-{turn}")}).to_string(),
            )
            .json(&json!({
                "model":route.model_id, "store":false,
                "prompt_cache_key":"codex-client-tool-session", "input":history,
                "tools":[{"type":"function","name":"lookup","description":"Look up one step",
                    "parameters":{"type":"object","properties":{"step":{"type":"integer"}},
                        "required":["step"],"additionalProperties":false},"strict":true}]
            }))
            .send()
            .await?;
        let status = response.status();
        let body: Value = response.json().await?;
        assert_eq!(status, StatusCode::OK, "turn {turn}: {body}");
        let output = body["output"].as_array().expect("Responses output");
        if turn < 2 {
            let call = output
                .iter()
                .find(|item| item["type"] == "function_call")
                .expect("client tool call");
            assert_eq!(call["name"], "lookup");
            assert_eq!(call["call_id"], format!("call_codex_{turn}"));
            assert_eq!(
                serde_json::from_str::<Value>(call["arguments"].as_str().expect("tool arguments"))?,
                json!({"step":turn})
            );
            history.extend(output.iter().cloned());
            let result = json!({"type":"function_call_output","call_id":call["call_id"],
                "output":format!("step {turn} result")});
            history.push(result.clone());
            tool_results.push(result);
        } else {
            assert_eq!(
                output[0]["content"][0]["text"],
                "Both tool results received"
            );
            if turn == 2 {
                history.extend(output.iter().cloned());
                history.push(json!({"role":"user","content":follow_up}));
            }
        }
    }

    let frames = upstream.state.frames.lock().await;
    let handshakes = upstream.state.handshakes.lock().await;
    assert_eq!(
        frames.len(),
        4,
        "one response.create per public turn: {frames:?}"
    );
    assert_eq!(
        handshakes.len(),
        1,
        "all client tool turns reuse one socket: {handshakes:?}"
    );
    assert_eq!(
        handshakes[0]["authorization"],
        "Bearer controlled-codex-continuation-token"
    );
    assert!(!handshakes[0].contains_key("x-codex-turn-state"));
    for (turn, (socket, frame)) in frames.iter().enumerate() {
        assert_eq!(*socket, 0);
        assert_eq!(frame["type"], "response.create");
        let metadata = &frame["client_metadata"];
        for (header, key) in [("session-id", "session_id"), ("thread-id", "thread_id")] {
            assert_eq!(metadata[key], handshakes[0][header].to_str()?);
        }
        let context: Value = serde_json::from_str(
            metadata["x-codex-turn-metadata"]
                .as_str()
                .expect("per-frame Codex turn context"),
        )?;
        uuid::Uuid::parse_str(metadata["turn_id"].as_str().expect("native turn UUID"))?;
        assert_eq!(context["turn_id"], metadata["turn_id"]);
        assert_eq!(
            metadata["session_id"],
            frames[0].1["client_metadata"]["session_id"]
        );
        if turn < 3 {
            assert_eq!(
                metadata["turn_id"], frames[0].1["client_metadata"]["turn_id"],
                "tool continuations retain the logical user turn"
            );
        } else {
            assert_ne!(
                metadata["turn_id"], frames[0].1["client_metadata"]["turn_id"],
                "a new user prompt changes turn metadata on the same socket"
            );
        }
        if turn == 0 {
            assert!(frame.get("previous_response_id").is_none_or(Value::is_null));
        } else {
            assert_eq!(
                frame["previous_response_id"],
                format!("resp_codex_{}", turn - 1)
            );
            if turn < 3 {
                assert_eq!(
                    frame["input"],
                    json!([tool_results[turn - 1]]),
                    "only the new client tool result is sent, never full history"
                );
            } else {
                let input = frame["input"].as_array().expect("follow-up input");
                assert_eq!(input.len(), 1, "only the new user prompt is sent");
                assert_eq!(input[0]["role"], "user");
                assert_eq!(input[0]["content"][0]["text"], follow_up);
            }
        }
    }
    Ok(())
}
