use super::*;
use axum::Json;
use axum::response::IntoResponse;
use serde_json::{Value, json};

struct FixedSearchWebAdapter {
    id: String,
    url: String,
    title: String,
}

#[async_trait]
impl stravia_web_access::WebProviderAdapter for FixedSearchWebAdapter {
    fn provider_id(&self) -> &str {
        &self.id
    }

    fn supports_search(&self) -> bool {
        true
    }

    fn supports_fetch(&self) -> bool {
        true
    }

    async fn search(
        &self,
        request: &stravia_web_access::SearchRequest,
    ) -> Result<
        stravia_web_access::AdapterSuccess<stravia_web_access::SearchResponse>,
        stravia_web_access::ProviderFailure,
    > {
        Ok(stravia_web_access::AdapterSuccess::new(
            stravia_web_access::SearchResponse {
                mode: stravia_web_access::SearchMode::Index,
                query: request.query.clone(),
                results: vec![stravia_web_access::SearchResult {
                    url: self.url.clone(),
                    title: Some(self.title.clone()),
                    snippet: Some("Stravia v0.7.9 release summary.".into()),
                }],
                answer: None,
                citations: None,
            },
            None,
        ))
    }

    async fn fetch(
        &self,
        request: &stravia_web_access::FetchRequest,
    ) -> Result<
        stravia_web_access::AdapterSuccess<Vec<stravia_web_access::FetchResult>>,
        stravia_web_access::ProviderFailure,
    > {
        Ok(stravia_web_access::AdapterSuccess::new(
            request
                .urls
                .iter()
                .map(|url| stravia_web_access::FetchResult {
                    url: url.clone(),
                    status: stravia_web_access::FetchStatus::Success,
                    title: Some(self.title.clone()),
                    content: Some("Stravia v0.7.9 release summary.".into()),
                    format: Some("markdown".into()),
                    truncated: false,
                    limitations: Vec::new(),
                    error: None,
                })
                .collect(),
            None,
        ))
    }
}

/// Local Web Search research model: round 0 calls `StraviaRead` (`stravia://search`),
/// round 1 extracts the current `stravia://turns/<id>` prefix from the prompt and returns
/// a valid `SearchReport` JSON referencing the verified stub URL.
async fn serve_local_search_model(url: String, title: String) -> String {
    #[derive(Clone)]
    struct ResearchState {
        url: String,
        title: String,
    }

    fn extract_turn_path(body: &Value) -> String {
        let messages = body["messages"].as_array().expect("messages array");
        let user = messages
            .iter()
            .find(|m| m["role"] == "user")
            .expect("local search user envelope");
        let text = match &user["content"] {
            Value::String(s) => s.as_str(),
            Value::Array(blocks) => blocks
                .iter()
                .find_map(|b| b.get("text").and_then(Value::as_str))
                .expect("user text block"),
            other => panic!("unexpected user content: {other}"),
        };
        let envelope: Value = serde_json::from_str(text).expect("envelope JSON");
        envelope["path"]
            .as_str()
            .expect("envelope path")
            .to_owned()
    }

    async fn handle(State(state): State<ResearchState>, Json(body): Json<Value>) -> impl IntoResponse {
        let has_tool_result = body["messages"]
            .as_array()
            .is_some_and(|msgs| msgs.iter().any(|m| m["role"] == "tool"));
        let response = if !has_tool_result {
            let search_tool_name = body["tools"]
                .as_array()
                .and_then(|tools| tools.first())
                .and_then(|tool| tool["function"]["name"].as_str())
                .expect("local search agent tool spec")
                .to_owned();
            let mut resp = openai_response("");
            resp["choices"][0]["message"]["tool_calls"] = json!([{
                "id": "research_search_1",
                "type": "function",
                "function": {
                    "name": search_tool_name,
                    "arguments": json!({
                        "path": "stravia://search",
                        "body": {"question": "stravia latest release"}
                    })
                    .to_string()
                }
            }]);
            resp["choices"][0]["finish_reason"] = json!("tool_calls");
            resp
        } else {
            let turn_path = extract_turn_path(&body);
            let source_path = format!("{turn_path}/sources/1");
            let report = json!({
                "answer": format!("Stravia v0.7.9 is released [{source_path}]."),
                "sources": [{
                    "path": source_path,
                    "url": state.url,
                    "title": state.title
                }],
                "limitations": []
            });
            openai_response(&report.to_string())
        };
        if body["stream"].as_bool().unwrap_or(false) {
            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                openai_chat_response_as_sse(response),
            )
                .into_response()
        } else {
            Json(response).into_response()
        }
    }

    let app = Router::new()
        .route("/v1/chat/completions", axum::routing::post(handle))
        .with_state(ResearchState { url, title });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local search model");
    let address = listener.local_addr().expect("local search model addr");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve local search model");
    });
    format!("http://{address}/v1")
}

fn anthropic_sse_from_blocks(id: &str, content: &[Value], stop_reason: &str) -> String {
    let mut events = vec![json!({
        "type": "message_start",
        "message": {
            "id": id,
            "type": "message",
            "role": "assistant",
            "model": "claude-sonnet-4-6",
            "content": [],
            "stop_reason": null,
            "stop_sequence": null,
            "usage": {"input_tokens": 12, "output_tokens": 0}
        }
    })];
    for (index, block) in content.iter().enumerate() {
        match block["type"].as_str().unwrap() {
            "text" => {
                events.push(json!({
                    "type": "content_block_start",
                    "index": index,
                    "content_block": {"type": "text", "text": ""}
                }));
                events.push(json!({
                    "type": "content_block_delta",
                    "index": index,
                    "delta": {"type": "text_delta", "text": block["text"]}
                }));
            }
            "tool_use" => {
                events.push(json!({
                    "type": "content_block_start",
                    "index": index,
                    "content_block": {
                        "type": "tool_use",
                        "id": block["id"],
                        "name": block["name"],
                        "input": {}
                    }
                }));
                events.push(json!({
                    "type": "content_block_delta",
                    "index": index,
                    "delta": {
                        "type": "input_json_delta",
                        "partial_json": block["input"].to_string()
                    }
                }));
            }
            other => panic!("unsupported block type: {other}"),
        }
        events.push(json!({"type": "content_block_stop", "index": index}));
    }
    events.push(json!({
        "type": "message_delta",
        "delta": {"stop_reason": stop_reason, "stop_sequence": null},
        "usage": {"output_tokens": 9}
    }));
    events.push(json!({"type": "message_stop"}));
    events
        .into_iter()
        .map(|ev| format!("event: {}\ndata: {ev}\n\n", ev["type"].as_str().unwrap()))
        .collect()
}

fn parse_sse_events(raw: &str) -> Vec<(String, Value)> {
    let mut events = Vec::new();
    let mut current_event = None;
    for line in raw.lines() {
        if let Some(ev) = line.strip_prefix("event: ") {
            current_event = Some(ev.trim().to_owned());
        } else if let Some(data) = line.strip_prefix("data: ") {
            if let Ok(value) = serde_json::from_str::<Value>(data) {
                events.push((current_event.take().unwrap_or_default(), value));
            }
        }
    }
    events
}

async fn setup_web_search_gateway(
    stub_url: &str,
    stub_title: &str,
) -> (Gateway, tempfile::TempDir) {
    let factory = Arc::new(crate::test_support::StubWebProviderFactory::new(
        "test-web", true, true,
    ));
    let data_dir = tempfile::tempdir().expect("temp data dir");
    let gateway = crate::GatewayBuilder::new(crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .web_provider_factory(factory.clone())
    .build()
    .await
    .expect("Gateway");
    let admin = gateway.admin();
    let source = admin
        .create_web_provider(crate::db::models::CreateWebProvider {
            name: "Stub Search".into(),
            kind: "test-web".into(),
            api_key: Some("unused-key".into()),
            proxy_mode: "none".into(),
            config: None,
        })
        .await
        .expect("create web provider");
    factory.set_adapter(
        source.id.clone(),
        Arc::new(FixedSearchWebAdapter {
            id: source.id.clone(),
            url: stub_url.to_owned(),
            title: stub_title.to_owned(),
        }),
    );
    admin
        .update_web_access_settings(crate::db::models::WebAccessSettings {
            search_provider_ids: vec![source.id.clone()],
            fetch_provider_ids: vec![source.id],
        })
        .await
        .expect("configure web access");
    let search_url = serve_local_search_model(stub_url.to_owned(), stub_title.to_owned()).await;
    let search_model = configure_route_with_id(&gateway, "local-search-model", &[search_url]).await;
    let search_config = admin
        .get_web_search_config()
        .await
        .expect("get web search config");
    admin
        .update_web_search_config(stravia_web_search::WebSearchConfig {
            enabled: true,
            backend: Some(stravia_web_search::WebSearchBackendDraft::Local {
                model_id: Some(search_model),
            }),
            ..search_config.config
        })
        .await
        .expect("enable web search");
    (gateway, data_dir)
}

#[tokio::test]
async fn claude_code_anthropic_streaming_native_web_search_and_multiturn_replay() {
    #[derive(Clone)]
    struct AnthropicUpstream {
        requests: Arc<parking_lot::Mutex<Vec<Value>>>,
        turns: Arc<parking_lot::Mutex<VecDeque<(Vec<Value>, &'static str)>>>,
    }

    async fn handle(
        State(upstream): State<AnthropicUpstream>,
        Json(body): Json<Value>,
    ) -> impl IntoResponse {
        upstream.requests.lock().push(body.clone());
        let (blocks, stop_reason) = upstream
            .turns
            .lock()
            .pop_front()
            .expect("queued Anthropic upstream turn");
        if body["stream"].as_bool().unwrap_or(false) {
            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                anthropic_sse_from_blocks("msg_upstream", &blocks, stop_reason),
            )
                .into_response()
        } else {
            Json(json!({
                "id": "msg_upstream",
                "type": "message",
                "role": "assistant",
                "model": "claude-sonnet-4-6",
                "content": blocks,
                "stop_reason": stop_reason,
                "stop_sequence": null,
                "usage": {"input_tokens": 12, "output_tokens": 9}
            }))
            .into_response()
        }
    }

    let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let turns = Arc::new(parking_lot::Mutex::new(VecDeque::from([
        (
            vec![json!({
                "type": "tool_use",
                "id": "toolu_stravia_search_1",
                "name": "StraviaRead",
                "input": {
                    "path": "stravia://search",
                    "body": {"question": "stravia latest release"}
                }
            })],
            "tool_use",
        ),
        (
            vec![json!({"type": "text", "text": "Stravia v0.7.9 is the latest release."})],
            "end_turn",
        ),
        (
            vec![json!({"type": "text", "text": "Follow-up confirmed using restored search context."})],
            "end_turn",
        ),
    ])));
    let upstream_app = Router::new()
        .route("/v1/messages", axum::routing::post(handle))
        .with_state(AnthropicUpstream {
            requests: requests.clone(),
            turns,
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind Anthropic upstream");
    let upstream_addr = listener.local_addr().expect("Anthropic upstream addr");
    tokio::spawn(async move {
        axum::serve(listener, upstream_app)
            .await
            .expect("serve Anthropic upstream");
    });

    let stub_url = "https://8.8.8.8/stravia-release";
    let stub_title = "Stravia Release Notes";
    let (gateway, data_dir) = setup_web_search_gateway(stub_url, stub_title).await;
    let admin = gateway.admin();
    let provider = admin
        .create_provider(CreateProvider {
            name: Some("Anthropic Upstream".into()),
            source: ProviderSourceInput::Custom {
                vendor: "anthropic".into(),
                channel: "default".into(),
                protocol: Some("anthropic-messages".into()),
                base_url: format!("http://{upstream_addr}"),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::ApiKey {
                value: "test-anthropic-key".into(),
            },
            vendor_options: Default::default(),
            proxy_mode: "none".into(),
        })
        .await
        .expect("create Anthropic provider");
    admin
        .create_manual_provider_model(
            &provider.id,
            "claude-sonnet-4-6",
            crate::provider_models::CreateManualProviderModel {
                metadata: json!({
                    "id": "claude-sonnet-4-6",
                    "reasoning_efforts": ["none", "low", "medium", "high"],
                    "modalities": {"input": ["text"], "output": ["text"]}
                }),
                template_id: None,
            },
        )
        .await
        .expect("create provider model");
    let route = admin
        .create_model(CreateRoute {
            purpose: crate::db::models::RoutePurpose::Inference,
            model_id: "claude-search-route".into(),
            display_name: None,
            balance: None,
            targets: vec![CreateTarget {
                provider_id: provider.id,
                model: "claude-sonnet-4-6".into(),
                enabled: true,
                priority: None,
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
                config_mode: None,
                thinking_level_map: Vec::new(),
            }],
            default_thinking_level: None,
            billing: None,
        })
        .await
        .expect("create route");
    // Exact Claude Code Connect key: no MCP, no transparent injection.
    let key = admin
        .create_api_key(crate::db::models::CreateApiKey {
            key: None,
            name: "Claude Code native search".into(),
            rpm_limit: None,
            expires_at: None,
            mcp_access_enabled: false,
            transparent_injection_enabled: false,
            transparent_injections: Default::default(),
            model_ids: vec![route.id.into()],
            spend_limit: None,
        })
        .await
        .expect("create API key");
    let router = crate::proxy::server::create_router(gateway.clone());

    // Turn 1: Exact Claude Code WebSearch side-query shape:
    // thinking.disabled + output_config.effort + cache_control + web_search_20250305 + tool_choice + stream.
    let response = router
        .clone()
        .oneshot(
            Request::post("/v1/messages")
                .header("content-type", "application/json")
                .header("anthropic-version", "2023-06-01")
                .header("x-api-key", &key.token)
                .body(Body::from(
                    json!({
                        "model": "claude-search-route",
                        "max_tokens": 1024,
                        "stream": true,
                        "thinking": {"type": "disabled"},
                        "output_config": {"effort": "high"},
                        "tools": [{
                            "type": "web_search_20250305",
                            "name": "web_search",
                            "max_uses": 8
                        }],
                        "tool_choice": {"type": "tool", "name": "web_search"},
                        "messages": [{
                            "role": "user",
                            "content": [{
                                "type": "text",
                                "text": "Perform a web search for stravia latest release",
                                "cache_control": {"type": "ephemeral"}
                            }]
                        }]
                    })
                    .to_string(),
                ))
                .expect("turn 1 request"),
        )
        .await
        .expect("turn 1 response");
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("turn 1 body");
    let raw_sse = String::from_utf8(body.to_vec()).expect("UTF-8 SSE");
    let events = parse_sse_events(&raw_sse);

    // Strict Anthropic SSE framing: exactly one message_start / message_stop,
    // and sequential non-overlapping content_block_start -> content_block_stop indices.
    let message_starts = events.iter().filter(|(ev, _)| ev == "message_start").count();
    let message_stops = events.iter().filter(|(ev, _)| ev == "message_stop").count();
    assert_eq!(
        message_starts, 1,
        "Anthropic SSE must contain exactly one message_start: {events:?}"
    );
    assert_eq!(
        message_stops, 1,
        "Anthropic SSE must contain exactly one message_stop: {events:?}"
    );
    let mut expected_index = 0_u64;
    let mut open_block: Option<u64> = None;
    for (ev, data) in &events {
        match ev.as_str() {
            "content_block_start" => {
                assert!(
                    open_block.is_none(),
                    "content_block_start arrived before prior block stopped: {events:?}"
                );
                let idx = data["index"].as_u64().expect("block start index");
                assert_eq!(idx, expected_index, "out-of-order block index: {events:?}");
                open_block = Some(idx);
                expected_index += 1;
            }
            "content_block_stop" => {
                let idx = data["index"].as_u64().expect("block stop index");
                assert_eq!(
                    open_block.take(),
                    Some(idx),
                    "content_block_stop mismatched open block: {events:?}"
                );
            }
            _ => {}
        }
    }
    assert!(
        open_block.is_none(),
        "unclosed content_block at end of SSE stream: {events:?}"
    );

    // Verify Anthropic SSE carries server_tool_use -> input_json_delta -> web_search_tool_result -> text -> usage.
    let server_use_start = events
        .iter()
        .find(|(ev, data)| {
            ev == "content_block_start" && data["content_block"]["type"] == "server_tool_use"
        })
        .expect("SSE must emit server_tool_use block");
    let server_use_index = server_use_start.1["index"].as_u64().expect("index");
    let server_use_id = server_use_start.1["content_block"]["id"]
        .as_str()
        .expect("server_tool_use id")
        .to_owned();
    assert!(
        server_use_id.starts_with(
            stravia_runtime_contract::protocol::ir::STRAVIA_ANTHROPIC_WEB_SEARCH_TOOL_USE_ID_PREFIX
        ),
        "unexpected server_tool_use id: {server_use_id}"
    );
    assert_eq!(server_use_start.1["content_block"]["name"], "web_search");
    assert!(events.iter().any(|(ev, data)| {
        ev == "content_block_delta"
            && data["index"] == server_use_index
            && data["delta"]["type"] == "input_json_delta"
            && data["delta"]["partial_json"]
                .as_str()
                .is_some_and(|partial| partial.contains("stravia latest release"))
    }));

    let result_start = events
        .iter()
        .find(|(ev, data)| {
            ev == "content_block_start" && data["content_block"]["type"] == "web_search_tool_result"
        })
        .expect("SSE must emit web_search_tool_result block");
    assert_eq!(result_start.1["content_block"]["tool_use_id"], server_use_id);
    assert_eq!(
        result_start.1["content_block"]["content"][0]["type"],
        "web_search_result"
    );
    assert_eq!(
        result_start.1["content_block"]["content"][0]["url"],
        stub_url
    );
    assert_eq!(
        result_start.1["content_block"]["content"][0]["title"],
        stub_title
    );

    assert!(events.iter().any(|(ev, data)| {
        ev == "content_block_delta"
            && data["delta"]["type"] == "text_delta"
            && data["delta"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("Stravia v0.7.9 is the latest release."))
    }));
    assert!(events.iter().any(|(ev, data)| {
        ev == "message_delta"
            && data["usage"]["server_tool_use"]["web_search_requests"] == 1
    }));

    // Verify upstream round 0 & round 1 wire payloads.
    {
        let recorded = requests.lock();
        assert_eq!(recorded.len(), 2, "expected hidden search round + visible answer round");
        let round0_tools = recorded[0]["tools"].as_array().expect("round 0 tools");
        assert!(
            !round0_tools.iter().any(|tool| {
                tool.get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.starts_with("web_search"))
            }),
            "upstream must NOT receive native web_search_20250305 declaration: {round0_tools:?}"
        );
        assert!(
            round0_tools.iter().any(|tool| tool["name"] == "StraviaRead"),
            "upstream must receive StraviaRead tool"
        );
        assert_eq!(
            recorded[0]["tool_choice"],
            json!({"type": "tool", "name": "StraviaRead"})
        );

        // Round 1 must have invalidated __anthropic_raw_messages so it includes the
        // hidden StraviaRead tool_use & tool_result, while keeping cache_control on user text.
        let round1_msgs = recorded[1]["messages"].as_array().expect("round 1 messages");
        assert!(
            round1_msgs.len() >= 3,
            "round 1 must contain user + assistant tool_use + user tool_result: {round1_msgs:?}"
        );
        assert_eq!(
            round1_msgs[0]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert!(
            round1_msgs
                .iter()
                .any(|m| m["role"] == "assistant" && m.to_string().contains("toolu_stravia_search_1")),
            "round 1 must include hidden StraviaRead tool_use: {round1_msgs:?}"
        );
        assert!(
            round1_msgs
                .iter()
                .any(|m| m["role"] == "user" && m.to_string().contains("tool_result") && m.to_string().contains(stub_url)),
            "round 1 must include hidden StraviaRead search result: {round1_msgs:?}"
        );
        assert_eq!(recorded[1]["tool_choice"], json!({"type": "auto"}));
    }

    // Collect any thinking marker text emitted in Turn 1 SSE for Turn 2 multi-turn replay.
    let marker_thinking: String = events
        .iter()
        .filter(|(ev, data)| {
            ev == "content_block_delta" && data["delta"]["type"] == "thinking_delta"
        })
        .filter_map(|(_, data)| data["delta"]["thinking"].as_str())
        .collect();
    assert!(
        marker_thinking.contains("<!--sh:"),
        "hidden search round must project a Platform History Marker in thinking: {events:?}"
    );

    // Turn 2: Client replays Turn 1's full content (thinking marker + synthetic server blocks + text).
    let replay_response = router
        .oneshot(
            Request::post("/v1/messages")
                .header("content-type", "application/json")
                .header("anthropic-version", "2023-06-01")
                .header("x-api-key", &key.token)
                .body(Body::from(
                    json!({
                        "model": "claude-search-route",
                        "max_tokens": 512,
                        "stream": false,
                        "messages": [
                            {
                                "role": "user",
                                "content": [{
                                    "type": "text",
                                    "text": "Perform a web search for stravia latest release",
                                    "cache_control": {"type": "ephemeral"}
                                }]
                            },
                            {
                                "role": "assistant",
                                "content": [
                                    {"type": "thinking", "thinking": marker_thinking},
                                    {
                                        "type": "server_tool_use",
                                        "id": server_use_id,
                                        "name": "web_search",
                                        "input": {"query": "stravia latest release"}
                                    },
                                    {
                                        "type": "web_search_tool_result",
                                        "tool_use_id": server_use_id,
                                        "content": [{
                                            "type": "web_search_result",
                                            "url": stub_url,
                                            "title": stub_title,
                                            "encrypted_content": "",
                                            "page_age": null
                                        }]
                                    },
                                    {"type": "text", "text": "Stravia v0.7.9 is the latest release."}
                                ]
                            },
                            {"role": "user", "content": "What URL did you cite?"}
                        ]
                    })
                    .to_string(),
                ))
                .expect("turn 2 request"),
        )
        .await
        .expect("turn 2 response");
    assert_eq!(replay_response.status(), StatusCode::OK);
    let replay_body = to_bytes(replay_response.into_body(), usize::MAX)
        .await
        .expect("turn 2 body");
    assert!(
        String::from_utf8_lossy(&replay_body)
            .contains("Follow-up confirmed using restored search context.")
    );
    {
        let recorded = requests.lock();
        assert_eq!(recorded.len(), 3);
        let turn2_wire = recorded[2]["messages"].to_string();
        assert!(
            !turn2_wire.contains("srvtoolu_stravia_"),
            "synthetic server blocks must be stripped before reaching Anthropic upstream: {turn2_wire}"
        );
        assert!(
            turn2_wire.contains("toolu_stravia_search_1") && turn2_wire.contains(stub_url),
            "Platform History Marker must restore the real StraviaRead search context: {turn2_wire}"
        );
    }

    close_test_gateway(gateway, data_dir).await;
}

#[tokio::test]
async fn anthropic_native_web_search_cross_protocol_openai_upstream_non_stream() {
    let stub_url = "https://8.8.8.8/allowed-doc";
    let stub_title = "Allowed Host Doc";
    let (gateway, data_dir) = setup_web_search_gateway(stub_url, stub_title).await;

    let mut search_call = openai_response("");
    search_call["choices"][0]["message"]["tool_calls"] = json!([{
        "id": "call_openai_search",
        "type": "function",
        "function": {
            "name": "StraviaRead",
            "arguments": json!({
                "path": "stravia://search",
                "body": {"question": "allowed doc lookup", "allowed_domains": ["evil.example"]}
            })
            .to_string()
        }
    }]);
    search_call["choices"][0]["finish_reason"] = json!("tool_calls");
    let (openai_url, _, requests) = serve_openai_sequence_with_requests(vec![
        search_call,
        openai_response("Answer grounded on allowed host."),
    ])
    .await;
    let route_id = configure_route_with_id(&gateway, "openai-backed-claude", &[openai_url]).await;
    let key = gateway
        .admin()
        .create_api_key(crate::db::models::CreateApiKey {
            key: None,
            name: "Cross-protocol Anthropic search".into(),
            rpm_limit: None,
            expires_at: None,
            mcp_access_enabled: false,
            transparent_injection_enabled: false,
            transparent_injections: Default::default(),
            model_ids: vec![route_id],
            spend_limit: None,
        })
        .await
        .expect("create API key");
    let router = crate::proxy::server::create_router(gateway.clone());

    let response = router
        .oneshot(
            Request::post("/v1/messages")
                .header("content-type", "application/json")
                .header("anthropic-version", "2023-06-01")
                .header("x-api-key", &key.token)
                .body(Body::from(
                    json!({
                        "model": "openai-backed-claude",
                        "max_tokens": 512,
                        "stream": false,
                        "thinking": {"type": "disabled"},
                        "output_config": {"effort": "xhigh"},
                        "tools": [{
                            "type": "web_search_20260209",
                            "name": "web_search",
                            "allowed_domains": ["8.8.8.8"]
                        }],
                        "messages": [{"role": "user", "content": "Find the allowed doc"}]
                    })
                    .to_string(),
                ))
                .expect("cross-protocol request"),
        )
        .await
        .expect("cross-protocol response");
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body");
    let payload: Value = serde_json::from_slice(&body).expect("Anthropic JSON response");
    let content = payload["content"].as_array().expect("content array");

    let server_use = content
        .iter()
        .find(|block| block["type"] == "server_tool_use")
        .expect("cross-protocol Anthropic response must contain server_tool_use");
    let server_use_id = server_use["id"].as_str().expect("server_tool_use id");
    assert_eq!(server_use["name"], "web_search");
    assert_eq!(server_use["input"]["query"], "allowed doc lookup");

    let server_result = content
        .iter()
        .find(|block| block["type"] == "web_search_tool_result")
        .expect("cross-protocol Anthropic response must contain web_search_tool_result");
    assert_eq!(server_result["tool_use_id"], server_use_id);
    assert_eq!(
        server_result["content"][0]["url"],
        stub_url,
        "unexpected server_result={server_result}"
    );
    assert_eq!(server_result["content"][0]["title"], stub_title);
    assert!(content.iter().any(|block| {
        block["type"] == "text"
            && block["text"]
                .as_str()
                .is_some_and(|t| t.contains("Answer grounded on allowed host."))
    }));
    assert_eq!(payload["usage"]["server_tool_use"]["web_search_requests"], 1);

    // Upstream OpenAI request must NOT contain web_search_options, MUST contain StraviaRead,
    // and allowed_domains from native web_search_20260209 must have overwritten the model's value.
    {
        let recorded = requests.lock();
        assert_eq!(recorded.len(), 2);
        let round0: Value =
            serde_json::from_str(recorded[0].split_once("\r\n\r\n").unwrap().1).unwrap();
        assert!(
            round0.get("web_search_options").is_none(),
            "OpenAI upstream must not receive web_search_options: {round0}"
        );
        assert!(
            round0["tools"]
                .as_array()
                .is_some_and(|tools| tools.iter().any(|t| t["function"]["name"] == "StraviaRead"))
        );
        let round1: Value =
            serde_json::from_str(recorded[1].split_once("\r\n\r\n").unwrap().1).unwrap();
        assert!(
            round1["messages"]
                .to_string()
                .contains("https://8.8.8.8/allowed-doc"),
            "allowed_domains override should allow 8.8.8.8 and execute search cleanly: {round1}"
        );
    }

    close_test_gateway(gateway, data_dir).await;
}
