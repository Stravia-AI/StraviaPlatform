use super::*;
use crate::db::models::{CreateApiKey, UpdateApiKey};
use serde_json::{Value, json};
use tokio::net::TcpListener;

struct Reader {
    listener: TcpListener,
    token: String,
    principal: stravia_runtime_contract::Principal,
}

impl Reader {
    async fn new(gateway: &Gateway) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let route = configure_route_with_id(gateway, "reader", &[url]).await;
        bind_test_route(gateway, route).await;
        let key = gateway
            .admin()
            .create_api_key(CreateApiKey {
                key: None,
                name: "Read branches".into(),
                rpm_limit: None,
                expires_at: None,
                project_id: None,
                transparent_injection_enabled: true,
                history_recall_enabled: true,
                spend_reset_policy: None,
                spend_limit: None,
            })
            .await
            .unwrap();
        Self {
            listener,
            token: key.token,
            principal: stravia_runtime_contract::Principal::new(key.id),
        }
    }

    async fn read(&self, gateway: &Gateway, skip: &str, arguments: Value) -> (String, String) {
        self.read_with_tools(gateway, skip, arguments, json!([]))
            .await
    }

    async fn read_with_tools(
        &self,
        gateway: &Gateway,
        skip: &str,
        arguments: Value,
        tools: Value,
    ) -> (String, String) {
        let mut body = json!({
            "model": "reader",
            "messages": [{"role":"user", "content":"Read the requested source."}]
        });
        if tools.is_array() {
            body["tools"] = tools;
        } else {
            body["web_search_options"] = tools;
        }
        let request = Request::post("/v1/chat/completions")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {}", self.token))
            .header("x-stravia-skip-injection", skip)
            .body(Body::from(body.to_string()))
            .unwrap();
        let client = crate::proxy::server::create_router(gateway.clone()).oneshot(request);
        let upstream = async {
            let mut call = openai_response("");
            call["choices"][0]["message"]["tool_calls"] = json!([{
                "id":"read-source", "type":"function",
                "function":{"name":"StraviaRead", "arguments":arguments.to_string()}
            }]);
            call["choices"][0]["finish_reason"] = json!("tool_calls");
            let mut description: Option<String> = None;
            let mut result = None;
            for response in [call, openai_response("Read complete.")] {
                let (mut socket, raw) = accept_test_inference_request(&self.listener).await;
                let (headers, body) = raw.split_once("\r\n\r\n").unwrap();
                assert!(
                    !headers
                        .to_ascii_lowercase()
                        .contains("x-stravia-skip-injection")
                );
                let body: Value = serde_json::from_str(body).unwrap();
                let tool = body["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|tool| tool["function"]["name"] == "StraviaRead")
                    .expect("basic reader");
                let advertised = tool["function"]["description"].as_str().unwrap();
                if let Some(initial) = &description {
                    assert_eq!(initial, advertised, "exposure changed during hidden turn");
                    let message = body["messages"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|message| message["tool_call_id"] == "read-source")
                        .expect("read result");
                    result = Some(message["content"].as_str().unwrap().to_owned());
                } else {
                    description = Some(advertised.to_owned());
                }
                write_test_openai_response(&mut socket, &raw, response).await;
            }
            (description.unwrap(), result.unwrap())
        };
        let (response, captured) =
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                tokio::join!(client, upstream)
            })
            .await
            .expect("both inference rounds");
        let response = response.unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        captured
    }
}

#[tokio::test]
async fn query_and_search_turns_cannot_use_the_fetch_branch() {
    let url = "https://8.8.8.8/allowed-doc";
    let (gateway, dir, searches) =
        anthropic_web_search::setup_web_search_gateway(url, "Allowed Host Doc").await;
    let reader = Reader::new(&gateway).await;
    let file = reader
        .own(
            &gateway,
            "text/plain",
            bytes::Bytes::from_static(b"owned text"),
        )
        .await;
    for path in [
        file,
        format!(
            "stravia://tool-executions/{}",
            stravia_runtime_contract::identifier::new_llm_id()
        ),
    ] {
        let (description, denied) = reader
            .read_with_tools(&gateway, "*", json!({"path":path}), json!({}))
            .await;
        assert!(!description.contains("stravia://artifacts/"));
        assert!(!description.contains("stravia://tool-executions/"));
        assert!(denied.contains("Basic reading was not exposed"), "{denied}");
    }
    // A regression in the source guard must never reach the cited host.
    *gateway.public_read_fetch_policy_hook.write() = Some(Arc::new(LocalWebProviderOnly));
    let query = json!({"path":"stravia://search", "body":{"question":"allowed doc lookup"}});
    let (description, result) = reader
        .read(&gateway, "web_search.fetch", query.clone())
        .await;
    assert!(description.contains("stravia://search"));
    assert!(!description.contains("/sources/"));
    assert!(result.contains(url), "{result}");
    let report: Value = serde_json::from_str(&result).unwrap();
    let turn = report["path"].as_str().unwrap();
    assert_eq!(searches.load(Ordering::SeqCst), 1);
    let (_, denied) = reader
        .read(
            &gateway,
            "web_search.fetch",
            json!({"path":format!("{turn}/sources/1")}),
        )
        .await;
    assert!(denied.contains("Networking was not exposed"), "{denied}");
    for arguments in [query, json!({"path":turn, "body":{"question":"more?"}})] {
        let (description, denied) = reader.read(&gateway, "web_search.query", arguments).await;
        assert!(!description.contains("stravia://search"));
        assert!(description.contains("/sources/"));
        assert!(denied.contains("Networking was not exposed"), "{denied}");
    }
    assert_eq!(searches.load(Ordering::SeqCst), 1);
    close_test_gateway(gateway, dir).await;
}

struct LocalWebProviderOnly;

#[async_trait]
impl crate::PublicReadFetchPolicyHook for LocalWebProviderOnly {
    async fn evaluate(
        &self,
        _: &crate::PublicReadFetchPolicyRequest<'_>,
    ) -> crate::PublicReadFetchPolicyDecision {
        crate::PublicReadFetchPolicyDecision::DirectStage2 {
            provider_kind_or_id: None,
            fail_closed: true,
            fallback_reason: "local test provider".into(),
            metadata: Default::default(),
        }
    }
}

#[tokio::test]
async fn fetched_pages_and_their_snapshots_require_fetch_not_query() {
    use crate::mcp::read::tests::{RecordingFetchAdapter, enable_web_search_gate};

    let dir = tempfile::tempdir().unwrap();
    let factory = Arc::new(
        crate::test_support::StubWebProviderFactory::new("stub-fetch", false, true)
            .with_requires_api_key(false),
    );
    let gateway = Gateway::builder(crate::config::GatewayConfig {
        data_dir: dir.path().to_owned(),
        ..Default::default()
    })
    .web_provider_factory(factory.clone())
    .public_read_fetch_policy_hook(Arc::new(LocalWebProviderOnly))
    .build()
    .await
    .unwrap();
    let provider = gateway
        .admin()
        .create_web_provider(crate::db::models::CreateWebProvider {
            name: "Isolated fetch".into(),
            kind: "stub-fetch".into(),
            api_key: None,
            proxy_mode: "none".into(),
            config: None,
        })
        .await
        .unwrap();
    let fetched = Arc::new(parking_lot::Mutex::new(Vec::new()));
    factory.set_adapter(
        provider.id.clone(),
        Arc::new(RecordingFetchAdapter {
            id: provider.id.clone(),
            fetched: fetched.clone(),
            markdown: format!("{}page two", "verified source\n".repeat(210)),
        }),
    );
    gateway
        .storage
        .web_providers()
        .unwrap()
        .save_settings(&crate::db::models::WebAccessSettings {
            fetch_provider_ids: vec![provider.id],
            ..Default::default()
        })
        .await
        .unwrap();
    enable_web_search_gate(&gateway, true).await;
    let reader = Reader::new(&gateway).await;
    let url = "https://8.8.8.8/article";
    let (_, page) = reader
        .read(&gateway, "web_search.query", json!({"path":url}))
        .await;
    let page: Value = serde_json::from_str(&page).unwrap();
    assert!(
        page["content"]
            .as_str()
            .unwrap()
            .contains("verified source")
    );
    let next = page["next_path"].as_str().unwrap();
    let (_, denied) = reader
        .read(&gateway, "web_search.fetch", json!({"path":url}))
        .await;
    assert!(
        denied.contains("External reading is unavailable"),
        "{denied}"
    );
    let snapshot = next.split_once(":cursor=").unwrap().0;
    for path in [next.to_owned(), format!("{snapshot}:download")] {
        let (_, denied) = reader
            .read(&gateway, "web_search.fetch", json!({"path":path}))
            .await;
        assert!(denied.contains("snapshot is unavailable"), "{denied}");
    }
    let (_, allowed) = reader
        .read(&gateway, "web_search.query", json!({"path":next}))
        .await;
    assert!(allowed.contains("page two"), "{allowed}");
    enable_web_search_gate(&gateway, false).await;
    let (_, disabled) = reader
        .read(&gateway, "web_search.query", json!({"path":next}))
        .await;
    assert!(disabled.contains("snapshot is unavailable"), "{disabled}");
    assert_eq!(fetched.lock().as_slice(), &[url]);
    close_test_gateway(gateway, dir).await;
}

impl Reader {
    async fn own(&self, gateway: &Gateway, mime: &str, bytes: bytes::Bytes) -> String {
        gateway
            .artifact_store()
            .unwrap()
            .ingest(
                &self.principal,
                mime,
                Some(bytes.len() as u64),
                stravia_runtime_contract::artifact::bytes_stream(bytes),
                std::time::Duration::from_secs(3600),
            )
            .await
            .unwrap()
            .reference()
    }
}

#[tokio::test]
async fn read_media_gates_each_source_and_its_continuation_by_actual_modality() {
    use base64::{Engine, engine::general_purpose::STANDARD};

    let dir = tempfile::tempdir().unwrap();
    let gateway = Gateway::new(crate::config::GatewayConfig {
        data_dir: dir.path().to_owned(),
        ..Default::default()
    })
    .await
    .unwrap();
    let reader = Reader::new(&gateway).await;
    let image = reader
        .own(
            &gateway,
            "image/png",
            STANDARD
                .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")
                .unwrap()
                .into(),
        )
        .await;
    let audio = reader
        .own(
            &gateway,
            "audio/wav",
            bytes::Bytes::from_static(b"RIFF\x26\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x80>\0\0\0}\0\0\x02\0\x10\0data\x02\0\0\0\0\0"),
        )
        .await;
    let document = reader
        .own(
            &gateway,
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            crate::mcp::read::tests::office_docx_bytes("Regional figures"),
        )
        .await;
    let report = |path: &str, answer: &str| {
        openai_response(
            &json!({
                "answer": format!("{answer} [{path}]"),
                "artifacts": [{"path":path}], "limitations":[]
            })
            .to_string(),
        )
    };
    let (url, calls, requests) = serve_openai_sequence_with_requests(vec![
        report(&audio, "Recorded silence"),
        report(&image, "One pixel"),
        openai_response("Unexpected execution"),
    ])
    .await;
    media::enable_media_reader(&gateway, url).await;
    let no_image = "media_understanding.image";
    let no_audio = "media_understanding.audio";
    for path in [&image, &document] {
        let (description, denied) = reader.read(&gateway, no_image, json!({"path":path})).await;
        assert!(!description.contains("Office"));
        assert!(description.contains("WAV"));
        assert!(
            denied.contains("Media Understanding was not exposed"),
            "{denied}"
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let (_, spoken) = reader.read(&gateway, no_image, json!({"path":audio})).await;
    assert!(spoken.contains("Recorded silence"), "{spoken}");
    let spoken: Value = serde_json::from_str(&spoken).unwrap();
    let turn = spoken["path"].as_str().unwrap();
    for args in [
        json!({"path":audio}),
        json!({"path":turn, "body":{"question":"repeat?"}}),
        json!({"path":turn, "body":{"question":"compare?", "attachments":[image]}}),
    ] {
        let (description, denied) = reader.read(&gateway, no_audio, args).await;
        assert!(description.contains("Office"));
        assert!(!description.contains("WAV"));
        assert!(
            denied.contains("Media Understanding was not exposed"),
            "{denied}"
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let (_, extracted) = reader
        .read(&gateway, no_audio, json!({"path":document}))
        .await;
    assert!(extracted.contains("Regional figures"), "{extracted}");
    let extracted: Value = serde_json::from_str(&extracted).unwrap();
    let (_, denied) = reader
        .read(&gateway, no_image, json!({"path":extracted["read_path"]}))
        .await;
    assert!(denied.contains("snapshot is unavailable"), "{denied}");
    let (_, seen) = reader.read(&gateway, no_audio, json!({"path":image})).await;
    assert!(seen.contains("One pixel"), "{seen}");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(requests.lock()[0].contains("input_audio"));
    assert!(requests.lock()[1].contains("data:image/jpeg;base64"));
    close_test_gateway(gateway, dir).await;
}

#[tokio::test]
async fn excluding_advanced_reads_keeps_owned_text_and_execution_status_but_not_history() {
    use crate::history_marker::{PlatformMarkerInput, PublicExecutionInput};
    use std::time::Duration;
    use stravia_runtime_contract::protocol::ir::ToolCall;

    let dir = tempfile::tempdir().unwrap();
    let gateway = Gateway::new(crate::config::GatewayConfig {
        data_dir: dir.path().to_owned(),
        ..Default::default()
    })
    .await
    .unwrap();
    let reader = Reader::new(&gateway).await;
    let file = reader
        .own(
            &gateway,
            "text/plain",
            bytes::Bytes::from_static(b"budget line"),
        )
        .await;
    let marker = gateway
        .history_markers
        .create_platform(
            &reader.principal,
            PlatformMarkerInput {
                tool_id: "stravia-read".into(),
                call: ToolCall {
                    id: "earlier".into(),
                    name: "StraviaRead".into(),
                    arguments: json!({"path":file}).to_string(),
                },
                activity: "Reading content".into(),
                execution_limit: Duration::from_secs(60),
            },
        )
        .await
        .unwrap();
    let execution = gateway
        .history_markers
        .create_public_execution(
            &reader.principal,
            &marker.reference,
            PublicExecutionInput {
                source_run_id: None,
                retention: Duration::from_secs(3600),
                deadline_unix_ms: chrono::Utc::now().timestamp_millis() + 60_000,
            },
        )
        .await
        .unwrap();
    let skip = "web_search,media_understanding,media_generation,history_recall";
    let header = json!({"version":1,"representation":"text","source_truncated":false,"limitations":[],"text_bytes":3}).to_string();
    let mut snapshot = (header.len() as u32).to_be_bytes().to_vec();
    snapshot.extend_from_slice(header.as_bytes());
    snapshot.extend_from_slice(b"old");
    let legacy = reader
        .own(
            &gateway,
            "application/vnd.stravia.read-snapshot",
            snapshot.into(),
        )
        .await;
    let (_, denied) = reader.read(&gateway, skip, json!({"path":legacy})).await;
    assert!(denied.contains("snapshot is unavailable"), "{denied}");
    let (_, content) = reader.read(&gateway, skip, json!({"path":file})).await;
    assert!(content.contains("budget line"), "{content}");
    let path = format!("stravia://tool-executions/{execution}");
    let (_, status) = reader.read(&gateway, skip, json!({"path":path})).await;
    let status: Value = serde_json::from_str(&status).unwrap();
    assert_eq!(status["path"], path);
    assert_eq!(status["status"], "pending");
    let history = json!({"path":"stravia://history/"});
    let (description, denied) = reader.read(&gateway, skip, history.clone()).await;
    assert!(!description.contains("stravia://history/"));
    assert!(
        denied.contains("History Recall is disabled for this API key."),
        "{denied}"
    );
    let (_, allowed) = reader.read(&gateway, "web_search", history).await;
    assert!(allowed.contains("# stravia://history/"), "{allowed}");
    close_test_gateway(gateway, dir).await;
}

#[tokio::test]
async fn explicit_and_mcp_read_under_wildcard_preserve_search_and_live_history_grant() {
    use rmcp::model::{CallToolRequestParams, InitializeRequestParams, ProtocolVersion};
    use rmcp::transport::{
        StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
    };
    use rmcp::{ClientLifecycleMode, ClientServiceExt};

    let url = "https://8.8.8.8/search-result";
    let (gateway, dir, calls) =
        anthropic_web_search::setup_web_search_gateway(url, "Search result").await;
    let reader = Reader::new(&gateway).await;
    let query = json!({"path":"stravia://search", "body":{"question":"latest release"}});
    let explicit = json!([{"type":"function", "function":{
        "name":"StraviaRead", "description":"Read a source",
        "parameters":{"type":"object", "properties":{"path":{"type":"string"}}}
    }}]);
    let (description, result) = reader
        .read_with_tools(&gateway, "*", query.clone(), explicit.clone())
        .await;
    assert!(description.contains("stravia://history/"));
    assert!(result.contains(url), "{result}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let history = json!({"path":"stravia://history/"});
    let (_, allowed) = reader
        .read_with_tools(&gateway, "*", history.clone(), explicit.clone())
        .await;
    assert!(allowed.contains("# stravia://history/"), "{allowed}");

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
    let router = crate::proxy::server::create_router(gateway.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("x-stravia-skip-injection", "*".parse().unwrap());
    let transport = StreamableHttpClientTransport::with_client(
        reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .unwrap(),
        StreamableHttpClientTransportConfig::with_uri(endpoint).auth_header(reader.token.clone()),
    );
    let client = InitializeRequestParams::default()
        .serve_with_lifecycle(
            transport,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await
        .unwrap();
    let listed = client.list_tools(None).await.unwrap();
    let description = listed
        .tools
        .iter()
        .find(|tool| tool.name == "StraviaRead")
        .unwrap()
        .description
        .as_deref()
        .unwrap();
    assert!(description.contains("stravia://search"));
    assert!(description.contains("stravia://history/"));
    let result = client
        .call_tool(
            CallToolRequestParams::new("StraviaRead")
                .with_arguments(query.as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    assert!(result.structured_content.unwrap().to_string().contains(url));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let history_call = || {
        CallToolRequestParams::new("StraviaRead")
            .with_arguments(history.as_object().unwrap().clone())
    };
    let result = client.call_tool(history_call()).await.unwrap();
    assert_eq!(
        result.structured_content.unwrap()["read_path"],
        "stravia://history/"
    );

    gateway
        .admin()
        .update_api_key(
            reader.principal.api_key_id(),
            UpdateApiKey {
                history_recall_enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let result = client.call_tool(history_call()).await.unwrap();
    assert_eq!(result.is_error, Some(true));
    let disabled = "History Recall is disabled for this API key.";
    assert!(serde_json::to_string(&result).unwrap().contains(disabled));
    let (description, denied) = reader
        .read_with_tools(&gateway, "*", history, explicit)
        .await;
    assert!(!description.contains("stravia://history/"));
    assert!(denied.contains(disabled), "{denied}");
    drop(client);
    server.abort();
    close_test_gateway(gateway, dir).await;
}
