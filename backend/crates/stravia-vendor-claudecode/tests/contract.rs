//! Canonical/codec contracts and real Component regressions against isolated host services.
//! Build the vendor artifacts with `task build:vendors:all` before running this test.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;
use stravia_vendor_runtime::host::{HostStateCell, StateError, StateScope, StateSnapshot};

use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{Value, json};
use stravia_protocol_codec::transform::ProtocolTransform;
use stravia_runtime_contract::protocol::ir::{
    AiRequest, AiStreamDelta, NativeTool, ReasoningSummary,
};
use stravia_runtime_contract::{CancellationToken, Deadline};
use stravia_vendor_runtime::{
    HostFailure, HostHttpResponse, HostServices, HostWebSocket, LoadedPlugin, LogLevel,
    OperationScope, RuntimeError, RuntimeEvent, VendorRuntime,
};
use stravia_vendor_sdk::net::{ConnectRequest, Field, Options, Request as HttpRequest};
use stravia_vendor_sdk::{
    AllowanceRequest, AllowanceResetOutcome, AllowanceResetRequest, AuthRequest, AuthResponse,
    AuthStep, DiscoverRequest, ErrorKind, OperationInput, OperationOutput, ProviderSnapshot,
};

const UPSTREAM: &str = "https://api.anthropic.com";
const CHANNEL: &str = "oauth";
const ACCOUNT_UUID: &str = "00000000-0000-4000-8000-0000000000aa";

fn artifact() -> std::path::PathBuf {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .join("target/vendor-plugins-all");
    let manifest_path = dir.join("manifest.json");
    let bytes = std::fs::read(&manifest_path).unwrap_or_else(|error| {
        panic!(
            "cannot read {} ({error}); run task build:vendors:all",
            manifest_path.display()
        )
    });
    let manifest: Value = serde_json::from_slice(&bytes).unwrap();
    let entry = manifest
        .as_array()
        .and_then(|entries| {
            entries
                .iter()
                .find(|entry| entry["vendor_id"] == "claude-code")
        })
        .expect("claude-code missing from vendor manifest; run task build:vendors:all");
    dir.join(entry["file"].as_str().unwrap())
}

struct MockResponse {
    status: u16,
    content_type: &'static str,
    request_id: Option<String>,
    body: Mutex<Option<Vec<u8>>>,
}

#[async_trait]
impl HostHttpResponse for MockResponse {
    async fn status(&self) -> Result<u16, HostFailure> {
        Ok(self.status)
    }

    async fn headers(&self) -> Result<Vec<Field>, HostFailure> {
        let mut headers = vec![Field {
            name: "content-type".into(),
            bytes: self.content_type.as_bytes().to_vec(),
        }];
        if let Some(id) = &self.request_id {
            headers.push(Field {
                name: "request-id".into(),
                bytes: id.as_bytes().to_vec(),
            });
        }
        Ok(headers)
    }

    async fn read_body(&self) -> Result<Option<Vec<u8>>, HostFailure> {
        Ok(self.body.lock().take())
    }
}

type ScriptedReply = (u16, &'static str, String, Option<String>);

#[derive(Default)]
struct StateStore {
    cells: Mutex<BTreeMap<(u8, String), StateSnapshot>>,
    conflicts: AtomicUsize,
    cancelled: AtomicBool,
    fail_tool_handoff: AtomicBool,
    cancel_tool_handoff: AtomicBool,
}

struct TestCell {
    store: Arc<StateStore>,
    key: (u8, String),
}

#[async_trait]
impl HostStateCell for TestCell {
    async fn load(&self) -> Result<StateSnapshot, StateError> {
        if self.store.cancelled.load(Ordering::SeqCst) {
            return Err(StateError::new("cancelled", "operation cancelled"));
        }
        Ok(self
            .store
            .cells
            .lock()
            .get(&self.key)
            .cloned()
            .unwrap_or(StateSnapshot {
                revision: 0,
                payload: None,
            }))
    }

    async fn compare_exchange(
        &self,
        revision: u64,
        payload: Option<Vec<u8>>,
    ) -> Result<bool, StateError> {
        if self.store.cancelled.load(Ordering::SeqCst) {
            return Err(StateError::new("cancelled", "operation cancelled"));
        }
        let tool_handoff = self.key.1 == "claude-tools-v1"
            && payload
                .as_deref()
                .is_some_and(|bytes| bytes.windows(4).any(|part| part == b"Read"));
        if tool_handoff && self.store.cancel_tool_handoff.load(Ordering::SeqCst) {
            self.store.cancelled.store(true, Ordering::SeqCst);
            return Err(StateError::new("cancelled", "operation cancelled"));
        }
        if tool_handoff && self.store.fail_tool_handoff.load(Ordering::SeqCst) {
            return Err(StateError::new("storage", "state write failed"));
        }
        if self
            .store
            .conflicts
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            return Ok(false);
        }
        let mut cells = self.store.cells.lock();
        let entry = cells.entry(self.key.clone()).or_insert(StateSnapshot {
            revision: 0,
            payload: None,
        });
        if entry.revision != revision {
            return Ok(false);
        }
        entry.revision += 1;
        entry.payload = payload;
        Ok(true)
    }
}

/// 按 URL 前缀路由的上游桩；未匹配的请求以 404 返回，便于断言调用序列。
#[derive(Default)]
struct MockServices {
    routes: Vec<(&'static str, u16, &'static str, String)>,
    script: Mutex<VecDeque<ScriptedReply>>,
    requests: Mutex<Vec<HttpRequest>>,
    private_state: Mutex<Option<Vec<u8>>>,
    state: Arc<StateStore>,
    deltas: Mutex<Vec<AiStreamDelta>>,
    reject_assistant_prefill: bool,
    /// 宿主可见的有序事件：`start`、`request`、`failed`。
    wire_log: Mutex<Vec<&'static str>>,
}

#[async_trait]
impl HostServices for MockServices {
    fn validate_net_option(
        &self,
        key: &str,
        value: &str,
    ) -> Result<(), stravia_vendor_sdk::net::OptionError> {
        stravia_vendor_sdk::net::validate_host_option(key, value)
    }

    fn http_start(
        &self,
        request: HttpRequest,
        _options: Options,
    ) -> Result<Arc<dyn HostHttpResponse>, HostFailure> {
        self.wire_log.lock().push("request");
        if self.reject_assistant_prefill {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            if body["messages"]
                .as_array()
                .and_then(|messages| messages.last())
                .is_some_and(|message| message["role"] == "assistant")
            {
                self.requests.lock().push(request);
                return Ok(Arc::new(MockResponse {
                    status: 400,
                    content_type: "application/json",
                    request_id: None,
                    body: Mutex::new(Some(
                        json!({
                            "type": "error",
                            "error": {
                                "type": "invalid_request_error",
                                "message": "This model does not support assistant message prefill. The conversation must end with a user message."
                            }
                        })
                        .to_string()
                        .into_bytes(),
                    )),
                }));
            }
        }
        if let Some((status, content_type, body, request_id)) = self.script.lock().pop_front() {
            self.requests.lock().push(request);
            return Ok(Arc::new(MockResponse {
                status,
                content_type,
                request_id,
                body: Mutex::new(Some(body.into_bytes())),
            }));
        }
        let route = self
            .routes
            .iter()
            .find(|(prefix, ..)| request.url.starts_with(prefix));
        self.requests.lock().push(request);
        let (status, content_type, body) = route
            .map(|(_, status, content_type, body)| (*status, *content_type, body.clone()))
            .unwrap_or((404, "application/json", "{}".into()));
        Ok(Arc::new(MockResponse {
            status,
            content_type,
            request_id: None,
            body: Mutex::new(Some(body.into_bytes())),
        }))
    }

    async fn ws_connect(
        &self,
        _request: ConnectRequest,
        _options: Options,
    ) -> Result<Arc<dyn HostWebSocket>, HostFailure> {
        Err(HostFailure::new(
            ErrorKind::Trapped,
            "no websocket upstream",
        ))
    }

    async fn read_private_state(&self) -> Result<Option<Vec<u8>>, HostFailure> {
        Ok(self.private_state.lock().clone())
    }

    async fn write_private_state(&self, bytes: Vec<u8>) -> Result<(), HostFailure> {
        *self.private_state.lock() = Some(bytes);
        Ok(())
    }

    async fn open_state(
        &self,
        scope: StateScope,
        key: String,
    ) -> Result<Arc<dyn HostStateCell>, StateError> {
        if self.state.cancelled.load(Ordering::SeqCst) {
            return Err(StateError::new("cancelled", "operation cancelled"));
        }
        let scope = match scope {
            StateScope::Provider => 0,
            StateScope::Conversation => 1,
        };
        Ok(Arc::new(TestCell {
            store: Arc::clone(&self.state),
            key: (scope, key),
        }))
    }

    async fn emit_event(&self, event: RuntimeEvent) -> Result<(), HostFailure> {
        match event {
            RuntimeEvent::UpstreamStarted => self.wire_log.lock().push("start"),
            RuntimeEvent::Failed { .. } => self.wire_log.lock().push("failed"),
            RuntimeEvent::Delta(delta) => self.deltas.lock().push(delta),
            RuntimeEvent::Completed | RuntimeEvent::Compacted => {}
        }
        Ok(())
    }

    fn log(&self, _level: LogLevel, _message: &str) {}

    fn generation_is_current(&self, _generation: u64) -> bool {
        true
    }
}

const SSE_TOOL_USE: &str = concat!(
    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n",
    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"_read\",\"input\":{}}}\n\n",
    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"a\\\"}\"}}\n\n",
    "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":5}}\n\n",
    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
);

fn provider(credentials: BTreeMap<String, Value>) -> ProviderSnapshot {
    ProviderSnapshot {
        provider_id: "claude-code".into(),
        channel: CHANNEL.into(),
        base_url: UPSTREAM.into(),
        protocol: "anthropic-messages".into(),
        options: BTreeMap::new(),
        credentials,
        model: Some("claude-sonnet-4-5".into()),
        model_metadata: None,
        client_headers: Vec::new(),
        operation_metadata: BTreeMap::from([
            (
                "client_installation_id".into(),
                json!("00000000-0000-4000-8000-000000000001"),
            ),
            ("client_tools_used".into(), json!([])),
            ("dialogue_prompt_index".into(), json!(1)),
            ("user_turn_index".into(), json!(1)),
        ]),
    }
}

fn signed_in() -> ProviderSnapshot {
    provider(BTreeMap::from([
        ("access_token".into(), json!("sk-ant-oat01-test")),
        ("account_uuid".into(), json!(ACCOUNT_UUID)),
    ]))
}

/// 以 Anthropic 客户端入口解码请求，与服务端收到 `/v1/messages` 时的路径一致。
fn anthropic_client_request(body: Value) -> AiRequest {
    let endpoint =
        stravia_vendor_common::common::endpoint("anthropic-messages/messages/2023-06-01")
            .expect("anthropic endpoint is registered");
    ProtocolTransform::global()
        .bind(endpoint, endpoint)
        .expect("anthropic transform binds")
        .decode_request(body)
        .expect("client request decodes")
}

#[test]
fn unified_tools_and_summary_cross_the_anthropic_codec_boundary() {
    let request = anthropic_client_request(json!({
        "model":"claude-sonnet-4-5",
        "max_tokens":4096,
        "thinking":{"type":"adaptive","display":"omitted"},
        "output_config":{"effort":"low"},
        "tools":[
            {"name":"read","input_schema":{"type":"object","properties":{
                "cache_control":{"type":"string"}}},
             "strict":true,"defer_loading":false,"eager_input_streaming":true,
             "cache_control":{"type":"ephemeral","ttl":"5m"},
             "allowed_callers":["direct"],"input_examples":[{}],"citations":{"enabled":true}},
            {"type":"web_search_20250305","name":"web_search","max_uses":8,
             "allowed_domains":["example.com"],"user_location":{"type":"approximate","city":"Paris"},
             "search_profile":"client-profile"}
        ],
        "metadata":{"user_id":"client-identity"},
        "messages":[{"role":"user","content":"Read a."}]
    }));
    assert_eq!(request.reasoning.summary, Some(ReasoningSummary::None));
    let tools = request.tools.as_ref().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].strict, Some(true));
    assert_eq!(tools[0].defer_loading, Some(false));
    assert_eq!(
        tools[0].parameters["properties"]["cache_control"]["type"],
        "string"
    );
    let [NativeTool::WebSearch(search)] = request.parameters.native_tools.as_slice() else {
        panic!("expected unified native web search");
    };
    assert_eq!(search.max_uses, Some(8));
    assert_eq!(search.allowed_domains, ["example.com"]);
    assert_eq!(
        search.user_location.as_ref().unwrap().city.as_deref(),
        Some("Paris")
    );
    let encoded = stravia_vendor_common::common::encode_inference_request(
        "anthropic-messages/messages/2023-06-01",
        request,
    )
    .unwrap();
    assert_eq!(encoded.body["tools"][0]["name"], "read");
    assert_eq!(encoded.body["tools"][1]["type"], "web_search_20250305");
    assert_eq!(encoded.body["tools"][1]["name"], "web_search");
    for tool in encoded.body["tools"].as_array().unwrap() {
        for field in [
            "eager_input_streaming",
            "cache_control",
            "allowed_callers",
            "input_examples",
            "citations",
            "search_profile",
        ] {
            assert!(tool.get(field).is_none(), "{field}");
        }
    }
}

fn cached_runtime() -> VendorRuntime {
    let dir = std::env::var_os("STRAVIA_TEST_CACHE_DIR")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("NEXTEST")
                .filter(|v| !v.is_empty())
                .map(|_| std::env::temp_dir().join("stravia-test-runtime-cache"))
        })
        .unwrap_or_else(|| {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../..")
                .join("target/test-runtime-cache")
        })
        .join("wasmtime-images");
    VendorRuntime::with_cache(&dir)
        .or_else(|_| {
            VendorRuntime::with_cache(std::env::temp_dir().join("stravia-test-wasmtime-images"))
        })
        .unwrap_or_else(|_| VendorRuntime::new().expect("runtime"))
}

async fn load_plugin() -> (&'static VendorRuntime, &'static LoadedPlugin) {
    static RUNTIME: OnceLock<VendorRuntime> = OnceLock::new();
    // The runtime cache holds weak references; keep the compiled component pinned.
    static PLUGIN: tokio::sync::OnceCell<LoadedPlugin> = tokio::sync::OnceCell::const_new();
    let runtime = RUNTIME.get_or_init(cached_runtime);
    let plugin = PLUGIN.get_or_init(|| load_component(runtime)).await;
    (runtime, plugin)
}

async fn load_component(runtime: &VendorRuntime) -> LoadedPlugin {
    let bytes = std::fs::read(artifact()).unwrap();
    runtime.load(&bytes).await.expect("component loads")
}

async fn run(
    runtime: &VendorRuntime,
    plugin: &LoadedPlugin,
    services: &Arc<MockServices>,
    input: OperationInput,
) -> Result<OperationOutput, RuntimeError> {
    let scope = OperationScope::new(
        Arc::clone(services) as Arc<dyn HostServices>,
        CancellationToken::new(),
        Deadline::from_now(Duration::from_secs(60)),
        0,
    );
    let (operation, encoded) = input
        .encode_for_host()
        .map_err(|_| RuntimeError::InvalidOutput)?;
    drop(input);
    runtime
        .execute(plugin, CHANNEL, operation, encoded, scope)
        .await
}

#[tokio::test(flavor = "current_thread")]
async fn allowance_read_queries_reset_status_without_consuming() {
    let (runtime, plugin) = load_plugin().await;
    let services = Arc::new(MockServices {
        routes: vec![
            (
                "https://api.anthropic.com/api/oauth/usage?cedar_ember=1&skip_spend=1",
                200,
                "application/json",
                json!({"cedar_ember": {"eligible": true, "at_limit": true, "grants": []}})
                    .to_string(),
            ),
            (
                "https://api.anthropic.com/api/oauth/usage",
                200,
                "application/json",
                json!({"five_hour": {"utilization": 50}}).to_string(),
            ),
            (
                "https://api.anthropic.com/api/oauth/profile",
                200,
                "application/json",
                "{}".into(),
            ),
        ],
        ..MockServices::default()
    });
    let output = run(
        runtime,
        plugin,
        &services,
        OperationInput::Allowance {
            provider: signed_in(),
            request: AllowanceRequest::default(),
        },
    )
    .await
    .unwrap();
    let OperationOutput::Allowance(allowance) = output else {
        panic!("expected allowance")
    };
    assert_eq!(allowance.resets.unwrap().remaining, 0);
    let requests = services.requests.lock();
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|request| request.method == "GET"));
    assert!(
        requests
            .iter()
            .any(|request| request.url.ends_with("?cedar_ember=1&skip_spend=1"))
    );
}

#[tokio::test(flavor = "current_thread")]
async fn failed_reset_status_lookup_leaves_balance_unknown() {
    let (runtime, plugin) = load_plugin().await;
    let services = Arc::new(MockServices {
        routes: vec![
            (
                "https://api.anthropic.com/api/oauth/usage?cedar_ember=1&skip_spend=1",
                503,
                "application/json",
                "{}".into(),
            ),
            (
                "https://api.anthropic.com/api/oauth/usage",
                200,
                "application/json",
                json!({"five_hour": {"utilization": 50}}).to_string(),
            ),
            (
                "https://api.anthropic.com/api/oauth/profile",
                200,
                "application/json",
                "{}".into(),
            ),
        ],
        ..MockServices::default()
    });
    let output = run(
        runtime,
        plugin,
        &services,
        OperationInput::Allowance {
            provider: signed_in(),
            request: AllowanceRequest::default(),
        },
    )
    .await
    .unwrap();
    let OperationOutput::Allowance(allowance) = output else {
        panic!("expected allowance")
    };
    assert!(allowance.resets.is_none());
    assert!(
        services
            .requests
            .lock()
            .iter()
            .all(|request| request.method == "GET")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn reset_posts_once_to_profile_organization_and_rejects_unknown_result() {
    let (runtime, plugin) = load_plugin().await;
    let organization = "00000000-0000-4000-8000-0000000000bb";
    let request_id = "00000000-0000-4000-8000-0000000000cc";
    for result in ["reset", "future_result"] {
        let services = Arc::new(MockServices {
            routes: vec![
                (
                    "https://api.anthropic.com/api/oauth/profile",
                    200,
                    "application/json",
                    json!({"organization": {"uuid": organization}}).to_string(),
                ),
                (
                    "https://api.anthropic.com/api/organizations/",
                    200,
                    "application/json",
                    json!({"result": result}).to_string(),
                ),
            ],
            ..MockServices::default()
        });
        let output = run(
            runtime,
            plugin,
            &services,
            OperationInput::Allowance {
                provider: signed_in(),
                request: AllowanceRequest {
                    model: None,
                    reset: Some(AllowanceResetRequest {
                        grant_id: "grant-one".into(),
                        request_id: request_id.into(),
                    }),
                },
            },
        )
        .await;
        if result == "reset" {
            let OperationOutput::Allowance(allowance) = output.unwrap() else {
                panic!("expected allowance")
            };
            let result = allowance.reset_result.unwrap();
            assert_eq!(result.request_id, request_id);
            assert_eq!(result.outcome, AllowanceResetOutcome::Reset);
        } else {
            assert!(output.is_err());
        }
        let requests = services.requests.lock();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[1].method, "POST");
        assert_eq!(
            requests[0].headers.get("authorization"),
            Some(b"Bearer sk-ant-oat01-test".as_slice())
        );
        assert_eq!(
            requests[1].headers.get("authorization"),
            requests[0].headers.get("authorization")
        );
        assert_eq!(
            requests[1].url,
            format!("https://api.anthropic.com/api/organizations/{organization}/reset_rate_limits")
        );
        let body: Value = serde_json::from_slice(&requests[1].body).unwrap();
        assert_eq!(
            body,
            json!({"program": "cedar_ember", "grant_id": "grant-one", "request_id": request_id})
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn invalid_reset_request_never_contacts_upstream() {
    let (runtime, plugin) = load_plugin().await;
    let services = Arc::new(MockServices::default());
    let result = run(
        runtime,
        plugin,
        &services,
        OperationInput::Allowance {
            provider: signed_in(),
            request: AllowanceRequest {
                model: None,
                reset: Some(AllowanceResetRequest {
                    grant_id: "grant-one".into(),
                    request_id: "not-a-uuid".into(),
                }),
            },
        },
    )
    .await;
    assert!(result.is_err());
    assert!(services.requests.lock().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn compact_is_unsupported_without_upstream_request() {
    let (runtime, plugin) = load_plugin().await;
    let services = Arc::new(MockServices::default());
    let error = run(
        runtime,
        plugin,
        &services,
        OperationInput::Compact {
            provider: signed_in(),
            request: AiRequest::new("claude-sonnet-4-5", Vec::new()),
        },
    )
    .await
    .expect_err("compact is unsupported");
    assert!(matches!(
        error,
        RuntimeError::Plugin {
            kind: ErrorKind::Unsupported,
            ..
        }
    ));
    assert!(services.requests.lock().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn responses_tail_prefill_is_dropped_without_losing_completed_tool_history() {
    let (runtime, plugin) = load_plugin().await;
    let services = Arc::new(MockServices {
        routes: vec![(UPSTREAM, 200, "text/event-stream", SSE_TOOL_USE.into())],
        reject_assistant_prefill: true,
        ..MockServices::default()
    });
    let endpoint = stravia_vendor_common::common::endpoint("open-responses/responses/2026-04-24")
        .expect("Responses endpoint is registered");
    let request = ProtocolTransform::global()
        .bind(endpoint, endpoint)
        .unwrap()
        .decode_request(json!({
            "model": "claude-sonnet-5-5",
            "input": [
                {"role": "user", "content": "read the file"},
                {"type": "function_call", "call_id": "call_read", "name": "read", "arguments": "{\"path\":\"a\"}"},
                {"type": "function_call_output", "call_id": "call_read", "output": "retained tool result"},
                {"role": "assistant", "content": "unsupported response prefix"}
            ]
        }))
        .unwrap();
    let mut provider = signed_in();
    provider.model = Some("claude-sonnet-5-5".into());
    let output = run(
        runtime,
        plugin,
        &services,
        OperationInput::Infer { provider, request },
    )
    .await
    .expect("a model without prefill accepts the converted tool continuation");
    let requests = services.requests.lock();
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["content"][0]["text"], "read the file");
    assert_eq!(messages[1]["content"][0]["id"], "call_read");
    assert_eq!(messages[1]["content"][0]["name"], "_read");
    assert_eq!(messages[1]["content"][0]["input"], json!({"path": "a"}));
    assert_eq!(messages[2]["role"], "user");
    assert_eq!(messages[2]["content"][0]["tool_use_id"], "call_read");
    assert_eq!(messages[2]["content"][0]["content"], "retained tool result");
    let OperationOutput::Infer(response) = output else {
        panic!("expected parsed Infer output");
    };
    assert_eq!(response.id, "msg_1");
    assert_eq!(response.tool_calls().next().unwrap().name, "read");
}

#[tokio::test(flavor = "current_thread")]
async fn responses_auto_truncation_sends_complete_tool_continuation_history() {
    let (runtime, plugin) = load_plugin().await;
    let services = Arc::new(MockServices {
        routes: vec![(UPSTREAM, 200, "text/event-stream", SSE_TOOL_USE.into())],
        ..MockServices::default()
    });
    let endpoint = stravia_vendor_common::common::endpoint("open-responses/responses/2026-04-24")
        .expect("Responses endpoint is registered");
    let request = ProtocolTransform::global()
        .bind(endpoint, endpoint)
        .expect("Responses transform binds")
        .decode_request(json!({
            "model": "claude-sonnet-4-5",
            "truncation": "auto",
            "max_output_tokens": 128,
            "tools": [{"type": "function", "name": "read", "description": "Read a file", "parameters": {"type": "object"}}],
            "input": [
                {"role": "user", "content": "retain the first turn"},
                {"type": "function_call", "call_id": "call_read", "name": "read", "arguments": "{\"path\":\"a\"}"},
                {"type": "function_call_output", "call_id": "call_read", "output": "retained tool result"},
                {"role": "user", "content": "continue with all history"}
            ]
        }))
        .expect("Responses client request decodes");
    let output = run(
        runtime,
        plugin,
        &services,
        OperationInput::Infer {
            provider: signed_in(),
            request,
        },
    )
    .await
    .expect("unsupported truncation is omitted and complete tool history reaches Anthropic");

    let requests = services.requests.lock();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].url,
        "https://api.anthropic.com/v1/messages?beta=true"
    );
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    let messages = body["messages"]
        .as_array()
        .expect("complete Anthropic history");
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["content"].as_array().unwrap().len(), 1);
    assert_eq!(messages[0]["content"][0]["type"], "text");
    assert_eq!(messages[0]["content"][0]["text"], "retain the first turn");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["content"].as_array().unwrap().len(), 1);
    let call = &messages[1]["content"][0];
    assert_eq!(call["type"], "tool_use");
    assert_eq!(call["id"], "call_read");
    assert_eq!(call["name"], "_read");
    assert_eq!(call["input"], json!({"path": "a"}));
    assert_eq!(messages[2]["role"], "user");
    assert_eq!(messages[2]["content"].as_array().unwrap().len(), 2);
    let result = &messages[2]["content"][0];
    assert_eq!(result["type"], "tool_result");
    assert_eq!(result["tool_use_id"], "call_read");
    assert_eq!(result["content"], "retained tool result");
    assert_eq!(messages[2]["content"][1]["type"], "text");
    assert_eq!(
        messages[2]["content"][1]["text"],
        "continue with all history"
    );

    let OperationOutput::Infer(response) = output else {
        panic!("expected parsed Infer output");
    };
    assert_eq!(response.id, "msg_1");
    let calls = response.tool_calls().collect::<Vec<_>>();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].id, "toolu_1");
    assert_eq!(calls[0].name, "read");
    assert_eq!(calls[0].arguments, "{\"path\":\"a\"}");
}

#[tokio::test(flavor = "current_thread")]
async fn always_on_summary_preserves_explicit_display_intent() {
    let (runtime, plugin) = load_plugin().await;
    for (summary, expected) in [
        (None, "updates"),
        (Some(ReasoningSummary::None), "omitted"),
        (Some(ReasoningSummary::Auto), "summarized"),
        (Some(ReasoningSummary::Concise), "summarized"),
        (Some(ReasoningSummary::Detailed), "summarized"),
    ] {
        let services = Arc::new(MockServices {
            routes: vec![(UPSTREAM, 200, "text/event-stream", SSE_TOOL_USE.into())],
            ..MockServices::default()
        });
        let mut request = anthropic_client_request(json!({
            "model": "claude-opus-5-5",
            "max_tokens": 1024,
            "messages": [{"role": "user", "content": "Read a."}]
        }));
        request.reasoning.summary = summary;
        let mut provider = signed_in();
        provider.model = Some("claude-opus-5-5".into());
        run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer { provider, request },
        )
        .await
        .expect("implicit always-on inference succeeds");
        let requests = services.requests.lock();
        let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["thinking"]["display"], expected);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn required_output_limit_prefers_explicit_then_discovered_then_fallback() {
    let (runtime, plugin) = load_plugin().await;
    // 发现数据里的原生 `max_tokens` 同时保留在扩展和通用规格中。
    let discovery = Arc::new(MockServices {
        routes: vec![(
            "https://api.anthropic.com/v1/models",
            200,
            "application/json",
            json!({
                "data": [{
                    "id": "claude-sonnet-4-5",
                    "display_name": "Claude Sonnet 4.5",
                    "max_input_tokens": 200_000,
                    "max_tokens": 32_000,
                    "capabilities": {
                        "thinking": {"supported": true, "types": {
                            "adaptive": {"supported": false},
                            "enabled": {"supported": true}}},
                        "effort": {"supported": false}
                    }
                }]
            })
            .to_string(),
        )],
        ..MockServices::default()
    });
    let OperationOutput::Discover(catalog) = run(
        runtime,
        plugin,
        &discovery,
        OperationInput::Discover {
            provider: signed_in(),
            request: DiscoverRequest { cursor: None },
        },
    )
    .await
    .expect("model discovery succeeds") else {
        panic!("expected Discover output");
    };
    let discovered = catalog
        .models
        .iter()
        .find(|model| model.id == "claude-sonnet-4-5")
        .expect("discovered model");
    assert_eq!(discovered.metadata["max_tokens"], 32_000);
    assert_eq!(discovered.metadata["limit"]["output"], 32_000);
    let discovered_extensions = discovered.metadata.clone();
    let invalid_extensions = BTreeMap::from([("max_tokens".into(), json!(0))]);

    for (explicit, requested_effort, extensions, expected_limit, expected_budget) in [
        // 显式上限优先于发现数据；已足够时原样发送。
        (
            Some(24_000),
            "high",
            Some(&discovered_extensions),
            24_000,
            16_384,
        ),
        (
            Some(32_000),
            "max",
            Some(&discovered_extensions),
            32_000,
            28_000,
        ),
        // 无显式上限：使用发现到的型号上限。
        (None, "high", Some(&discovered_extensions), 32_000, 16_384),
        // 自动补出的型号上限不被思考预算抬高，预算收缩到上限内。
        (
            None,
            "max",
            Some(&discovered_extensions),
            32_000,
            32_000 - 4_000,
        ),
        // 发现数据缺失或不可信：编码器必填回退 64,000。
        (None, "high", None, 64_000, 16_384),
        (None, "max", None, 64_000, 32_768),
        (None, "high", Some(&invalid_extensions), 64_000, 16_384),
    ] {
        let services = Arc::new(MockServices {
            routes: vec![(UPSTREAM, 200, "text/event-stream", SSE_TOOL_USE.into())],
            ..MockServices::default()
        });
        let mut body = json!({
            "model": "claude-sonnet-4-5",
            "thinking": {"type": "adaptive"},
            "output_config": {"effort": requested_effort},
            "messages": [{"role": "user", "content": "Read a."}]
        });
        if let Some(explicit) = explicit {
            body["max_tokens"] = json!(explicit);
        }
        let request = anthropic_client_request(body);
        let mut provider = signed_in();
        provider.model_metadata = extensions.map(|extensions| stravia_vendor_sdk::ModelMetadata {
            extensions: extensions.clone(),
            ..Default::default()
        });
        run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer { provider, request },
        )
        .await
        .expect("inference with the required output limit succeeds");

        let requests = services.requests.lock();
        assert_eq!(requests.len(), 1);
        let sent: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(
            sent["thinking"],
            json!({"type": "enabled", "budget_tokens": expected_budget})
        );
        assert_eq!(
            sent.get("max_tokens").and_then(Value::as_u64),
            Some(expected_limit)
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn declared_future_native_effort_survives_claude_code_normalization() {
    let (runtime, plugin) = load_plugin().await;
    for (declared, requested, expected, raw_capabilities) in [
        (
            Some(json!(["future-native"])),
            "future-native",
            Some("future-native"),
            true,
        ),
        (Some(json!([])), "high", None, true),
        (None, "high", Some("high"), true),
        (None, "future-native", None, true),
        (
            Some(json!(["future-native"])),
            "future-native",
            Some("future-native"),
            false,
        ),
    ] {
        let services = Arc::new(MockServices {
            routes: vec![(UPSTREAM, 200, "text/event-stream", SSE_TOOL_USE.into())],
            ..MockServices::default()
        });
        let mut request = anthropic_client_request(json!({
            "model": "synthetic-adaptive-effort-model",
            "max_tokens": 1024,
            "thinking": {"type": "adaptive"},
            "messages": [{"role": "user", "content": "Read a."}]
        }));
        request.reasoning.summary = Some(ReasoningSummary::Detailed);
        request.reasoning.target_control = Some(
            stravia_runtime_contract::thinking::TargetThinkingControl::Effort {
                value: requested.into(),
            },
        );
        let mut provider = signed_in();
        provider.model = Some("synthetic-adaptive-effort-model".into());
        // 标准声明供 Target 解析使用；原生能力快照供 Claude Code 的模式约束使用。
        provider.model_metadata = Some(stravia_vendor_sdk::ModelMetadata {
            extensions: BTreeMap::from([(
                "anthropic_capabilities".into(),
                json!({
                    "thinking": {
                        "supported": true,
                        "types": {
                            "adaptive": {"supported": true},
                            "enabled": {"supported": false}
                        }
                    },
                    "effort": {
                        "supported": true,
                        "high": {"supported": true}
                    }
                }),
            )]),
            ..Default::default()
        });
        if !raw_capabilities {
            provider
                .model_metadata
                .as_mut()
                .unwrap()
                .extensions
                .remove("anthropic_capabilities");
        }
        if let Some(declared) = declared {
            provider
                .model_metadata
                .as_mut()
                .unwrap()
                .extensions
                .insert("reasoning_efforts".into(), declared);
        }
        run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer { provider, request },
        )
        .await
        .expect("native effort inference succeeds");

        let requests = services.requests.lock();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].url,
            "https://api.anthropic.com/v1/messages?beta=true"
        );
        let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["thinking"]["display"], "summarized");
        assert!(body["thinking"].get("budget_tokens").is_none());
        assert_eq!(body["max_tokens"], 1024);
        assert_eq!(
            body["output_config"]["effort"].as_str(),
            expected,
            "{requested}"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn scoped_ids_survive_reload_without_forwarding_injected_request_ids() {
    let services = Arc::new(MockServices {
        routes: vec![(UPSTREAM, 200, "text/event-stream", SSE_TOOL_USE.into())],
        ..MockServices::default()
    });
    let source = " 空白\0\r\n会话😀 ";
    for _ in 0..2 {
        let runtime = &cached_runtime();
        let plugin = &load_component(runtime).await;
        let mut provider = signed_in();
        provider
            .operation_metadata
            .insert("transport_affinity".into(), source.into());
        provider
            .operation_metadata
            .insert("parent_transport_affinity".into(), source.into());
        provider.client_headers = vec![
            ("x-client-request-id".into(), "injected-request".into()),
            ("x-claude-code-session-id".into(), "injected-session".into()),
        ];
        let mut request = anthropic_client_request(json!({
            "model": "claude-sonnet-4-5", "max_tokens": 1024,
            "metadata": {"user_id": "{\"session_id\":\"injected-session\"}"},
            "messages": [{"role": "user", "content": "Read a."}]
        }));
        request.parameters.session.id = Some("injected-session".into());
        request.parameters.session.request_id = Some("injected-request".into());
        run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer { provider, request },
        )
        .await
        .expect("inference succeeds after reload");
    }
    let requests = services.requests.lock();
    assert_eq!(requests.len(), 2);
    for sent in requests.iter() {
        let header = |name: &str| wire_header(sent, name);
        assert_eq!(
            header("x-claude-code-session-id"),
            wire_header(&requests[0], "x-claude-code-session-id")
        );
        assert!(uuid::Uuid::parse_str(header("x-claude-code-session-id")).is_ok());
        assert_ne!(wire_header(sent, "x-client-request-id"), "injected-request");
        let body: Value = serde_json::from_slice(&sent.body).unwrap();
        let identity: Value =
            serde_json::from_str(body["metadata"]["user_id"].as_str().unwrap()).unwrap();
        assert_eq!(identity["session_id"], header("x-claude-code-session-id"));
        assert_eq!(identity["parent_session_id"], identity["session_id"]);
        let first_body: Value = serde_json::from_slice(&requests[0].body).unwrap();
        let first_identity: Value =
            serde_json::from_str(first_body["metadata"]["user_id"].as_str().unwrap()).unwrap();
        assert_eq!(identity["device_id"], first_identity["device_id"]);
        assert!(!identity["device_id"].as_str().unwrap().is_empty());
        assert_eq!(identity["account_uuid"], ACCOUNT_UUID);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn inference_defaults_follow_model_effort_and_beta_capabilities() {
    let (runtime, plugin) = load_plugin().await;
    for (model, effort, per_turn, tool_changes) in [
        ("claude-haiku-4-5", None, false, false),
        ("claude-haiku-5-5", Some("medium"), true, true),
        ("claude-sonnet-4-5", None, false, false),
        ("claude-sonnet-4-6", Some("high"), false, false),
        ("claude-sonnet-5", Some("high"), false, false),
        ("claude-sonnet-5-5", Some("medium"), true, true),
        ("claude-sonnet-5-6", Some("medium"), true, true),
        ("claude-opus-5-6", Some("medium"), true, true),
        ("claude-opus-4-5", Some("high"), false, false),
        ("claude-opus-4-7", Some("xhigh"), false, false),
        ("claude-opus-4-8", Some("high"), false, true),
        ("claude-opus-5-5", Some("medium"), true, true),
        ("claude-fable-5", Some("high"), false, true),
        ("claude-fable-5-1", Some("high"), true, true),
        ("claude-fable-5-2", Some("medium"), true, true),
        ("claude-fable-5-3", Some("high"), false, true),
        ("claude-mythos-5-1", Some("high"), false, true),
        ("claude-mythos-5-2", Some("medium"), true, true),
    ] {
        let services = Arc::new(MockServices {
            routes: vec![(
                UPSTREAM,
                200,
                "text/event-stream",
                SSE_TOOL_USE.replace("claude-sonnet-4-5", model),
            )],
            ..MockServices::default()
        });
        let mut provider = signed_in();
        provider.model = Some(model.into());
        let request = anthropic_client_request(json!({
            "model": model,
            "max_tokens": 128000,
            "tools": [{"name": "read", "input_schema": {"type": "object"}}],
            "messages": [{"role": "user", "content": "Read a."}]
        }));
        run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer { provider, request },
        )
        .await
        .expect("inference succeeds");

        let requests = services.requests.lock();
        let sent = &requests[0];
        let body: Value = serde_json::from_slice(&sent.body).unwrap();
        if matches!(model, "claude-sonnet-5-6" | "claude-opus-5-6") {
            let sample: Value =
                serde_json::from_str(include_str!("fixtures/claude-code-tools.json")).unwrap();
            assert_eq!(sample["beta"], wire_header(sent, "anthropic-beta"));
            assert_eq!(
                wire_header(sent, "user-agent"),
                "claude-cli/2.1.358 (external, cli)"
            );
            assert_eq!(
                body["thinking"],
                json!({"type":"adaptive","display":"updates"})
            );
        }
        assert_eq!(body["output_config"]["effort"].as_str(), effort, "{model}");
        if matches!(
            model,
            "claude-opus-4-8" | "claude-sonnet-5" | "claude-fable-5-2" | "claude-mythos-5-1"
        ) {
            assert_eq!(
                body["thinking"],
                json!({"type":"adaptive","display":"updates"}),
                "{model}"
            );
        }
        assert_eq!(
            body["context_management"],
            json!({"edits": [{"type": "clear_thinking_20251015", "keep": "all"}]}),
            "{model}"
        );
        let betas: Vec<_> = wire_header(sent, "anthropic-beta").split(',').collect();
        assert!(betas.contains(&"claude-code-20250219"), "{model}");
        assert_eq!(
            betas.contains(&"effort-2025-11-24"),
            effort.is_some(),
            "{model}"
        );
        assert_eq!(
            betas.contains(&"per-turn-control-2026-07-01"),
            per_turn,
            "{model}"
        );
        assert_eq!(
            betas.contains(&"mid-conversation-tool-changes-2026-07-01"),
            tool_changes,
            "{model}"
        );
        assert_eq!(
            betas.contains(&"mid-conversation-system-clear-at-2026-08-21"),
            tool_changes || model == "claude-sonnet-5",
            "{model}"
        );
        for absent in ["afk-mode-2026-01-31", "dangerous-tool-use-2026-09-03"] {
            assert!(!betas.contains(&absent), "{model}: {absent}");
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn explicit_inference_controls_override_cli_defaults() {
    let (runtime, plugin) = load_plugin().await;
    let clear_context = json!({"edits": [{
        "type": "clear_tool_uses_20250919", "trigger": {"type": "input_tokens", "value": 100000}
    }]});
    for (controls, effort, context) in [
        (
            json!({"output_config": {"effort": "high"}, "context_management": clear_context}),
            "high",
            clear_context.clone(),
        ),
        (
            json!({"thinking": {"type": "adaptive"}}),
            "high",
            json!({"edits": [{"type": "clear_thinking_20251015", "keep": "all"}]}),
        ),
    ] {
        let services = Arc::new(MockServices {
            routes: vec![(UPSTREAM, 200, "text/event-stream", SSE_TOOL_USE.into())],
            ..MockServices::default()
        });
        let mut provider = signed_in();
        provider.model = Some("claude-haiku-5-5".into());
        let mut body = json!({
            "model": "claude-haiku-5-5", "max_tokens": 128000,
            "tools": [{"name": "read", "input_schema": {"type": "object"}}],
            "messages": [{"role": "user", "content": "Read a."}]
        });
        body.as_object_mut()
            .unwrap()
            .extend(controls.as_object().unwrap().clone());
        run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer {
                provider,
                request: anthropic_client_request(body),
            },
        )
        .await
        .expect("inference succeeds");

        let requests = services.requests.lock();
        let sent: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(sent["output_config"]["effort"], effort, "{controls}");
        assert_eq!(sent["context_management"], context, "{controls}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn discovered_capabilities_can_disable_cli_defaults() {
    let (runtime, plugin) = load_plugin().await;
    let services = Arc::new(MockServices {
        routes: vec![(UPSTREAM, 200, "text/event-stream", SSE_TOOL_USE.into())],
        ..MockServices::default()
    });
    let mut provider = signed_in();
    provider.model = Some("claude-haiku-5-5".into());
    provider.model_metadata = Some(stravia_vendor_sdk::ModelMetadata {
        extensions: BTreeMap::from([(
            "anthropic_capabilities".into(),
            json!({
                "effort": {"supported": false},
                "context_management": {"supported": false},
                "per_turn_effort": {"supported": false},
                "mid_conv_system": {"supported": false},
                "mid_conv_tool_change": {"supported": true}
            }),
        )]),
        ..Default::default()
    });
    let request = anthropic_client_request(json!({
        "model": "claude-haiku-5-5", "max_tokens": 128000,
        "tools": [{"name": "read", "input_schema": {"type": "object"}}],
        "messages": [
            {"role": "user", "content": [{"type":"text", "text":"Read a.", "cache_control":{"type":"ephemeral"}}]},
            {"role":"system", "content":"hook", "clear_at":"next_user_message"}
        ]
    }));
    run(
        runtime,
        plugin,
        &services,
        OperationInput::Infer { provider, request },
    )
    .await
    .expect("inference succeeds");
    let requests = services.requests.lock();
    let sent = &requests[0];
    let body: Value = serde_json::from_slice(&sent.body).unwrap();
    assert_eq!(body["messages"][1]["role"], "user");
    assert!(
        body["messages"][1]
            .to_string()
            .contains("<system-reminder>hook</system-reminder>")
    );
    assert!(body["messages"][1].get("clear_at").is_none());
    assert!(body.get("output_config").is_none());
    assert!(body.get("context_management").is_none());
    let betas: Vec<_> = wire_header(sent, "anthropic-beta").split(',').collect();
    for absent in [
        "context-management-2025-06-27",
        "effort-2025-11-24",
        "per-turn-control-2026-07-01",
        "mid-conversation-tool-changes-2026-07-01",
        "mid-conversation-system-clear-at-2026-08-21",
    ] {
        assert!(!betas.contains(&absent), "{absent}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn inference_is_sent_in_claude_code_shape_and_tool_names_round_trip() {
    let (runtime, plugin) = load_plugin().await;
    let services = Arc::new(MockServices {
        script: Mutex::new(VecDeque::from([
            (
                200,
                "text/event-stream",
                SSE_TOOL_USE.replace("\"name\":\"_read\"", "\"name\":\"__read\""),
                None,
            ),
            (
                200,
                "application/json",
                message_reply("msg_2", json!([{"type":"text","text":"Done"}]), "end_turn"),
                None,
            ),
        ])),
        ..MockServices::default()
    });
    let mut raw_request = json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 1024,
        "system": "You are a helpful agent.",
        "tools": [
            {"name": "read", "description": "Read a file", "input_schema": {"type": "object"},
             "eager_input_streaming":true,"cache_control":{"type":"ephemeral","ttl":"5m"}},
            {"type":"web_search_20250305","name":"web_search","max_uses":8},
            {"name":"_read","input_schema":{"type":"object"}}
        ],
        "tool_choice":{"type":"tool","name":"_read"},
        "metadata":{"user_id":"{\"session_id\":\"client-session\",\"parent_session_id\":\"client-parent\"}"},
        "messages": [{"role": "user", "content": "Read a."}]
    });
    let request = anthropic_client_request(raw_request.clone());
    let mut provider = signed_in();
    provider
        .operation_metadata
        .insert("transport_affinity".into(), json!("host-session"));
    provider
        .operation_metadata
        .insert("parent_transport_affinity".into(), json!("host-parent"));
    provider
        .client_headers
        .push(("x-claude-code-session-id".into(), "client-session".into()));
    let output = run(
        runtime,
        plugin,
        &services,
        OperationInput::Infer {
            provider: provider.clone(),
            request,
        },
    )
    .await
    .expect("inference succeeds");

    {
        let requests = services.requests.lock();
        assert_eq!(requests.len(), 1);
        let sent = &requests[0];
        assert_eq!(sent.url, "https://api.anthropic.com/v1/messages?beta=true");
        assert_eq!(
            wire_header(sent, "accept-encoding"),
            "gzip, deflate, br, zstd"
        );
        let header = |name: &str| {
            sent.headers
                .get(name)
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
        };
        assert_eq!(header("authorization"), Some("Bearer sk-ant-oat01-test"));
        let body: Value = serde_json::from_slice(&sent.body).unwrap();
        assert_eq!(body["system"][2]["text"], "You are a helpful agent.");
        let tools = body["tools"].as_array().unwrap();
        let names: std::collections::BTreeSet<_> = tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            std::collections::BTreeSet::from(["_read", "__read", "web_search"])
        );
        let read = tools.iter().find(|tool| tool["name"] == "_read").unwrap();
        assert_eq!(read["eager_input_streaming"], true);
        assert!(read.get("cache_control").is_none());
        let web = tools
            .iter()
            .find(|tool| tool["name"] == "web_search")
            .unwrap();
        assert_eq!(web["type"], "web_search_20250305");
        assert!(web.get("cache_control").is_none());
        assert_eq!(body["tool_choice"]["name"], "__read");
        assert_eq!(body["thread"], json!({"type":"create"}));
        assert_eq!(body["diagnostics"], json!({"previous_message_id":null}));
        assert!(wire_header(sent, "anthropic-beta").contains("message-threads-2026-08-12"));
        assert_eq!(body["stream"], json!(true));
        let user_id: Value =
            serde_json::from_str(body["metadata"]["user_id"].as_str().unwrap()).unwrap();
        assert_eq!(user_id["account_uuid"], ACCOUNT_UUID);
        assert!(!user_id["device_id"].as_str().unwrap().is_empty());
        assert_ne!(user_id["session_id"], "client-session");
        assert_ne!(user_id["parent_session_id"], "client-parent");
        assert!(uuid::Uuid::parse_str(user_id["parent_session_id"].as_str().unwrap()).is_ok());
        assert_eq!(
            user_id["session_id"].as_str(),
            header("x-claude-code-session-id")
        );
    }

    let OperationOutput::Infer(response) = output else {
        panic!("expected Infer output");
    };
    let calls: Vec<&str> = response
        .items
        .iter()
        .flat_map(|item| item.tool_calls.iter().flatten())
        .map(|call| call.name.as_str())
        .collect();
    assert_eq!(calls, ["_read"]);
    {
        let deltas = services.deltas.lock();
        let starts: Vec<_> = deltas
            .iter()
            .filter_map(|delta| match delta {
                AiStreamDelta::ToolCallStart { id, name, .. } => Some((id.as_str(), name.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(starts, [("toolu_1", "_read")]);
    }

    raw_request["messages"] = json!([
        {"role":"user","content":"Read a."},
        {"role":"assistant","content":[
            {"type":"tool_use","id":"toolu_1","name":"_read","input":{"path":"a"}}
        ]},
        {"role":"user","content":[
            {"type":"tool_result","tool_use_id":"toolu_1","content":"file contents","is_error":false}
        ]}
    ]);
    run(
        runtime,
        plugin,
        &services,
        OperationInput::Infer {
            provider,
            request: anthropic_client_request(raw_request),
        },
    )
    .await
    .expect("tool result continues the thread");
    let requests = services.requests.lock();
    let continued: Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert_eq!(
        continued["thread"],
        json!({"type":"continue","previous_message_id":"msg_1"})
    );
    assert!(continued.get("tools").is_none());
    assert_eq!(continued["system"].as_array().unwrap().len(), 1);
    assert_eq!(continued["messages"].as_array().unwrap().len(), 1);
    let result = &continued["messages"][0]["content"][0];
    assert_eq!(result["tool_use_id"], "toolu_1");
    assert_eq!(result["content"], "file contents");
    assert_eq!(result["is_error"], false);
}

#[tokio::test(flavor = "current_thread")]
async fn failed_or_cancelled_tool_state_write_never_delivers_completed_tool() {
    let (runtime, plugin) = load_plugin().await;
    for cancelled in [false, true] {
        let services = Arc::new(MockServices {
            routes: vec![(
                UPSTREAM,
                200,
                "text/event-stream",
                SSE_TOOL_USE.replace("_read", "_Read"),
            )],
            ..Default::default()
        });
        services
            .state
            .fail_tool_handoff
            .store(!cancelled, Ordering::SeqCst);
        services
            .state
            .cancel_tool_handoff
            .store(cancelled, Ordering::SeqCst);
        let result = run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer {
                provider: signed_in(),
                request: history_request(&[json!({"role":"user","content":"Read a."})]),
            },
        )
        .await;
        assert!(result.is_err());
        assert_eq!(services.requests.lock().len(), 1);
        let deltas = services.deltas.lock();
        assert!(
            !deltas
                .iter()
                .any(|delta| matches!(delta, AiStreamDelta::ToolCallStart { .. }))
        );
        assert!(!deltas.iter().any(|delta| match delta {
            AiStreamDelta::ToolCallComplete { .. } => true,
            AiStreamDelta::ItemDone { item, .. } =>
                item.tool_calls.iter().flatten().next().is_some(),
            _ => false,
        }));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn retry_fork_and_reload_preserve_visible_prompt_and_tool_lineage() {
    let runtime = &cached_runtime();
    let plugin = &load_component(runtime).await;
    let services = Arc::new(MockServices {
        script: Mutex::new(VecDeque::from([
            (
                503,
                "application/json",
                json!({"type":"error","error":{"type":"overloaded_error","message":"retry"}})
                    .to_string(),
                None,
            ),
            (
                200,
                "text/event-stream",
                SSE_TOOL_USE.replace("_read", "_Read"),
                Some("req_parent_1".into()),
            ),
        ])),
        routes: vec![(
            UPSTREAM,
            200,
            "text/event-stream",
            SSE_TOOL_USE.replace("_read", "_Read"),
        )],
        ..Default::default()
    });
    services.state.conflicts.store(2, Ordering::SeqCst);
    let mut provider = signed_in();
    provider
        .operation_metadata
        .insert("transport_affinity".into(), json!("parent"));
    let request = history_request(&[json!({"role":"user","content":"Read a."})]);
    assert!(
        run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer {
                provider: provider.clone(),
                request: request.clone()
            }
        )
        .await
        .is_err()
    );
    run(
        runtime,
        plugin,
        &services,
        OperationInput::Infer {
            provider: provider.clone(),
            request,
        },
    )
    .await
    .expect("retry succeeds");
    let (retry_prompt, parent_session, device) = {
        let sent = services.requests.lock();
        assert_eq!(
            wire_header(&sent[0], "x-claude-code-prompt-id"),
            wire_header(&sent[1], "x-claude-code-prompt-id")
        );
        let body: Value = serde_json::from_slice(&sent[1].body).unwrap();
        assert_eq!(body["thread"], json!({"type":"create"}));
        let identity: Value =
            serde_json::from_str(body["metadata"]["user_id"].as_str().unwrap()).unwrap();
        (
            wire_header(&sent[1], "x-claude-code-prompt-id").to_owned(),
            wire_header(&sent[1], "x-claude-code-session-id").to_owned(),
            identity["device_id"].clone(),
        )
    };
    // The host forks the checkpoint into a distinct conversation cell namespace.
    let checkpoint_cells = services.state.cells.lock().clone();
    let fork = Arc::new(MockServices {
        state: Arc::new(StateStore {
            cells: Mutex::new(checkpoint_cells.clone()),
            ..Default::default()
        }),
        routes: vec![(
            UPSTREAM,
            200,
            "text/event-stream",
            SSE_TOOL_USE.replace("_read", "_Read"),
        )],
        ..Default::default()
    });
    provider
        .operation_metadata
        .insert("dialogue_prompt_index".into(), json!(2));
    provider
        .operation_metadata
        .insert("user_turn_index".into(), json!(2));
    let next = history_request(&[json!({"role":"user","content":"What next?"})]);
    let reloaded_runtime = cached_runtime();
    let reloaded_plugin = load_component(&reloaded_runtime).await;
    run(
        &reloaded_runtime,
        &reloaded_plugin,
        &services,
        OperationInput::Infer {
            provider: provider.clone(),
            request: next.clone(),
        },
    )
    .await
    .expect("parent resumes after reload");
    provider
        .operation_metadata
        .insert("transport_affinity".into(), json!("child"));
    provider
        .operation_metadata
        .insert("parent_transport_affinity".into(), json!("parent"));
    run(
        &reloaded_runtime,
        &reloaded_plugin,
        &fork,
        OperationInput::Infer {
            provider,
            request: next,
        },
    )
    .await
    .expect("fork continues from checkpoint");
    {
        let parent_requests = services.requests.lock();
        let child_requests = fork.requests.lock();
        let parent = &parent_requests[2];
        let child = &child_requests[0];
        assert_eq!(
            wire_header(parent, "x-claude-code-session-id"),
            parent_session
        );
        assert_ne!(
            wire_header(child, "x-claude-code-session-id"),
            parent_session
        );
        assert_ne!(wire_header(parent, "x-claude-code-prompt-id"), retry_prompt);
        assert_ne!(
            wire_header(parent, "x-claude-code-prompt-id"),
            wire_header(child, "x-claude-code-prompt-id")
        );
        for sent in [parent, child] {
            let history: Value =
                serde_json::from_str(wire_header(sent, "x-claude-code-sandy-plover")).unwrap();
            assert!(
                history
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|tool| tool["name"] == "Read")
            );
            let body: Value = serde_json::from_slice(&sent.body).unwrap();
            let identity: Value =
                serde_json::from_str(body["metadata"]["user_id"].as_str().unwrap()).unwrap();
            assert_eq!(identity["device_id"], device);
        }
        let child_body: Value = serde_json::from_slice(&child.body).unwrap();
        assert_eq!(child_body["thread"], json!({"type":"create"}));
        assert_eq!(child_body["diagnostics"]["previous_message_id"], "msg_1");
        let child_billing = child_body["system"][0]["text"].as_str().unwrap();
        assert!(
            child_billing.contains("cc_prev_req=req_parent_1;"),
            "{child_billing}"
        );
    }

    // Pure conversation fork via `forked_from_thread_transport_affinity` omits
    // `metadata.user_id.parent_session_id` while still inheriting parent checkpoint
    // `cc_prev_req` and `diagnostics.previous_message_id`.
    let pure_fork = Arc::new(MockServices {
        state: Arc::new(StateStore {
            cells: Mutex::new(checkpoint_cells),
            ..Default::default()
        }),
        routes: vec![(
            UPSTREAM,
            200,
            "text/event-stream",
            SSE_TOOL_USE.replace("_read", "_Read"),
        )],
        ..Default::default()
    });
    let mut pure_fork_provider = signed_in();
    pure_fork_provider
        .operation_metadata
        .insert("transport_affinity".into(), json!("branch-child"));
    pure_fork_provider.operation_metadata.insert(
        "forked_from_thread_transport_affinity".into(),
        json!("parent"),
    );
    pure_fork_provider
        .operation_metadata
        .insert("dialogue_prompt_index".into(), json!(2));
    pure_fork_provider
        .operation_metadata
        .insert("user_turn_index".into(), json!(2));
    run(
        &reloaded_runtime,
        &reloaded_plugin,
        &pure_fork,
        OperationInput::Infer {
            provider: pure_fork_provider,
            request: history_request(&[json!({"role":"user","content":"Pure branch?"})]),
        },
    )
    .await
    .expect("pure branch fork continues from checkpoint");
    let pure_req = &pure_fork.requests.lock()[0];
    let pure_body: Value = serde_json::from_slice(&pure_req.body).unwrap();
    let pure_uid: Value =
        serde_json::from_str(pure_body["metadata"]["user_id"].as_str().unwrap()).unwrap();
    assert!(pure_uid.get("parent_session_id").is_none());
    assert_eq!(pure_body["thread"], json!({"type":"create"}));
    assert_eq!(pure_body["diagnostics"]["previous_message_id"], "msg_1");
    let pure_billing = pure_body["system"][0]["text"].as_str().unwrap();
    assert!(
        pure_billing.contains("cc_prev_req=req_parent_1;"),
        "{pure_billing}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn signed_thinking_fork_and_parent_continue_from_their_own_replies() {
    let (runtime, plugin) = load_plugin().await;
    let parent = Arc::new(MockServices::default());
    let child = Arc::new(MockServices::default());
    let mut parent_history = Vec::new();
    let mut child_history = Vec::new();
    for (branch, prompt, previous, reply) in [
        ("parent", "first", None, "msg_first"),
        ("parent", "second", Some("msg_first"), "msg_second"),
        ("child", "fork", Some("msg_second"), "msg_fork"),
        ("parent", "parent only", Some("msg_second"), "msg_parent"),
        ("child", "child only", Some("msg_fork"), "msg_child"),
    ] {
        let (services, history) = if branch == "parent" {
            (&parent, &mut parent_history)
        } else {
            if child_history.is_empty() {
                child_history.clone_from(&parent_history);
                child
                    .state
                    .cells
                    .lock()
                    .clone_from(&parent.state.cells.lock());
            }
            (&child, &mut child_history)
        };
        history.push(json!({"role":"user","content":prompt}));
        let content = json!([
            {"type":"thinking","thinking":format!("reason {reply}"),"signature":format!("sig_{reply}")},
            {"type":"redacted_thinking","data":format!("opaque_{reply}")},
            {"type":"text","text":format!("answer {reply}")}
        ]);
        services.script.lock().push_back((
            200,
            "application/json",
            message_reply(reply, content.clone(), "end_turn")
                .replace("claude-sonnet-4-5", "claude-opus-5-5"),
            None,
        ));
        let mut provider = signed_in();
        provider.model = Some("claude-opus-5-5".into());
        let meta = &mut provider.operation_metadata;
        meta.insert("transport_affinity".into(), json!(branch));
        if branch == "child" {
            meta.insert(
                "forked_from_thread_transport_affinity".into(),
                json!("parent"),
            );
        }
        for key in ["dialogue_prompt_index", "user_turn_index"] {
            meta.insert(key.into(), json!(history.len().div_ceil(2)));
        }
        let request = anthropic_client_request(json!({
            "model":"claude-opus-5-5", "max_tokens":4096,
            "thinking":{"type":"adaptive"}, "output_config":{"effort":"high"}, "messages":history
        }));
        let OperationOutput::Infer(output) = run(
            runtime,
            plugin,
            services,
            OperationInput::Infer { provider, request },
        )
        .await
        .expect("signed turn") else {
            panic!("expected inference");
        };
        assert_eq!(output.id, reply);
        let sent = services.requests.lock();
        let body: Value = serde_json::from_slice(&sent.last().unwrap().body).unwrap();
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["output_config"]["effort"], "high");
        assert_eq!(body["diagnostics"]["previous_message_id"], json!(previous));
        if prompt == "fork" {
            assert_eq!(body["thread"], json!({"type":"create"}));
            assert_eq!(
                body["messages"][1]["content"][0]["signature"],
                "sig_msg_first"
            );
            assert_eq!(
                body["messages"][1]["content"][1]["data"],
                "opaque_msg_first"
            );
            assert_eq!(
                body["messages"][3]["content"][1]["data"],
                "opaque_msg_second"
            );
            assert_eq!(
                body["messages"][3]["content"][0]["signature"],
                "sig_msg_second"
            );
        } else if let Some(id) = previous {
            assert_eq!(
                body["thread"],
                json!({"type":"continue","previous_message_id":id})
            );
            assert_eq!(body["messages"].as_array().unwrap().len(), 1);
        }
        history.push(json!({"role":"assistant","content":content}));
    }
}

fn message_reply(id: &str, content: Value, stop_reason: &str) -> String {
    json!({
        "id":id, "type":"message", "role":"assistant",
        "model":"claude-sonnet-4-5", "content":content,
        "stop_reason":stop_reason, "stop_sequence":null,
        "usage":{"input_tokens":10,"output_tokens":5}
    })
    .to_string()
}

fn wire_header<'a>(request: &'a HttpRequest, name: &str) -> &'a str {
    std::str::from_utf8(
        request
            .headers
            .get(name)
            .unwrap_or_else(|| panic!("missing header {name}")),
    )
    .expect("header is UTF-8")
}

fn history_request(messages: &[Value]) -> AiRequest {
    anthropic_client_request(json!({
        "model":"claude-sonnet-4-5", "max_tokens":1024,
        "system":"Read only the requested file.",
        "tools":[{"name":"Read","description":"Read a local file",
            "input_schema":{"type":"object","properties":{"path":{"type":"string"}}}}],
        "messages":messages
    }))
}

#[tokio::test(flavor = "current_thread")]
async fn provider_device_id_is_independent_of_oauth_account_and_target() {
    let (runtime, plugin) = load_plugin().await;
    let services = Arc::new(MockServices {
        routes: vec![(UPSTREAM, 200, "text/event-stream", SSE_TOOL_USE.into())],
        ..Default::default()
    });
    let first = "00000000-0000-4000-8000-000000000001";
    let second = "00000000-0000-4000-8000-000000000002";
    let other_account = "00000000-0000-4000-8000-0000000000bb";
    let request = history_request(&[json!({"role":"user","content":"Read a."})]);
    for (index, (installation, account)) in [
        (first, Some(ACCOUNT_UUID)),
        (second, Some(ACCOUNT_UUID)),
        (first, Some(other_account)),
        (first, None),
    ]
    .into_iter()
    .enumerate()
    {
        let mut credentials = BTreeMap::from([(
            "access_token".into(),
            json!(format!("sk-ant-oat01-test-{index}")),
        )]);
        if let Some(account) = account {
            credentials.insert("account_uuid".into(), json!(account));
        }
        let mut provider = provider(credentials);
        provider
            .operation_metadata
            .insert("client_installation_id".into(), json!(installation));
        provider.operation_metadata.insert(
            "transport_affinity".into(),
            json!(format!("target-{index}")),
        );
        run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer {
                provider,
                request: request.clone(),
            },
        )
        .await
        .expect("inference succeeds");
    }
    let requests = services.requests.lock();
    let identities: Vec<Value> = requests
        .iter()
        .map(|sent| {
            let body: Value = serde_json::from_slice(&sent.body).unwrap();
            serde_json::from_str(body["metadata"]["user_id"].as_str().unwrap()).unwrap()
        })
        .collect();
    assert_eq!(identities[0]["account_uuid"], ACCOUNT_UUID);
    assert_eq!(identities[1]["account_uuid"], ACCOUNT_UUID);
    assert_eq!(identities[2]["account_uuid"], other_account);
    assert_eq!(identities[3]["account_uuid"], "");
    assert_ne!(identities[0]["device_id"], identities[1]["device_id"]);
    assert_eq!(identities[0]["device_id"], identities[2]["device_id"]);
    assert_eq!(identities[0]["device_id"], identities[3]["device_id"]);
    assert!(identities.iter().all(|identity| {
        let id = identity["device_id"].as_str().unwrap();
        id.len() == 64
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }));
}

#[tokio::test(flavor = "current_thread")]
async fn typed_server_tool_history_is_projected_without_mutation() {
    use stravia_runtime_contract::protocol::ir::{AiItem, ContentBlock, MessageContent, Role};

    let (runtime, plugin) = load_plugin().await;
    let services = Arc::new(MockServices {
        routes: vec![(
            UPSTREAM,
            200,
            "application/json",
            message_reply(
                "msg_history",
                json!([{"type":"text","text":"READY"}]),
                "end_turn",
            ),
        )],
        ..Default::default()
    });
    let mut request = history_request(&[
        json!({"role":"user","content":"Search first."}),
        json!({"role":"user","content":"Continue."}),
    ]);
    request.items.insert(
        1,
        AiItem {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![ContentBlock::ServerToolUse {
                id: "srv_fixture".into(),
                name: "web_search".into(),
                input: json!({"query":"fixture"}),
                server_type: Some("server_tool_use".into()),
                cache_control: None,
            }]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        },
    );
    let provider = signed_in();
    run(
        runtime,
        plugin,
        &services,
        OperationInput::Infer { provider, request },
    )
    .await
    .expect("typed server tool history is accepted");
    let requests = services.requests.lock();
    let sent = &requests[0];
    let history: Value =
        serde_json::from_str(wire_header(sent, "x-claude-code-sandy-plover")).unwrap();
    assert_eq!(history, json!([{"name":"web_search"}]));
    let body: Value = serde_json::from_slice(&sent.body).unwrap();
    assert_eq!(
        body["messages"][1]["content"][0],
        json!({
            "type":"server_tool_use", "id":"srv_fixture", "name":"web_search", "input":{"query":"fixture"}
        })
    );
}

#[tokio::test(flavor = "current_thread")]
async fn unrelated_upstream_failures_are_not_reclassified_as_continuation_loss() {
    let (runtime, plugin) = load_plugin().await;
    for status in [400, 401, 429, 503] {
        let services = Arc::new(MockServices {
            routes: vec![(UPSTREAM, status, "application/json",
                json!({"type":"error","error":{"type":"invalid_request_error","message":"unrelated failure"}}).to_string())],
            ..Default::default()
        });
        let result = run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer {
                provider: signed_in(),
                request: history_request(&[json!({"role":"user","content":"Hi"})]),
            },
        )
        .await;
        match result {
            Err(RuntimeError::Plugin { kind, .. }) => assert!(
                !matches!(
                    kind,
                    ErrorKind::ContinuationNotFound | ErrorKind::ContinuationUnavailable
                ),
                "{status}: unrelated failure was reclassified as continuation loss"
            ),
            other => panic!("{status}: expected a plugin failure, got {other:?}"),
        }
        assert_eq!(services.requests.lock().len(), 1);
        // 普通失败只声明一次开始、发送一次，不产生第二次请求。
        assert_eq!(*services.wire_log.lock(), ["start", "request"]);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn authorization_code_exchange_fills_identity_from_bootstrap() {
    let (runtime, plugin) = load_plugin().await;
    let services = Arc::new(MockServices {
        routes: vec![
            (
                "https://platform.claude.com/v1/oauth/token",
                200,
                "application/json",
                json!({
                    "access_token": "sk-ant-oat01-new",
                    "refresh_token": "sk-ant-ort01-new",
                    "expires_in": 28800,
                    "scope": "user:inference user:profile"
                })
                .to_string(),
            ),
            (
                "https://api.anthropic.com/api/claude_cli/bootstrap",
                200,
                "application/json",
                json!({"oauth_account": {
                    "account_uuid": ACCOUNT_UUID,
                    "account_email": "user@example.com",
                    "organization_uuid": "org-1",
                    "organization_name": "Org"
                }})
                .to_string(),
            ),
        ],
        ..MockServices::default()
    });
    let auth = |step| OperationInput::Auth {
        provider: provider(BTreeMap::new()),
        request: AuthRequest { step },
    };
    let started = run(
        runtime,
        plugin,
        &services,
        auth(AuthStep::Start {
            redirect_uri: "http://localhost:54545/callback".into(),
            state: "hostproposedstate".into(),
        }),
    )
    .await
    .expect("auth starts");
    let OperationOutput::Auth(AuthResponse::Authorization {
        url,
        state: Some(state),
        ..
    }) = started
    else {
        panic!("expected authorization URL with a plugin-owned state");
    };
    assert!(url.starts_with("https://claude.com/cai/oauth/authorize?client_id="));
    // claude.com / claude.ai 拒绝宿主默认 state 形态；插件必须改用 omp 同款 32 位小写 hex。
    assert_eq!(state.len(), 32);
    assert!(
        state
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    );
    assert!(url.contains(&format!("&state={state}&")));

    let rejected = run(
        runtime,
        plugin,
        &services,
        auth(AuthStep::Exchange {
            callback_url: "http://localhost:54545/callback?code=c&state=other".into(),
        }),
    )
    .await;
    assert!(
        rejected.is_err(),
        "state mismatch must not exchange the code"
    );
    assert!(services.requests.lock().is_empty());

    let exchanged = run(
        runtime,
        plugin,
        &services,
        auth(AuthStep::Exchange {
            callback_url: format!("http://localhost:54545/callback?code=c&state={state}"),
        }),
    )
    .await
    .expect("code exchanges");
    let OperationOutput::Auth(AuthResponse::Credentials {
        values,
        expires_at_unix_ms,
    }) = exchanged
    else {
        panic!("expected credentials");
    };
    assert!(expires_at_unix_ms.is_some());
    assert_eq!(values["access_token"], "sk-ant-oat01-new");
    assert_eq!(values["refresh_token"], "sk-ant-ort01-new");
    assert_eq!(values["account_uuid"], ACCOUNT_UUID);
    assert_eq!(values["email"], "user@example.com");
    assert_eq!(values["organization_uuid"], "org-1");
    assert!(!values.contains_key("device_id"));

    let requests = services.requests.lock();
    let token: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(token["grant_type"], "authorization_code");
    assert_eq!(token["code"], "c");
    assert_eq!(token["state"], state.as_str());
    assert_eq!(token["redirect_uri"], "http://localhost:54545/callback");
    assert_eq!(
        requests[1].url,
        "https://api.anthropic.com/api/claude_cli/bootstrap?entrypoint=cli&model=claude-opus-5-6"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn explicit_off_downgrade_holds_for_always_on_and_between_tools_models() {
    let (runtime, plugin) = load_plugin().await;

    // Always-on Opus 5.5 + Effort("none") + summary=None -> omit thinking, effort=low, no clear_thinking.
    let services = Arc::new(MockServices {
        routes: vec![(UPSTREAM, 200, "text/event-stream", SSE_TOOL_USE.into())],
        ..MockServices::default()
    });
    let mut request = anthropic_client_request(json!({
        "model": "claude-opus-5-5",
        "max_tokens": 1024,
        "messages": [{"role": "user", "content": "Hi"}]
    }));
    request.reasoning.target_control = Some(
        stravia_runtime_contract::thinking::TargetThinkingControl::Effort {
            value: "none".into(),
        },
    );
    request.reasoning.summary = Some(ReasoningSummary::None);
    let mut provider = signed_in();
    provider.model = Some("claude-opus-5-5".into());
    run(
        runtime,
        plugin,
        &services,
        OperationInput::Infer { provider, request },
    )
    .await
    .expect("always-on off downgrade succeeds");
    let body: Value = serde_json::from_slice(&services.requests.lock()[0].body).unwrap();
    assert!(
        body.get("thinking").is_none(),
        "always-on off must keep thinking omitted: {body}"
    );
    assert_eq!(body["output_config"]["effort"], "low");
    assert!(
        body.get("context_management").is_none(),
        "always-on off must drop clear_thinking_20251015: {body}"
    );

    // Sonnet 5.5 + Effort("none") + summary=Detailed -> between_tools without display, no clear_thinking.
    let services = Arc::new(MockServices {
        routes: vec![(UPSTREAM, 200, "text/event-stream", SSE_TOOL_USE.into())],
        ..MockServices::default()
    });
    let mut request = anthropic_client_request(json!({
        "model": "claude-sonnet-5-5",
        "max_tokens": 1024,
        "messages": [{"role": "user", "content": "Hi"}]
    }));
    request.reasoning.target_control = Some(
        stravia_runtime_contract::thinking::TargetThinkingControl::Effort {
            value: "none".into(),
        },
    );
    request.reasoning.summary = Some(ReasoningSummary::Detailed);
    let mut provider = signed_in();
    provider.model = Some("claude-sonnet-5-5".into());
    run(
        runtime,
        plugin,
        &services,
        OperationInput::Infer { provider, request },
    )
    .await
    .expect("between_tools off downgrade succeeds");
    let body: Value = serde_json::from_slice(&services.requests.lock()[0].body).unwrap();
    assert_eq!(body["thinking"], json!({"type": "between_tools"}));
    assert!(
        body.get("context_management").is_none(),
        "between_tools off must drop clear_thinking_20251015: {body}"
    );
}
