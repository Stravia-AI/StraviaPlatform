use super::*;

#[tokio::test]
async fn web_fetch_project_reaches_policy_from_streamed_inference() {
    let dir = tempfile::tempdir().unwrap();
    let policy = Arc::new(crate::public_tools::read::tests::FetchProjects::default());
    let gateway = Gateway::builder(crate::config::GatewayConfig {
        data_dir: dir.path().to_owned(),
        ..Default::default()
    })
    .public_read_fetch_policy_hook(policy.clone())
    .build()
    .await
    .unwrap();
    crate::public_tools::read::tests::enable_web_search_gate(&gateway, true).await;
    let call = openai_sse_platform_tool_call()
        .replace("stravia__ordered_tool", "StraviaRead")
        .replace(
            r#"{\"index\":1}"#,
            r#"{\"path\":\"https://example.org/page\"}"#,
        );
    let (url, calls) = serve_sse_sequence(vec![call, openai_sse_with_usage("done", 22, 2)]).await;
    configure_route(&gateway, "fetch-stream", &[url]).await;
    let admin = gateway.admin();
    let project = admin
        .create_project(crate::db::models::CreateProject {
            name: "Stream owner".into(),
            allow_all_models: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    let key = admin
        .create_api_key(crate::db::models::CreateApiKey {
            name: "inference-run-test-key".into(),
            project_id: Some(project.id.clone()),
            transparent_injection_enabled: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let response = execute_stream(gateway.clone(), "fetch-stream").await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert!(String::from_utf8_lossy(&bytes).contains("done"));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(*policy.keys.lock(), [(key.id, project.id)]);
    close_test_gateway(gateway, dir).await;
}

#[tokio::test]
async fn master_only_injection_can_download_owned_artifacts_without_media_or_networking() {
    for enabled in [true, false] {
        let data_dir = tempfile::tempdir().expect("temporary data directory");
        let gateway = Gateway::new(crate::config::GatewayConfig {
            data_dir: data_dir.path().to_owned(),
            ..Default::default()
        })
        .await
        .expect("Gateway");
        let admin = gateway.admin();
        admin
            .set_setting(
                "artifact_settings",
                r#"{"client_base_url":"http://localhost/client"}"#,
            )
            .await
            .expect("download settings");
        let key = admin
            .create_api_key(crate::db::models::CreateApiKey {
                project_id: None,
                key: None,
                name: "Basic reader".into(),
                rpm_limit: None,
                expires_at: None,
                history_recall_enabled: false,
                transparent_injection_enabled: enabled,
                spend_reset_policy: None,
                spend_limit: None,
            })
            .await
            .expect("API key");
        let artifact = gateway
            .artifact_store()
            .expect("Artifact store")
            .ingest(
                &stravia_runtime_contract::Principal::new(key.id.clone()),
                "text/plain",
                Some(5),
                stravia_runtime_contract::artifact::bytes_stream(bytes::Bytes::from_static(
                    b"hello",
                )),
                std::time::Duration::from_secs(3600),
            )
            .await
            .expect("owned Artifact");
        let mut first = openai_response("");
        first["choices"][0]["message"]["tool_calls"] = serde_json::json!([{
            "id":"owned-download",
            "type":"function",
            "function":{
                "name":"StraviaRead",
                "arguments":serde_json::json!({"path":format!("{}:download", artifact.reference())}).to_string()
            }
        }]);
        first["choices"][0]["finish_reason"] = serde_json::json!("tool_calls");
        let responses = if enabled {
            vec![first, openai_response("Download is available.")]
        } else {
            vec![openai_response("No platform reader was offered.")]
        };
        let (url, _, requests) = serve_openai_sequence_with_requests(responses).await;
        let route_id = configure_route_with_id(&gateway, "basic-reader", &[url]).await;
        bind_test_route(&gateway, route_id).await;
        let mut user =
            stravia_runtime_contract::protocol::ir::AiItem::output_text("Download my file.");
        user.role = stravia_runtime_contract::protocol::ir::Role::User;
        let response = execute_non_stream_request_with_headers(
            gateway.clone(),
            bearer_headers(&key.token),
            AiRequest::new("basic-reader", vec![user]),
        )
        .await;
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        {
            let requests = requests.lock();
            let first: serde_json::Value =
                serde_json::from_str(requests[0].split_once("\r\n\r\n").unwrap().1).unwrap();
            let tools = first["tools"].as_array();
            assert_eq!(
                tools.is_some_and(|tools| tools
                    .iter()
                    .any(|tool| tool["function"]["name"] == "StraviaRead")),
                enabled,
                "master switch controls the basic reader"
            );
            if enabled {
                let followup: serde_json::Value =
                    serde_json::from_str(requests[1].split_once("\r\n\r\n").unwrap().1).unwrap();
                let result = followup["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|message| message["role"] == "tool")
                    .expect("download result");
                let result: serde_json::Value =
                    serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
                assert_eq!(result["path"], artifact.reference());
                assert!(
                    result["download_url"]
                        .as_str()
                        .expect("download URL")
                        .starts_with("http://localhost/client/v1/artifacts/downloads/")
                );
            }
        }
        close_test_gateway(gateway, data_dir).await;
    }
}

#[tokio::test]
async fn media_only_injection_rejects_guessed_search_before_research_execution() {
    let mut tool_round = openai_response("");
    tool_round["choices"][0]["message"]["tool_calls"] = serde_json::json!([{
        "id": "guessed-search",
        "type": "function",
        "function": {"name": "StraviaRead", "arguments": "{\"path\":\"stravia://search\",\"body\":{\"question\":\"unexposed networking\"}}"}
    }]);
    tool_round["choices"][0]["finish_reason"] = serde_json::json!("tool_calls");
    let (parent_url, parent_calls, requests) = serve_openai_sequence_with_requests(vec![
        tool_round,
        openai_response("The requested search capability is unavailable in this run."),
    ])
    .await;
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let gateway = crate::GatewayBuilder::new(crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .build()
    .await
    .expect("Gateway");
    let parent_provider = create_test_provider_with_model(
        &gateway, "Read scope parent", parent_url, "vision",
        serde_json::json!({"id":"vision", "reasoning_efforts":["medium"], "modalities":{"input":["text","image"],"output":["text"]}}),
    ).await;
    let admin = gateway.admin();
    let parent = admin
        .create_model(CreateRoute {
            purpose: crate::db::models::RoutePurpose::Inference,
            model_id: "read-scope-parent".into(),
            display_name: None,
            balance: None,
            targets: vec![crate::db::models::CreateTarget {
                provider_id: parent_provider.id,
                worker_id: None,
                worker_engine_id: None,
                model: "vision".into(),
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
        .expect("parent Model");
    admin
        .update_media_understanding_config(
            stravia_media::MediaKind::Image,
            stravia_media::admin::MediaUnderstandingConfigUpdate {
                enabled: true,
                model_id: Some(parent.id.clone().into()),
                thinking_level: Some(stravia_runtime_contract::thinking::ThinkingLevel::Medium),
                ..Default::default()
            },
        )
        .await
        .expect("enable Media Understanding");
    stravia_web_search::SettingsWebSearchConfigStore::new(std::sync::Arc::new(
        crate::web_search::host::SearchSettings(gateway.storage.clone()),
    ))
    .save(&stravia_web_search::WebSearchConfig {
        revision: 1,
        enabled: true,
        backend: Some(stravia_web_search::WebSearchBackendDraft::External {
            route_id: Some("read-scope-search".into()),
        }),
        updated_at: "2026-08-17T00:00:00Z".into(),
    })
    .await
    .expect("enable Networking globally");
    admin
        .update_project_web_search_override(
            crate::db::models::DEFAULT_PROJECT_ID,
            crate::project_features::FeatureOverride::Override(
                crate::project_features::WebSearchOverride::default(),
            ),
        )
        .await
        .expect("disable Networking for the media-only project");
    let key = admin
        .create_api_key(crate::db::models::CreateApiKey {
            project_id: None,
            key: None,
            name: "Media-only reader".into(),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: true,
            spend_reset_policy: None,
            spend_limit: None,
        })
        .await
        .expect("media-only API key");
    let mut user = stravia_runtime_contract::protocol::ir::AiItem::output_text(
        "Read the available media if needed.",
    );
    user.role = stravia_runtime_contract::protocol::ir::Role::User;
    let request = AiRequest::new("read-scope-parent", vec![user]);
    let response =
        execute_non_stream_request_with_headers(gateway, bearer_headers(&key.token), request).await;
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body");
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(parent_calls.load(Ordering::SeqCst), 2);
    let requests = requests.lock();
    let followup: serde_json::Value =
        serde_json::from_str(requests[1].split_once("\r\n\r\n").expect("HTTP body").1)
            .expect("provider request JSON");
    assert!(
        followup["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .any(|message| message["role"] == "tool"
                && message["tool_call_id"] == "guessed-search"
                && message["content"]
                    .as_str()
                    .is_some_and(|text| text.contains("Networking was not exposed for this run"))),
        "guessed platform call must return a tool result without executing research or being delegated to the client"
    );
}

/// Enable image and audio understanding for the default project using a test-owned provider.
/// Requires an unused `media-vision` route; fixture setup failures panic.
pub(super) async fn enable_media_reader(gateway: &Gateway, media_url: String) {
    let admin = gateway.admin();
    let media_provider = create_test_provider_with_model(
        gateway,
        "Media Provider",
        media_url,
        "vision",
        serde_json::json!({
            "id": "vision",
            "reasoning_efforts": ["medium"],
            "modalities": {"input": ["text", "image", "audio"], "output": ["text"]}
        }),
    )
    .await;
    let media_model = admin
        .create_model(CreateRoute {
            purpose: crate::db::models::RoutePurpose::Inference,
            model_id: "media-vision".into(),
            display_name: None,
            balance: None,
            targets: vec![crate::db::models::CreateTarget {
                provider_id: media_provider.id,
                worker_id: None,
                worker_engine_id: None,
                model: "vision".into(),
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
        .expect("Media Model");
    for kind in stravia_media::MediaKind::ALL {
        admin
            .update_media_understanding_config(
                kind,
                stravia_media::admin::MediaUnderstandingConfigUpdate {
                    enabled: true,
                    model_id: Some(media_model.id.clone().into()),
                    thinking_level: Some(stravia_runtime_contract::thinking::ThinkingLevel::Medium),
                    ..Default::default()
                },
            )
            .await
            .expect("enable Media Understanding");
    }
}

#[tokio::test]
async fn non_vision_parent_uses_capability_owned_media_model() {
    let source_id = Arc::new(parking_lot::Mutex::new(None));
    let (parent_url, parent_calls, parent_requests) = serve_media_parent(source_id.clone()).await;
    let (media_url, media_calls) = serve_media_model(source_id).await;
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let gateway = crate::Gateway::builder(crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .hook(Arc::new(ClearHiddenMediaPlanHook))
    .build()
    .await
    .expect("Gateway");
    let admin = gateway.admin();
    let parent_provider = admin
        .create_provider(CreateProvider {
            name: Some("Text Parent".into()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".into(),
                channel: "default".into(),
                protocol: Some("openai-compatible".into()),
                base_url: parent_url.clone(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::ApiKey {
                value: "parent-key".into(),
            },
            vendor_options: Default::default(),
            proxy_mode: "none".into(),
        })
        .await
        .expect("parent Provider");
    admin
        .create_manual_provider_model(
            &parent_provider.id,
            "parent",
            crate::provider_models::CreateManualProviderModel {
                metadata: serde_json::json!({
                    "id": "parent",
                    "tool_call": true,
                    "modalities": {"input": ["text"], "output": ["text"]}
                }),
                template_id: None,
            },
        )
        .await
        .expect("parent Provider Model");
    admin
        .create_model(CreateRoute {
            purpose: crate::db::models::RoutePurpose::Inference,
            model_id: "text-parent".into(),
            display_name: None,
            balance: None,
            targets: vec![crate::db::models::CreateTarget {
                provider_id: parent_provider.id.clone(),
                worker_id: None,
                worker_engine_id: None,
                model: "parent".into(),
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
        .expect("parent Model");
    enable_media_reader(&gateway, media_url).await;
    let api_key = admin
        .create_api_key(crate::db::models::CreateApiKey {
            project_id: None,
            key: None,
            name: "Media caller".into(),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: true,
            spend_reset_policy: None,
            spend_limit: None,
        })
        .await
        .expect("API key");
    let repeated_image = || {
        stravia_runtime_contract::protocol::ir::ContentBlock::Image {
        source: stravia_runtime_contract::protocol::ir::MediaSource::Base64 {
            media_type: "image/png".into(),
            data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=".into(),
        },
        detail: None,
        cache_control: None,
    }
    };
    let mut request = AiRequest::new(
        "text-parent",
        vec![
            stravia_runtime_contract::protocol::ir::AiItem {
                role: stravia_runtime_contract::protocol::ir::Role::User,
                content: stravia_runtime_contract::protocol::ir::MessageContent::Blocks(vec![
                    stravia_runtime_contract::protocol::ir::ContentBlock::Text {
                        text: "Image prose should remain ordinary text.".to_owned().into(),
                        cache_control: None,
                    },
                    repeated_image(),
                ]),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            },
            stravia_runtime_contract::protocol::ir::AiItem {
                role: stravia_runtime_contract::protocol::ir::Role::User,
                content: stravia_runtime_contract::protocol::ir::MessageContent::Blocks(vec![
                    stravia_runtime_contract::protocol::ir::ContentBlock::Text {
                        text: "What is in this image again?".to_owned().into(),
                        cache_control: None,
                    },
                    repeated_image(),
                ]),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            },
        ],
    );
    request.stream.enabled = false;
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {}", api_key.token)).expect("Bearer header"),
    );

    headers.insert(
        "x-stravia-skip-injection",
        HeaderValue::from_static("media_understanding.audio"),
    );
    let response =
        execute_non_stream_request_with_headers(gateway.clone(), headers.clone(), request.clone())
            .await;

    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("bridge response body");
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let first_parent_request = parent_requests
        .lock()
        .first()
        .cloned()
        .expect("first parent provider request");
    assert!(
        first_parent_request.contains("Image 1: [stravia://artifacts/"),
        "bridge must preserve first image position and full Artifact URI: {first_parent_request}"
    );
    assert!(
        first_parent_request.contains("Image 2: [stravia://artifacts/"),
        "bridge must preserve repeated image position and full Artifact URI: {first_parent_request}"
    );
    assert!(
        first_parent_request.contains("Image prose should remain ordinary text."),
        "ordinary text beginning with Image must not become a marker: {first_parent_request}"
    );
    assert!(
        !first_parent_request.contains("[sm:"),
        "legacy media markers must be gone"
    );
    let prose = first_parent_request
        .find("Image prose should remain ordinary text.")
        .expect("ordinary Image prose");
    let first_marker = first_parent_request
        .find("Image 1: [stravia://artifacts/")
        .expect("first Image marker");
    let second_text = first_parent_request
        .find("What is in this image again?")
        .expect("second user message");
    let second_marker = first_parent_request
        .find("Image 2: [stravia://artifacts/")
        .expect("second Image marker");
    assert!(
        prose < first_marker && first_marker < second_text && second_text < second_marker,
        "provider content must preserve message/block order: {first_parent_request}"
    );
    let source_marker_id =
        marker_artifact_id(&first_parent_request).expect("bridge Artifact marker");
    assert!(
        first_parent_request
            .matches(&format!("[stravia://artifacts/{source_marker_id}]"))
            .count()
            >= 2,
        "repeated source must preserve one stable Artifact identity: {first_parent_request}"
    );
    assert!(
        String::from_utf8_lossy(&body).contains("parent used Media Report"),
        "{}",
        String::from_utf8_lossy(&body)
    );
    let first_response: serde_json::Value =
        serde_json::from_slice(&body).expect("bridge response JSON");
    let first_assistant = first_response["choices"][0]["message"]["content"]
        .as_str()
        .expect("first assistant content")
        .to_owned();
    let first_assistant_reasoning = first_response["choices"][0]["message"]["reasoning_content"]
        .as_str()
        .expect("first assistant reasoning")
        .to_owned();
    // Replay a real trusted turn with the image branch excluded. Audio remains
    // enabled; it cannot authorize a guessed continuation of an image report.
    let turn_id = media_turn_id(&parent_requests.lock()[1]).expect("first Media Turn");
    let mut guessed = openai_response("");
    guessed["choices"][0]["message"]["tool_calls"] = serde_json::json!([{
        "id":"blocked-continuation", "type":"function",
        "function":{
            "name":"StraviaRead",
            "arguments":serde_json::json!({
                "path":format!("stravia://turns/{turn_id}"),
                "body":{"question":"What did you see?"}
            }).to_string()
        }
    }]);
    guessed["choices"][0]["finish_reason"] = serde_json::json!("tool_calls");
    let (blocked_url, _, blocked_requests) = serve_openai_sequence_with_requests(vec![
        guessed,
        openai_response("No further image analysis."),
    ])
    .await;
    admin
        .update_provider(
            &parent_provider.id,
            crate::db::models::UpdateProvider {
                base_url: Some(blocked_url),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let blocked = Request::post("/v1/chat/completions")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {}", api_key.token))
        .header("x-stravia-skip-injection", "media_understanding.image")
        .body(Body::from(
            serde_json::json!({
                "model":"text-parent",
                "messages":[
                    {"role":"user","content":"Image prose should remain ordinary text."},
                    {"role":"assistant","content":first_assistant,"reasoning_content":first_assistant_reasoning},
                    {"role":"user","content":"What did you see?"}
                ]
            })
            .to_string(),
        ))
        .unwrap();
    let response = crate::proxy::server::create_router(gateway.clone())
        .oneshot(blocked)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    {
        let requests = blocked_requests.lock();
        assert_eq!(
            media_turn_id(&requests[0]).as_deref(),
            Some(turn_id.as_str())
        );
        assert!(!requests[0].contains("Image inputs were replaced"));
        assert!(requests[1].contains("Media Understanding was not exposed for this run"));
    }
    assert_eq!(media_calls.load(Ordering::SeqCst), 1);
    admin
        .update_provider(
            &parent_provider.id,
            crate::db::models::UpdateProvider {
                base_url: Some(parent_url),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let mut prior_user = request.items[0].clone();
    prior_user.content = stravia_runtime_contract::protocol::ir::MessageContent::Text(
        std::sync::Arc::new("Image prose should remain ordinary text.".into()),
    );
    let mut second_user =
        stravia_runtime_contract::protocol::ir::AiItem::output_text("What is its subject?");
    second_user.role = stravia_runtime_contract::protocol::ir::Role::User;
    let second_request = AiRequest::new(
        "text-parent",
        vec![
            prior_user,
            stravia_runtime_contract::protocol::ir::AiItem::thinking(
                first_assistant_reasoning,
                None,
            ),
            stravia_runtime_contract::protocol::ir::AiItem::output_text(first_assistant),
            second_user,
        ],
    );
    let second_response =
        execute_non_stream_request_with_headers(gateway, headers, second_request).await;
    let second_status = second_response.status();
    let second_body = to_bytes(second_response.into_body(), usize::MAX)
        .await
        .expect("continued bridge response body");
    assert_eq!(
        second_status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&second_body)
    );
    assert!(
        String::from_utf8_lossy(&second_body).contains("parent used continued Media Report"),
        "{}",
        String::from_utf8_lossy(&second_body)
    );

    assert_eq!(parent_calls.load(Ordering::SeqCst), 4);
    assert_eq!(media_calls.load(Ordering::SeqCst), 2);
}

struct ClearHiddenMediaPlanHook;

struct ClearHiddenMediaPlanSession;

impl stravia_runtime_contract::hook::Hook for ClearHiddenMediaPlanHook {
    fn descriptor(&self) -> stravia_runtime_contract::hook::HookDescriptor {
        stravia_runtime_contract::hook::HookDescriptor {
            event_kinds: vec![stravia_runtime_contract::hook::EventKind::Request],
            ..stravia_runtime_contract::hook::HookDescriptor::all("clear-hidden-media-plan")
        }
    }

    fn create_session(
        &self,
        _context: &stravia_runtime_contract::hook::SessionContext,
    ) -> Box<dyn stravia_runtime_contract::hook::HookSession> {
        Box::new(ClearHiddenMediaPlanSession)
    }
}

#[async_trait]
impl stravia_runtime_contract::hook::HookSession for ClearHiddenMediaPlanSession {
    async fn handle(
        &mut self,
        event: stravia_runtime_contract::hook::HookEvent<'_>,
    ) -> Result<stravia_runtime_contract::hook::ActionBatch, String> {
        let stravia_runtime_contract::hook::HookEvent::Request { round, .. } = event else {
            return Ok(stravia_runtime_contract::hook::ActionBatch::default());
        };
        if round == 0 {
            return Ok(stravia_runtime_contract::hook::ActionBatch::default());
        }
        Ok(stravia_runtime_contract::hook::ActionBatch::one(
            stravia_runtime_contract::hook::HookAction::PatchRequest(Box::new(
                stravia_runtime_contract::hook::RequestPatch::SetMediaRouting(None),
            )),
        ))
    }
}

#[tokio::test]
async fn mixed_media_route_prefers_eligible_native_then_bridges_after_output_drift() {
    let (native_url, native_calls, native_requests) = serve_openai_sequence_with_requests(vec![
        openai_response("native vision"),
        openai_response("native without hints"),
    ])
    .await;
    let (bridge_url, bridge_calls, bridge_requests) =
        serve_openai_sequence_with_requests(vec![openai_response("bridge after output drift")])
            .await;
    let (no_tools_url, no_tools_calls) =
        serve_openai_sequence(vec![openai_response("unsupported must not run")]).await;
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let gateway = Gateway::new(crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .expect("Gateway");
    let native = create_test_provider_with_model(
        &gateway,
        "Native Vision",
        native_url,
        "native",
        serde_json::json!({
            "id": "native",
            "attachment": true,
            "tool_call": false,
            "modalities": {"input": ["text", "image"], "output": ["text"]}
        }),
    )
    .await;
    let bridge = create_test_provider_with_model(
        &gateway,
        "Tool Parent",
        bridge_url,
        "bridge",
        serde_json::json!({
            "id": "bridge",
            "tool_call": true,
            "modalities": {"input": ["text"], "output": ["text"]}
        }),
    )
    .await;
    let no_tools = create_test_provider_with_model(
        &gateway,
        "Unsupported Parent",
        no_tools_url,
        "unsupported",
        serde_json::json!({
            "id": "unsupported",
            "tool_call": false,
            "modalities": {"input": ["text"], "output": ["text"]}
        }),
    )
    .await;
    gateway
        .admin()
        .create_model(CreateRoute {
            purpose: crate::db::models::RoutePurpose::Inference,
            model_id: "mixed-media".into(),
            display_name: None,
            balance: Some("traffic_equalization".into()),
            targets: vec![
                CreateTarget {
                    provider_id: bridge.id,
                    worker_id: None,
                    worker_engine_id: None,
                    model: "bridge".into(),
                    enabled: true,
                    priority: Some(1),
                    first_token_timeout_ms: None,
                    target_retry_budget: None,
                    target_cooldown_ms: None,
                    max_queue_wait_ms: None,
                    config_mode: None,
                    thinking_level_map: Vec::new(),
                },
                CreateTarget {
                    provider_id: native.id.clone(),
                    worker_id: None,
                    worker_engine_id: None,
                    model: "native".into(),
                    enabled: true,
                    priority: Some(2),
                    first_token_timeout_ms: None,
                    target_retry_budget: None,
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
        .expect("mixed Media Model");
    gateway
        .admin()
        .create_model(CreateRoute {
            purpose: crate::db::models::RoutePurpose::Inference,
            model_id: "unsupported-media".into(),
            display_name: None,
            balance: None,
            targets: vec![crate::db::models::CreateTarget {
                provider_id: no_tools.id,
                worker_id: None,
                worker_engine_id: None,
                model: "unsupported".into(),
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
        .expect("unsupported Media Model");
    gateway
        .admin()
        .create_manual_provider_model(
            &native.id,
            "media-reader",
            crate::provider_models::CreateManualProviderModel {
                metadata: serde_json::json!({
                    "id": "media-reader",
                    "reasoning_efforts": ["medium"],
                    "modalities": {"input": ["text", "image"], "output": ["text"]}
                }),
                template_id: None,
            },
        )
        .await
        .expect("independent Media Understanding Provider Model");
    let media_model = gateway
        .admin()
        .create_model(CreateRoute {
            purpose: crate::db::models::RoutePurpose::Inference,
            model_id: "drift-media-reader".into(),
            display_name: None,
            balance: None,
            targets: vec![CreateTarget {
                provider_id: native.id.clone(),
                worker_id: None,
                worker_engine_id: None,
                model: "media-reader".into(),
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
        .expect("independent Media Understanding Route");
    gateway
        .admin()
        .update_media_understanding_config(
            stravia_media::MediaKind::Image,
            stravia_media::admin::MediaUnderstandingConfigUpdate {
                enabled: true,
                model_id: Some(media_model.id.into()),
                thinking_level: Some(stravia_runtime_contract::thinking::ThinkingLevel::Medium),
                ..Default::default()
            },
        )
        .await
        .expect("enable Media Understanding for bridge");
    let key = gateway
        .admin()
        .create_api_key(crate::db::models::CreateApiKey {
            project_id: None,
            key: None,
            name: "Native Media caller".into(),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: true,
            spend_reset_policy: None,
            spend_limit: None,
        })
        .await
        .expect("Media API key");
    let image_data = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let image_request = |model: &str| {
        let mut request = AiRequest::new(
            model,
            vec![stravia_runtime_contract::protocol::ir::AiItem {
                role: stravia_runtime_contract::protocol::ir::Role::User,
                content: stravia_runtime_contract::protocol::ir::MessageContent::Blocks(vec![
                    stravia_runtime_contract::protocol::ir::ContentBlock::Image {
                        source: stravia_runtime_contract::protocol::ir::MediaSource::Base64 {
                            media_type: "image/png".into(),
                            data: image_data.into(),
                        },
                        detail: None,
                        cache_control: None,
                    },
                ]),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            }],
        );
        request.stream.enabled = false;
        request
    };
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {}", key.token)).expect("Bearer header"),
    );

    let native_response = execute_non_stream_request_with_headers(
        gateway.clone(),
        headers.clone(),
        image_request("mixed-media"),
    )
    .await;
    assert_eq!(native_response.status(), StatusCode::OK);
    assert_eq!(native_calls.load(Ordering::SeqCst), 1);
    assert_eq!(bridge_calls.load(Ordering::SeqCst), 0);
    let native_request = native_requests
        .lock()
        .first()
        .cloned()
        .expect("native Provider request");
    assert!(native_request.contains(image_data), "{native_request}");
    assert!(
        !native_request.contains("stravia_media"),
        "{native_request}"
    );

    assert!(native_request.contains("Attachment 1 (image): stravia://artifacts/"));
    let send_image = |skip: &'static str| {
        let request = Request::post("/v1/chat/completions")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {}", key.token))
            .header("x-stravia-skip-injection", skip)
            .body(Body::from(
                serde_json::json!({
                    "model":"mixed-media",
                    "messages":[{"role":"user","content":[{
                        "type":"image_url",
                        "image_url":{"url":format!("data:image/png;base64,{image_data}")}
                    }]}]
                })
                .to_string(),
            ))
            .unwrap();
        crate::proxy::server::create_router(gateway.clone()).oneshot(request)
    };
    let response = send_image("media_understanding.image").await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    {
        let requests = native_requests.lock();
        assert!(requests[1].contains(image_data));
        assert!(!requests[1].contains("Attachment 1 (image):"));
    }

    let detail = gateway
        .admin()
        .get_provider_model(&native.id, "native")
        .await
        .expect("native Provider Model before drift");
    gateway
        .admin()
        .update_provider_model(
            &native.id,
            "native",
            crate::provider_models::UpdateProviderModel {
                revision: detail.revision,
                changes: std::collections::BTreeMap::from([
                    (
                        "modalities.input".to_string(),
                        serde_json::json!(["text", "image"]),
                    ),
                    (
                        "modalities.output".to_string(),
                        serde_json::json!(["image"]),
                    ),
                ]),
            },
        )
        .await
        .expect("native Target loses text output");
    for skip in ["media_understanding.image", "media_understanding", "*"] {
        let blocked = send_image(skip).await.unwrap();
        assert_eq!(blocked.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(blocked.into_body(), usize::MAX).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("input_modality_unsupported"));
        assert_eq!(bridge_calls.load(Ordering::SeqCst), 0);
    }
    let bridge_response = execute_non_stream_request_with_headers(
        gateway.clone(),
        headers.clone(),
        image_request("mixed-media"),
    )
    .await;
    let status = bridge_response.status();
    let body = to_bytes(bridge_response.into_body(), usize::MAX)
        .await
        .expect("bridge response body");
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        native_calls.load(Ordering::SeqCst),
        2,
        "output-ineligible native Target must not receive another request"
    );
    assert_eq!(bridge_calls.load(Ordering::SeqCst), 1);
    let bridge_request = bridge_requests
        .lock()
        .first()
        .cloned()
        .expect("eligible bridge Provider request");
    assert!(
        bridge_request.contains("Image 1: [stravia://artifacts/"),
        "bridge must preserve the image through an Artifact marker: {bridge_request}"
    );

    gateway
        .admin()
        .update_media_understanding_config(
            stravia_media::MediaKind::Image,
            stravia_media::admin::MediaUnderstandingConfigUpdate {
                enabled: false,
                model_id: None,
                thinking_level: None,
                ..Default::default()
            },
        )
        .await
        .expect("restore unavailable bridge for unsupported Target assertion");
    let unsupported_response = execute_non_stream_request_with_headers(
        gateway,
        headers,
        image_request("unsupported-media"),
    )
    .await;
    assert_eq!(unsupported_response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(no_tools_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn tool_images_follow_native_rejection_and_bridge_routing() {
    use serde_json::{Value, json};
    let data_dir = tempfile::tempdir().unwrap();
    let gateway = Gateway::new(crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .unwrap();
    let key = gateway
        .admin()
        .create_api_key(crate::db::models::CreateApiKey {
            name: "tool image caller".into(),
            transparent_injection_enabled: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let (url, calls, requests) =
        serve_openai_sequence_with_requests(vec![openai_response("ok"); 6]).await;
    let mut native_provider = None;
    let mut previous = None;
    for (model, inputs) in [
        ("native", json!(["text", "image"])),
        ("parent", json!(["text"])),
    ] {
        let provider = create_test_provider_with_model(
            &gateway,
            model,
            url.clone(),
            model,
            json!({
                "id": model, "tool_call": true, "modalities":{"input":inputs,"output":["text"]}
            }),
        )
        .await;
        if model == "native" {
            native_provider = Some(provider.id.clone());
        }
        gateway
            .admin()
            .create_model(CreateRoute {
                purpose: crate::db::models::RoutePurpose::Inference,
                model_id: model.into(),
                display_name: None,
                balance: None,
                targets: vec![CreateTarget {
                    provider_id: provider.id,
                    worker_id: None,
                    worker_engine_id: None,
                    model: model.into(),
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
            .unwrap();
    }
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let inline = format!("data:image/png;base64,{png}");
    for (model, bridge) in [("native", false), ("parent", false), ("parent", true)] {
        if bridge {
            enable_media_reader(&gateway, url.clone()).await;
        }
        for (path, body) in [
            (
                "/v1/responses",
                json!({"model":model,"input":[
                    {"role":"user","content":"inspect"},
                    {"type":"function_call","call_id":"call_image","name":"view_image","arguments":"{}"},
                    {"type":"function_call_output","call_id":"call_image","output":[{"type":"input_image","image_url":inline}]}
                ]}),
            ),
            (
                "/v1/messages",
                json!({"model":model,"max_tokens":128,"messages":[
                    {"role":"user","content":"inspect"},
                    {"role":"assistant","content":[{"type":"tool_use","id":"call_image","name":"view_image","input":{}}]},
                    {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_image","content":[{"type":"image","source":{"type":"base64","media_type":"image/png","data":png}}]}]}
                ]}),
            ),
        ] {
            let request = Request::post(path)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {}", key.token))
                .header("anthropic-version", "2023-06-01")
                .body(Body::from(body.to_string()))
                .unwrap();
            let before = calls.load(Ordering::SeqCst);
            let response = crate::proxy::server::create_router(gateway.clone())
                .oneshot(request)
                .await
                .unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            if model == "parent" && !bridge {
                assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
                let error: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(
                    error["error"]["code"], "input_modality_unsupported",
                    "{path}"
                );
                if path == "/v1/responses" {
                    assert_eq!(error["error"]["type"], "invalid_request");
                }
                assert_eq!(calls.load(Ordering::SeqCst), before);
                continue;
            }
            assert_eq!(
                status,
                StatusCode::OK,
                "{model} {path}: {}",
                String::from_utf8_lossy(&bytes)
            );
            if model == "native" && path == "/v1/responses" {
                previous = Some(serde_json::from_slice::<Value>(&bytes).unwrap()["id"].clone());
            }
            assert_eq!(calls.load(Ordering::SeqCst), before + 1);
            let upstream: Value = serde_json::from_str(
                requests
                    .lock()
                    .last()
                    .unwrap()
                    .split_once("\r\n\r\n")
                    .unwrap()
                    .1,
            )
            .unwrap();
            let messages = upstream["messages"].as_array().unwrap();
            let i = messages
                .iter()
                .position(|m| m["role"] == "tool")
                .expect("paired tool result");
            assert_eq!(messages[i - 1]["tool_calls"][0]["id"], "call_image");
            assert_eq!(messages[i]["tool_call_id"], "call_image");
            if bridge {
                assert!(
                    messages[i]["content"]
                        .as_str()
                        .unwrap()
                        .starts_with("Image 1: [stravia://artifacts/")
                );
                assert!(!upstream.to_string().contains(png));
                assert!(!upstream.to_string().contains("image_url"));
            } else {
                assert_eq!(messages[i]["content"], "");
                assert_eq!(messages[i + 1]["role"], "user");
                assert_eq!(messages[i + 1]["content"][0]["image_url"]["url"], inline);
            }
        }
    }

    let send = async |path: &str, body: Value| {
        let request = Request::post(path)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {}", key.token))
            .header("anthropic-version", "2023-06-01")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = crate::proxy::server::create_router(gateway.clone())
            .oneshot(request)
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(
            status,
            StatusCode::OK,
            "{path}: {}",
            String::from_utf8_lossy(&bytes)
        );
        let upstream: Value = serde_json::from_str(
            requests
                .lock()
                .last()
                .unwrap()
                .split_once("\r\n\r\n")
                .unwrap()
                .1,
        )
        .unwrap();
        assert!(!upstream.to_string().contains(png));
        let messages = upstream["messages"].as_array().unwrap();
        let tool = messages.iter().position(|m| m["role"] == "tool").unwrap();
        assert_eq!(messages[tool]["tool_call_id"], "call_image");
        let (first, second) = if path == "/v1/messages" {
            (tool - 2, tool)
        } else {
            (tool, tool + 2)
        };
        assert!(
            messages[first]["content"]
                .as_str()
                .unwrap()
                .starts_with("Image 1: [stravia://artifacts/")
        );
        assert!(
            messages[second]["content"]
                .as_str()
                .unwrap()
                .starts_with("Image 2: [stravia://artifacts/")
        );
    };
    let image =
        json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":png}});
    send("/v1/messages",json!({"model":"parent","max_tokens":128,"messages":[
        {"role":"user","content":[image]},
        {"role":"assistant","content":[{"type":"tool_use","id":"call_image","name":"view_image","input":{}}]},
        {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_image","content":[image]}]}
    ]})).await;

    // 父轮原生交付，后继请求在同一条链上把历史工具图和新图一起切到 Bridge。
    let provider = native_provider.unwrap();
    let detail = gateway
        .admin()
        .get_provider_model(&provider, "native")
        .await
        .unwrap();
    gateway
        .admin()
        .update_provider_model(
            &provider,
            "native",
            crate::provider_models::UpdateProviderModel {
                revision: detail.revision,
                changes: std::collections::BTreeMap::from([(
                    "modalities.input".to_owned(),
                    json!(["text"]),
                )]),
            },
        )
        .await
        .unwrap();
    send(
        "/v1/responses",
        json!({"model":"native","previous_response_id":previous.unwrap(),"input":[
            {"role":"user","content":[{"type":"input_image","image_url":inline}]}
        ]}),
    )
    .await;
}

fn attachment_request(model: &str, data: &str) -> AiRequest {
    AiRequest::new(
        model,
        vec![stravia_runtime_contract::protocol::ir::AiItem {
            role: stravia_runtime_contract::protocol::ir::Role::User,
            content: stravia_runtime_contract::protocol::ir::MessageContent::Blocks(vec![
                stravia_runtime_contract::protocol::ir::ContentBlock::Image {
                    source: stravia_runtime_contract::protocol::ir::MediaSource::Base64 {
                        media_type: "image/png".into(),
                        data: data.into(),
                    },
                    detail: None,
                    cache_control: None,
                },
            ]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }],
    )
}

#[tokio::test]
async fn historical_route_with_image_input_requires_reconfiguration_before_media_planning() {
    let (base_url, calls) =
        serve_openai_sequence(vec![openai_response("must not receive historical request")]).await;
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let gateway = Gateway::new(crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .expect("Gateway");
    let route_id = configure_route_with_id(&gateway, "historical-media", &[base_url]).await;
    let route = gateway
        .storage
        .routes()
        .list()
        .await
        .expect("Routes")
        .into_iter()
        .find(|route| route.id == route_id)
        .expect("configured text-only Route");
    gateway
        .storage
        .routes()
        .put(crate::db::models::PutRoute {
            purpose: None,
            id: Some(route.id),
            model_id: route.model_id,
            display_name: route.display_name,
            selection_strategy: route.balance,
            is_enabled: route.is_enabled,
            targets: Some(
                route
                    .targets
                    .iter()
                    .map(|target| CreateTarget {
                        config_mode: None,
                        ..CreateTarget::from_target_config(target)
                    })
                    .collect(),
            ),
            default_thinking_level: None,
            billing: None,
        })
        .await
        .expect("seed historical unconfigured Route");
    gateway
        .reload_model_cache()
        .await
        .expect("reload historical Route");
    let headers = authorized_headers(&gateway).await;
    let response = execute_non_stream_request_with_headers(
        gateway,
        headers,
        attachment_request(
            "historical-media",
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
        ),
    )
    .await;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("historical Route rejection body");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("JSON rejection");
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(
        body["error"]["code"], "route_purpose_unconfigured",
        "{body}"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .expect("error message")
            .contains("historical-media"),
        "{body}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn invalid_attachment_remains_a_client_error() {
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let gateway = Gateway::new(crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .expect("Gateway");
    configure_route_with_id(
        &gateway,
        "invalid-attachment",
        &["http://127.0.0.1:9/v1".into()],
    )
    .await;
    let headers = authorized_headers(&gateway).await;

    let response = execute_non_stream_request_with_headers(
        gateway,
        headers,
        attachment_request("invalid-attachment", "not base64"),
    )
    .await;
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("attachment rejection body");
    let body: serde_json::Value = serde_json::from_slice(&body).expect("JSON rejection");

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "attachment_ingest_failed");
}

#[tokio::test]
async fn attachment_storage_failure_is_a_sanitized_server_error() {
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let gateway = Gateway::new(crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .expect("Gateway");
    configure_route_with_id(
        &gateway,
        "unavailable-attachment-storage",
        &["http://127.0.0.1:9/v1".into()],
    )
    .await;
    let headers = authorized_headers(&gateway).await;
    let mut connection = gateway
        ._sqlite_pool
        .as_ref()
        .expect("Gateway SQLite pool")
        .begin_write()
        .await
        .expect("SQLite write transaction");
    sqlx::query("ALTER TABLE artifacts RENAME TO unavailable_artifacts")
        .execute(&mut *connection)
        .await
        .expect("make isolated Artifact storage unavailable");
    connection
        .commit()
        .await
        .expect("commit SQLite write transaction");

    let response = execute_non_stream_request_with_headers(
        gateway,
        headers,
        attachment_request("unavailable-attachment-storage", "aGVsbG8="),
    )
    .await;
    let status = response.status();
    let diagnostic = response
        .extensions()
        .get::<crate::interaction_observation::FailureDiagnostic>()
        .cloned()
        .expect("attachment diagnostic");
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("attachment rejection body");
    let body_text = String::from_utf8_lossy(&body);
    let body: serde_json::Value = serde_json::from_slice(&body).expect("JSON rejection");

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"]["code"], "attachment_ingest_failed");
    assert!(!body_text.to_ascii_lowercase().contains("database"));
    assert!(!body_text.to_ascii_lowercase().contains("sqlite"));
    assert!(!body_text.to_ascii_lowercase().contains("no such table"));
    assert_eq!(diagnostic.status_code, Some(500));
    assert_eq!(diagnostic.code.as_deref(), Some("attachment_ingest_failed"));
    assert!(
        diagnostic
            .message
            .as_deref()
            .is_some_and(|message| message.starts_with("Artifact storage failed: "))
    );
}
