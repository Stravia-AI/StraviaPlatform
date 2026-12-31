use super::*;
use crate::host::{HostHttpResponse, HostWebSocket};
use crate::runtime::{
    compilation_cache_tests::base_component, deadline_tests::state,
    profile_admission_tests::snapshot, *,
};
use stravia_protocol_contract::protocol::ir::{AiItem, Role, ToolCall};
use stravia_protocol_contract::protocol::ir::{
    ContentBlock, Continuation, MediaSource, MessageContent, ToolSpec,
};
use stravia_vendor_sdk::{
    ModelMetadata,
    net::{Field, Options},
};

fn slot(request: Arc<AiRequest>) -> Option<Handles> {
    Handles::new(request, OPEN_RESPONSES_2026_04_24, snapshot("custom"))
}

#[tokio::test]
async fn cancelled_and_expired_operations_do_not_consume_handles() {
    for cancelled in [true, false] {
        let mut s = state(Deadline::from_now(if cancelled {
            Duration::from_secs(10)
        } else {
            Duration::ZERO
        }));
        s.operation = Some(Operation::Infer);
        s.handles = slot(Arc::new(AiRequest::new("source", vec![])));
        let id = s.handles.as_ref().unwrap().id;
        if cancelled {
            s.cancellation.cancel();
        }
        assert!(http::Host::read(&mut s, id).await.is_err());
        assert!(
            http::Host::encode_from_handle(&mut s, id, "target".into(), None, b"{}".to_vec())
                .await
                .is_err()
        );
        assert!(s.handles.as_ref().unwrap().request.is_some());
        assert!(
            http::Host::ws_send(&mut s, Resource::new_borrow(0), id + 1)
                .await
                .unwrap()
                .is_err()
        );
    }
}

#[tokio::test]
async fn read_uses_selected_protocol_and_override_size_is_bounded() {
    for protocol in [
        OPEN_RESPONSES_2026_04_24,
        OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        ANTHROPIC_MESSAGES_2023_06_01,
        GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
        stravia_protocol_contract::protocol::ids::BEDROCK_CONVERSE_V1,
        stravia_protocol_contract::protocol::ids::COHERE_CHAT_V2,
        stravia_protocol_contract::protocol::ids::GATEWAY_LANGUAGE_MODEL_V4,
        stravia_protocol_contract::protocol::ids::WATSONX_TEXT_CHAT_V1,
    ] {
        let mut s = state(Deadline::from_now(Duration::from_secs(10)));
        s.operation = Some(Operation::Infer);
        let mut source = AiRequest::new("source", vec![AiItem::output_text("ok")]);
        source.parameters.top_k = Some(4);
        let source = Arc::new(source);
        let mut provider = snapshot("custom");
        provider.protocol = protocol.to_string();
        let prepare = || {
            ExecutionInput::Inference {
                provider: provider.encode_for_host().unwrap(),
                request: source.clone(),
            }
            .prepare(true)
            .unwrap()
            .1
        };
        s.handles = prepare();
        let id = s.handles.as_ref().unwrap().id;
        assert_eq!(
            http::Host::read(&mut s, id).await.unwrap(),
            crate::encode_request_payload(&source, &protocol.to_string()).body
        );
        s.handles = prepare();
        let id = s.handles.as_ref().unwrap().id;
        assert!(
            http::Host::encode_from_handle(&mut s, id, "target".into(), None, vec![0; 2049])
                .await
                .unwrap()
                .is_err()
        );
        assert!(http::Host::read(&mut s, id).await.is_err());
    }
}

#[test]
fn route_hints_override_stale_metadata_without_exposing_tools() {
    for (id, endpoint, key) in [
        (
            "ollama",
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            "inference_has_tools",
        ),
        (
            "google-vertex-anthropic",
            ANTHROPIC_MESSAGES_2023_06_01,
            "inference_stream",
        ),
    ] {
        for enabled in [true, false] {
            let mut provider = snapshot(id);
            provider.protocol = endpoint.to_string();
            provider
                .operation_metadata
                .insert(key.into(), (!enabled).into());
            provider
                .operation_metadata
                .insert("keep".into(), "value".into());
            let mut request = AiRequest::new("source", vec![]);
            request.stream.enabled = enabled;
            request.tool_choice =
                enabled.then_some(stravia_protocol_contract::protocol::ir::ToolChoice::Required);
            let mut provider = provider.encode_for_host().unwrap();
            if enabled {
                provider.operation_metadata.clear();
            }
            let (input, slot) = ExecutionInput::Inference {
                provider,
                request: Arc::new(request),
            }
            .prepare(true)
            .unwrap();
            let hints: Value = serde_json::from_slice(&input.provider.operation_metadata).unwrap();
            let expected = if enabled {
                serde_json::json!({(key):true})
            } else {
                serde_json::json!({(key):false, "keep":"value"})
            };
            assert_eq!(hints, expected);
            assert!(slot.unwrap().target.operation_metadata.is_empty());
        }
    }
}

#[tokio::test]
async fn inference_endpoint_rejects_wire_overrides_of_hard_output_limit() {
    for (key, value) in [
        ("max_output_tokens", serde_json::json!(512)),
        ("max_tokens", serde_json::json!(512)),
        ("max_completion_tokens", serde_json::json!(512)),
        (
            "generationConfig",
            serde_json::json!({"maxOutputTokens":512}),
        ),
    ] {
        for patch in [
            serde_json::json!({"target_controls":true,"set":{(key):value}}),
            serde_json::json!({"target_controls":true,"remove":[key]}),
        ] {
            let mut s = state(Deadline::from_now(Duration::from_secs(10)));
            s.operation = Some(Operation::Infer);
            let mut source = AiRequest::new("source", vec![AiItem::output_text("hello")]);
            source.generation.max_tokens = Some(512);
            s.handles = slot(Arc::new(source));
            let id = s.handles.as_ref().unwrap().id;
            let error = http::Host::encode_from_handle(
                &mut s,
                id,
                "target".into(),
                Some(256),
                serde_json::to_vec(&patch).unwrap(),
            )
            .await
            .unwrap()
            .unwrap_err();
            assert_eq!(error.code, "invalid", "{patch}");
        }
    }
}

#[tokio::test]
async fn handle_patch_applies_before_framing_and_rejects_reuse() {
    let mut s = state(Deadline::from_now(Duration::from_secs(10)));
    s.operation = Some(Operation::Infer);
    let mut source = AiRequest::new("source", vec![AiItem::output_text("hello")]);
    source.generation.temperature = Some(0.7);
    source.generation.presence_penalty = Some(0.1);
    source.generation.max_tokens = Some(512);
    source.parameters.metadata = Some([("route".into(), "test".into())].into());
    source.parameters.background = Some(true);
    source.parameters.store = Some(false);
    source.parameters.continuation = Some(Continuation::PreviousResponse("resp_tip".into()));
    s.handles = slot(Arc::new(source));
    let id = s.handles.as_ref().unwrap().id;
    let patch = serde_json::json!({
        "responses_websocket":true,"remove_sampling_params":true,"remove_penalty_and_stop_params":true,
        "unstored_prompt_cache_key":"affinity"
    });
    let encoded = http::Host::encode_from_handle(
        &mut s,
        id,
        "target".into(),
        Some(256),
        serde_json::to_vec(&patch).unwrap(),
    )
    .await
    .unwrap()
    .unwrap();
    let continuation = http::Host::response_continuation(&mut s, encoded.body)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(continuation.previous_response_id, "resp_tip");
    assert_eq!(continuation.store, Some(false));
    let bytes = s
        .inference_handles()
        .unwrap()
        .take_body(encoded.body)
        .unwrap();
    let frame: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(frame["type"], "response.create");
    assert_eq!(frame["metadata"]["route"], "test");
    assert!(frame.get("client_metadata").is_none());
    assert_eq!(frame["prompt_cache_key"], "affinity");
    assert_eq!(frame["max_output_tokens"], 256);
    for key in [
        "temperature",
        "presence_penalty",
        "stream",
        "background",
        "instructions",
    ] {
        assert!(frame.get(key).is_none());
    }
    assert!(
        http::Host::response_continuation(&mut s, encoded.body)
            .await
            .is_err()
    );
    assert!(
        http::Host::ws_send(&mut s, Resource::new_borrow(0), encoded.body)
            .await
            .is_err()
    );
}

#[tokio::test]
#[ignore = "requires stravia-build-vendors --all"]
async fn bundled_components_opt_in_to_inference_explicitly() {
    assert_eq!(
        LoadedPlugin::minimum_host_for_wit("stravia:inference", "1.0.0"),
        Some("0.9.0")
    );
    let runtime = VendorRuntime::new().unwrap();
    let dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/vendor-plugins-all");
    let manifest: Vec<Value> =
        serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest.len(), 9);
    for entry in manifest {
        let id = entry["vendor_id"].as_str().unwrap();
        let bytes = std::fs::read(dir.join(entry["file"].as_str().unwrap())).unwrap();
        let plugin = runtime.load(&bytes).await.unwrap();
        let imports = plugin.imported_stravia_packages();
        assert_eq!(
            imports.get("stravia:inference").map(String::as_str),
            (id == "base").then_some("1.0.0"),
            "{id}"
        );
    }
}

#[tokio::test]
async fn handles_are_store_bound_typed_and_single_use() {
    let request = Arc::new(AiRequest::new("source", vec![AiItem::output_text("hello")]));
    let mut a = state(Deadline::from_now(Duration::from_secs(10)));
    let mut b = state(Deadline::from_now(Duration::from_secs(10)));
    assert!(http::Host::read(&mut a, 0).await.is_err());
    a.operation = Some(Operation::Infer);
    b.operation = Some(Operation::Infer);
    a.handles = slot(request.clone());
    b.handles = slot(request.clone());
    let id = a.handles.as_ref().unwrap().id;
    assert!(http::Host::read(&mut b, id).await.is_err());
    assert!(http::Host::read(&mut a, u64::MAX).await.is_err());
    let wire = http::Host::encode_from_handle(&mut a, id, "target".into(), None, b"{}".to_vec())
        .await
        .unwrap()
        .unwrap();
    assert!(http::Host::read(&mut a, id).await.is_err());
    let other_id = b.handles.as_ref().unwrap().id;
    let other =
        http::Host::encode_from_handle(&mut b, other_id, "other".into(), None, b"{}".to_vec())
            .await
            .unwrap()
            .unwrap();
    assert!(b.inference_handles().unwrap().take_body(wire.body).is_err());
    assert!(b.inference_handles().unwrap().take_body(other.body).is_ok());
    let slot = a.inference_handles().unwrap();
    assert!(slot.take_body(id).is_err());
    let bytes = slot.take_body(wire.body).unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["model"],
        "target"
    );
    assert!(slot.take_body(wire.body).is_err());
    assert_eq!(request.model, "source");
    b.handles = Handles::new(
        request.clone(),
        OPEN_RESPONSES_2026_04_24,
        snapshot("custom"),
    );
    drop(b);
    assert_eq!(Arc::strong_count(&request), 1);
}

#[test]
fn handle_encoding_preserves_format_one_controls_and_wire_bytes() {
    use stravia_protocol_contract::protocol::ir::{CompactionControl, ReasoningSummary};
    let protocol = OPEN_RESPONSES_2026_04_24.to_string();
    let mut source = AiRequest::new("source", vec![AiItem::output_text("引号\"和换行\n")]);
    source.instructions = Some("instructions".into());
    source.generation.max_tokens = Some(4096);
    source.reasoning.summary = Some(ReasoningSummary::Detailed);
    source.parameters.compaction = Some(CompactionControl {
        threshold_tokens: Some(65536),
    });
    source.parameters.native_tools =
        serde_json::from_value(serde_json::json!([{"type":"web_search"}])).unwrap();
    let mut legacy: AiRequest =
        serde_json::from_slice(&crate::encode_request_payload(&source, &protocol).body).unwrap();
    legacy.normalize_parameters();
    legacy.model = "target".into();
    legacy.generation.max_tokens = Some(2048);
    let legacy = serde_json::from_slice(&serde_json::to_vec(&legacy).unwrap()).unwrap();
    let prepared = prepare_request(
        Arc::new(source),
        OPEN_RESPONSES_2026_04_24,
        "target".into(),
        Some(2048),
    )
    .unwrap();
    assert!(native_compaction_requested(&prepared));
    let state = state(Deadline::from_now(Duration::from_secs(10)));
    let wire = |request| {
        state
            .encode_wire(&protocol, request, None, Vec::new())
            .unwrap()
    };
    let (expected, actual) = (wire(legacy), wire(prepared));
    assert_eq!(actual.path, expected.path);
    assert_eq!(actual.headers, expected.headers);
    assert_eq!(actual.body, expected.body);
}

#[derive(Default)]
struct Capture(
    Arc<Mutex<Option<Request>>>,
    Arc<AtomicU64>,
    &'static str,
    Mutex<Vec<Request>>,
);

struct ProbeResponse(Mutex<Option<Vec<u8>>>);
#[async_trait]
impl HostHttpResponse for ProbeResponse {
    async fn status(&self) -> Result<u16, HostFailure> {
        Ok(200)
    }
    async fn headers(&self) -> Result<Vec<Field>, HostFailure> {
        Ok(vec![])
    }
    async fn read_body(&self) -> Result<Option<Vec<u8>>, HostFailure> {
        Ok(self.0.lock().unwrap().take())
    }
}
struct Socket(ConnectRequest, Arc<Mutex<Option<Request>>>, Arc<AtomicU64>);
#[async_trait]
impl HostWebSocket for Socket {
    fn handshake_status(&self) -> u16 {
        101
    }
    fn handshake_headers(&self) -> Vec<Field> {
        Vec::new()
    }
    fn is_fresh_handshake(&self) -> bool {
        false
    }
    async fn send(&self, message: WebSocketMessage) -> Result<(), HostFailure> {
        assert_eq!(self.2.load(Relaxed), 1);
        let WebSocketMessage::Text(text) = message else {
            panic!("expected text frame")
        };
        assert!(
            self.1
                .lock()
                .unwrap()
                .replace(Request {
                    method: "WS".into(),
                    url: self.0.url.clone(),
                    headers: self.0.headers.clone(),
                    body: text.into_bytes()
                })
                .is_none()
        );
        Err(HostFailure::new(ErrorKind::Trapped, "captured frame"))
    }
    async fn next(&self) -> Result<Option<WebSocketMessage>, HostFailure> {
        panic!("unexpected read")
    }
    async fn close(&self, _: Option<String>) -> Result<(), HostFailure> {
        Ok(())
    }
}

#[async_trait]
impl HostServices for Capture {
    fn http_start(
        &self,
        request: Request,
        _: Options,
    ) -> Result<Arc<dyn HostHttpResponse>, HostFailure> {
        if self.1.load(Relaxed) == 0 {
            let payload = match self.2 {
                "ollama" if request.url.ends_with("/api/show") => {
                    serde_json::json!({"capabilities":["completion"]})
                }
                "gitlab" if request.url.ends_with("/direct_access") => {
                    serde_json::json!({"token":"fixture", "headers":{"x-test":"ok"}})
                }
                "sap-ai-core" if request.url.ends_with("/oauth") => {
                    serde_json::json!({"access_token":"fixture"})
                }
                _ => panic!("unexpected request before emit_started"),
            };
            self.3.lock().unwrap().push(request);
            return Ok(Arc::new(ProbeResponse(Mutex::new(Some(
                payload.to_string().into_bytes(),
            )))));
        }
        assert_eq!(self.1.load(Relaxed), 1);
        assert!(self.0.lock().unwrap().replace(request).is_none());
        Err(HostFailure::new(ErrorKind::Trapped, "captured"))
    }
    async fn emit_event(&self, event: RuntimeEvent) -> Result<(), HostFailure> {
        if matches!(event, RuntimeEvent::UpstreamStarted) {
            self.1.fetch_add(1, Relaxed);
        }
        Ok(())
    }
    async fn ws_connect(
        &self,
        request: ConnectRequest,
        opts: Options,
    ) -> Result<Arc<dyn HostWebSocket>, HostFailure> {
        assert_eq!(self.1.load(Relaxed), 0);
        let continuation = opts
            .iter()
            .find(|(k, _)| *k == stravia_vendor_sdk::net::keys::CONTINUATION)
            .map(|(_, v)| v);
        assert_eq!(continuation, (self.2 != "stored_ws").then_some("resp_tip"));
        Ok(Arc::new(Socket(request, self.0.clone(), self.1.clone())))
    }
    async fn read_private_state(&self) -> Result<Option<Vec<u8>>, HostFailure> {
        assert!(matches!(self.2, "gitlab" | "sap-ai-core"));
        Ok(None)
    }
    async fn write_private_state(&self, _: Vec<u8>) -> Result<(), HostFailure> {
        assert!(matches!(self.2, "gitlab" | "sap-ai-core"));
        Ok(())
    }
    fn log(&self, _: LogLevel, _: &str) {}
    fn generation_is_current(&self, _: u64) -> bool {
        true
    }
}

fn long_request() -> AiRequest {
    // 1000 轮 Responses，包含长历史和成对的调用、工具结果。
    let mut items = vec![
        AiItem {
            role: Role::User,
            content: MessageContent::Blocks(vec![ContentBlock::Image {
                source: MediaSource::Base64 {
                    media_type: "image/png".into(),
                    data: "AQ==".into(),
                },
                detail: None,
                cache_control: Some(Default::default()),
            }]),
            ..AiItem::output_text("")
        },
        AiItem::thinking("thought", None),
        AiItem::output_text("answer"),
    ];
    for i in 0..999 {
        let id = format!("call_{i}");
        items.push(AiItem {
            role: Role::User,
            ..AiItem::output_text(format!("1000-128-42 turn {i}"))
        });
        items.push(AiItem::function_call(ToolCall::json(
            id.clone(),
            "lookup",
            "{}",
        )));
        items.push(AiItem::function_call_output(
            id,
            format!("1000-128-42 lookup {i}").into(),
        ));
        items.push(AiItem::output_text(
            "Lookup complete. The requested record was found.",
        ));
    }
    items.push(AiItem {
        role: Role::User,
        ..AiItem::output_text("1000-128-42")
    });
    let mut request = AiRequest::new("source", items);
    request.meta.source_protocol = Some(OPEN_RESPONSES_2026_04_24);
    request.generation.temperature = Some(0.7);
    request.generation.max_tokens = Some(1234);
    request.instructions = Some("system prompt".into());
    request.tools = Some(vec![ToolSpec {
        name: "lookup".into(),
        parameters: serde_json::json!({"type":"object","properties":{}}),
        description: None,
        strict: None,
        defer_loading: None,
    }]);
    request.generation.top_p = Some(0.8);
    request.generation.frequency_penalty = Some(0.1);
    request.generation.presence_penalty = Some(0.2);
    request.generation.stop = Some(vec!["stop".into()]);
    request.parameters.top_k = Some(4);
    request
}

fn assert_same_wire(expected: &Request, actual: &Request) {
    assert_eq!(expected.method, actual.method);
    assert_eq!(expected.url, actual.url);
    assert_eq!(expected.headers, actual.headers);
    assert!(
        expected.body == actual.body,
        "wire body differs at {:?} (lengths {} vs {})",
        expected
            .body
            .iter()
            .zip(&actual.body)
            .position(|(a, b)| a != b),
        expected.body.len(),
        actual.body.len()
    );
}

#[tokio::test]
#[ignore = "requires built base component and STRAVIA_WASM_PHASE_STATS=1; run in isolation"]
async fn compare_base_wire_and_phases() {
    use stravia_protocol_contract::protocol::ir::{
        AgentMessageBlock, AgentMessagePart, ToolChoice,
    };
    use stravia_protocol_contract::thinking::TargetThinkingControl;
    let runtime = VendorRuntime::new().unwrap();
    let current = runtime.load(&base_component()).await.unwrap();
    let baseline = match std::env::var_os("R9_HANDLE_BEFORE_WASM") {
        Some(path) => Some(runtime.load(&std::fs::read(path).unwrap()).await.unwrap()),
        None => None,
    };
    let stats = STATS.as_ref().unwrap();
    let source = long_request();
    let chat = OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1;
    let responses = OPEN_RESPONSES_2026_04_24;
    let messages = ANTHROPIC_MESSAGES_2023_06_01;
    let gemini = GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
    for (name, id, endpoint, model) in [
        ("http", "openai", responses, "gpt-5"),
        ("ws", "openai", responses, "gpt-5"),
        ("stored_ws", "openai", responses, "gpt-5"),
        ("chat", "openai", chat, "gpt-5"),
        ("messages", "anthropic", messages, "claude-sonnet-4-5"),
        ("deepseek", "deepseek", chat, "deepseek-chat"),
        ("volcengine", "volcengine", chat, "doubao"),
        ("gemini", "google", gemini, "gemini-3-pro"),
        ("azure", "azure", chat, "gpt-5"),
        ("cognitive", "azure-cognitive-services", chat, "gpt-5"),
        ("native", "google-vertex", gemini, "gemini-3-pro"),
        ("openai", "google-vertex", chat, "target"),
        (
            "stream",
            "google-vertex-anthropic",
            messages,
            "claude-sonnet-4-5",
        ),
        (
            "nonstream",
            "google-vertex-anthropic",
            messages,
            "claude-sonnet-4-5",
        ),
        ("cloudflare", "cloudflare-ai-gateway", chat, "target"),
        ("ollama", "ollama", chat, "target"),
        ("no_tools", "ollama", chat, "target"),
        ("gitlab", "gitlab", chat, "target"),
        ("sap-ai-core", "sap-ai-core", chat, "target"),
    ] {
        let mut provider = snapshot(id);
        provider.protocol = endpoint.to_string();
        provider.model = Some(model.into());
        provider
            .credentials
            .insert("apiKey".into(), "fixture".into());
        provider.model_metadata = Some(ModelMetadata {
            extensions: BTreeMap::from([(
                "limit".into(),
                serde_json::json!({"output":4096,"context":8192}),
            )]),
            ..Default::default()
        });
        // 内置目录没有 volcengine。模拟 Core 注册动态 profile 并注入同一份快照。
        let dynamic = (id == "volcengine").then(|| {
            let mut profile = current
                .descriptor()
                .provider("openai-compatible")
                .unwrap()
                .clone();
            profile.provider_id = id.into();
            profile.implementation = Some("@ai-sdk/openai-compatible".into());
            provider.operation_metadata.insert(
                "vendor_profile".into(),
                serde_json::to_value(&profile).unwrap(),
            );
            profile
        });
        let mut request = source.clone();
        request.generation.max_tokens = Some(8192);
        match id {
            "openai" => {
                provider.base_url = "https://api.openai.com/v1".into();
                provider
                    .operation_metadata
                    .insert("transport_affinity".into(), "  affinity  ".into());
                if matches!(name, "http" | "chat") {
                    request.items.push(AiItem {
                        content: MessageContent::Blocks(vec![ContentBlock::AgentMessage(
                            Box::new(AgentMessageBlock {
                                id: None,
                                author: Some("worker".into()),
                                recipient: Some("main".into()),
                                content: vec![AgentMessagePart::Text("agent result".into())],
                            }),
                        )]),
                        ..AiItem::output_text("")
                    });
                }
                if endpoint == responses {
                    request.parameters.store = Some(name == "stored_ws");
                    if name == "http" {
                        provider
                            .operation_metadata
                            .insert("transport_preference".into(), "http-only".into());
                    } else {
                        request.parameters.continuation =
                            Some(Continuation::PreviousResponse("resp_tip".into()));
                    }
                }
            }
            "anthropic" => {
                provider.base_url = "https://api.anthropic.com".into();
                request.reasoning.target_control = Some(TargetThinkingControl::Effort {
                    value: "high".into(),
                });
            }
            "google" => provider.base_url = "https://generativelanguage.googleapis.com".into(),
            "deepseek" => request.tool_choice = Some(ToolChoice::Required),
            "google-vertex" => provider.channel = name.into(),
            "google-vertex-anthropic" => request.stream.enabled = name == "stream",
            "ollama" if name == "no_tools" => request.tools = None,
            "cloudflare-ai-gateway" => {
                provider
                    .credentials
                    .insert("apiToken".into(), "fixture".into());
            }
            "sap-ai-core" => {
                for (key, value) in [
                    ("tokenUrl", "https://example.invalid/oauth"),
                    ("clientId", "fixture"),
                    ("clientSecret", "fixture"),
                    ("resourceGroup", "test"),
                ] {
                    provider.options.insert(key.into(), value.into());
                }
            }
            _ => (),
        }
        let request = Arc::new(request);
        let mut expected: Option<(Request, Vec<Request>)> = None;
        for before in [true, false] {
            let capture = Arc::new(Capture(
                Default::default(),
                Default::default(),
                name,
                Default::default(),
            ));
            let scope = OperationScope::new(
                capture.clone(),
                CancellationToken::new(),
                Deadline::from_now(Duration::from_secs(60)),
                0,
            );
            let input = if before {
                let (provider, input) =
                    crate::encode_protocol_selection(&provider, &request).unwrap();
                ExecutionInput::Encoded(types::OperationInput { provider, input })
            } else {
                ExecutionInput::Inference {
                    provider: provider.encode_for_host().unwrap(),
                    request: request.clone(),
                }
            };
            let plugin = if before {
                baseline.as_ref().unwrap_or(&current)
            } else {
                &current
            };
            let registered = dynamic.as_ref().map(|profile| {
                let mut descriptor = plugin.descriptor().clone();
                descriptor.providers.push(profile.clone());
                plugin.with_descriptor(descriptor)
            });
            let plugin = registered.as_ref().unwrap_or(plugin);
            let input0 = stats.execute_input_bytes.load(Relaxed);
            let encode0 = stats.hostcall_encode_input_bytes.load(Relaxed);
            let err = runtime
                .execute(
                    plugin,
                    &provider.channel,
                    Operation::Infer.into(),
                    input,
                    scope,
                )
                .await
                .unwrap_err();
            let sent = capture
                .0
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| panic!("{id}/{name} no request: {err:?}"));
            let probes = std::mem::take(&mut *capture.3.lock().unwrap());
            let input = stats.execute_input_bytes.load(Relaxed) - input0;
            let encode = stats.hostcall_encode_input_bytes.load(Relaxed) - encode0;
            eprintln!(
                "before={before} case={id}/{name} execute_input_bytes={input} hostcall_encode_input_bytes={encode} body_bytes={}",
                sent.body.len()
            );
            assert_eq!(capture.1.load(Relaxed), 1);
            assert_eq!(
                sent.method,
                if matches!(name, "ws" | "stored_ws") {
                    "WS"
                } else {
                    "POST"
                }
            );
            assert_eq!(
                probes.len(),
                usize::from(matches!(name, "ollama" | "gitlab" | "sap-ai-core"))
            );
            assert_eq!(input <= 20, !before);
            assert_eq!((1..2048).contains(&encode), !before);
            if let Some((old, preflight)) = &expected {
                assert_same_wire(old, &sent);
                for (a, b) in preflight.iter().zip(&probes) {
                    assert_same_wire(a, b);
                }
                let body: Value = serde_json::from_slice(&sent.body).unwrap();
                match name {
                    "http" | "ws" => assert_eq!(body["prompt_cache_key"], "affinity"),
                    "stored_ws" => assert!(body.get("prompt_cache_key").is_none()),
                    "messages" => {
                        assert_eq!(body["max_tokens"], 4096);
                        assert_eq!(body["thinking"]["display"], "summarized");
                    }
                    "deepseek" => assert_eq!(body["thinking"]["type"], "disabled"),
                    "cognitive" | "azure" | "chat" => {
                        assert_eq!(body["max_completion_tokens"], 4096);
                        assert!(body.get("temperature").is_none());
                    }
                    "ollama" => assert!(body.get("tools").is_none()),
                    "stream" => assert!(sent.url.ends_with(":streamRawPredict")),
                    "nonstream" => assert!(sent.url.ends_with(":rawPredict")),
                    _ => (),
                }
            } else {
                expected = Some((sent, probes));
            }
        }
    }
}

#[tokio::test]
#[ignore = "requires built base component and STRAVIA_WASM_PHASE_STATS=1; run in isolation"]
async fn compare_custom_wire_and_phases() {
    let runtime = VendorRuntime::new().unwrap();
    let current = runtime.load(&base_component()).await.unwrap();
    let baseline = match std::env::var_os("R9_HANDLE_BEFORE_WASM") {
        Some(path) => Some(runtime.load(&std::fs::read(path).unwrap()).await.unwrap()),
        None => None,
    };
    let stats = STATS.as_ref().unwrap();
    let request = long_request();
    for (name, endpoint, model) in [
        ("responses", OPEN_RESPONSES_2026_04_24, "target"),
        ("ws", OPEN_RESPONSES_2026_04_24, "target"),
        ("chat", OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1, "target"),
        ("messages", ANTHROPIC_MESSAGES_2023_06_01, "target"),
        (
            "gemini",
            GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
            "gemini-3-pro",
        ),
        (
            "deepseek",
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            "deepseek-chat",
        ),
        (
            "azure_origin",
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            "gpt-5",
        ),
        ("official", OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1, "gpt-5"),
        ("official_responses", OPEN_RESPONSES_2026_04_24, "gpt-5"),
        ("prune", OPEN_RESPONSES_2026_04_24, "target"),
    ] {
        let mut request = request.clone();
        let mut provider = snapshot("custom");
        provider.protocol = endpoint.to_string();
        provider.model = Some(model.into());
        if name == "ws" {
            provider.options.insert("use_websocket".into(), true.into());
            request.parameters.continuation =
                Some(Continuation::PreviousResponse("resp_tip".into()));
        }
        if name == "deepseek" {
            provider
                .options
                .insert("reasoning_field".into(), "reasoning".into());
            provider
                .options
                .insert("ensure_reasoning_field".into(), true.into());
        }
        if name == "azure_origin" {
            provider.base_url = "https://example.openai.azure.com/openai/v1".into();
        }
        if name.starts_with("official") {
            provider.base_url = "https://api.openai.com/v1".into();
        }
        if name == "gemini" {
            provider.base_url = "https://generativelanguage.googleapis.com".into();
        }
        let request = Arc::new(request);
        if matches!(name, "messages" | "gemini" | "prune" | "chat") {
            provider.model_metadata = Some(ModelMetadata {
                extensions: BTreeMap::from([
                    (
                        "limit".into(),
                        serde_json::json!({"output":1024,"context":8192}),
                    ),
                    (
                        "compat".into(),
                        serde_json::json!({"supportsSamplingParams":false,"supportsPenaltyAndStopParams":false}),
                    ),
                ]),
                ..Default::default()
            });
        }
        let mut expected: Option<Request> = None;
        for before in [true, false] {
            let plugin = if before {
                baseline.as_ref().unwrap_or(&current)
            } else {
                &current
            };
            let mut total = vec![];
            let mut guest = vec![];
            let iterations = 7;
            for _ in 0..iterations {
                let capture = Arc::new(Capture::default());
                let scope = OperationScope::new(
                    capture.clone(),
                    CancellationToken::new(),
                    Deadline::from_now(Duration::from_secs(60)),
                    0,
                );
                let input0 = stats.execute_input_bytes.load(Relaxed);
                let encode0 = stats.hostcall_encode_input_bytes.load(Relaxed);
                let http0 = stats.http_start_body_bytes.load(Relaxed);
                let guest0 = stats.guest_ns.load(Relaxed);
                let now = std::time::Instant::now();
                let input = if before {
                    let (provider, input) =
                        crate::encode_protocol_selection(&provider, &request).unwrap();
                    ExecutionInput::Encoded(types::OperationInput { provider, input })
                } else {
                    ExecutionInput::Inference {
                        provider: provider.encode_for_host().unwrap(),
                        request: request.clone(),
                    }
                };
                let err = runtime
                    .execute(plugin, "default", Operation::Infer.into(), input, scope)
                    .await
                    .unwrap_err();
                total.push(now.elapsed().as_micros() as u64);
                guest.push((stats.guest_ns.load(Relaxed) - guest0) / 1000);
                let sent = capture
                    .0
                    .lock()
                    .unwrap()
                    .take()
                    .unwrap_or_else(|| panic!("no HTTP request: {err:?}"));
                let input = stats.execute_input_bytes.load(Relaxed) - input0;
                let encode = stats.hostcall_encode_input_bytes.load(Relaxed) - encode0;
                let http = if name == "ws" {
                    assert_eq!(sent.method, "WS");
                    sent.body.len() as u64
                } else {
                    stats.http_start_body_bytes.load(Relaxed) - http0
                };
                assert_eq!(http, sent.body.len() as u64);
                assert_eq!(input < 2048, !before);
                assert_eq!(encode < 2048, !before);
                if total.len() == 1 {
                    eprintln!(
                        "before={before} case={name} execute_input_bytes={input} hostcall_encode_input_bytes={encode} body_bytes={http}"
                    );
                    let value: serde_json::Value = serde_json::from_slice(&sent.body).unwrap();
                    if name != "gemini" {
                        assert_eq!(value["model"], model);
                    }
                    if name == "prune" || name == "chat" {
                        for key in [
                            "temperature",
                            "top_p",
                            "stop",
                            "frequency_penalty",
                            "presence_penalty",
                        ] {
                            assert!(value.get(key).is_none());
                        }
                    }
                    if name == "messages" {
                        assert_eq!(value["max_tokens"], 1024);
                        assert!(
                            value["messages"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .any(|m| m.pointer("/content/0/cache_control/type").is_some())
                        );
                    }
                    if name == "deepseek" {
                        assert!(
                            value["messages"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .any(|m| m["role"] == "assistant" && m["reasoning"].is_string())
                        );
                    }
                    if name == "responses" {
                        assert_eq!(value["temperature"], 0.7);
                    }
                    if name == "ws" {
                        assert_eq!(value["type"], "response.create");
                        assert_eq!(value["previous_response_id"], "resp_tip");
                    }
                }
                if let Some(original) = &expected {
                    assert_same_wire(original, &sent);
                } else {
                    expected = Some(sent);
                }
            }
            total.sort_unstable();
            guest.sort_unstable();
            let p95 = (95_usize * iterations).div_ceil(100) - 1;
            eprintln!(
                "before={before} case={name} n={iterations} execute_us_p50/p95={}/{} execute_guest_excl_hostcall_us_p50/p95={}/{}",
                total[iterations / 2],
                total[p95],
                guest[iterations / 2],
                guest[p95]
            );
        }
    }
}
