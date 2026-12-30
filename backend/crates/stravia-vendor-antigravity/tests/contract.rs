//! 真实 Component + loopback HTTP；不登录 Google，也不访问生产服务。
//! `task build:vendors:all` 后运行本文件的 ignored 测试。
use async_trait::async_trait;
use axum::{
    Router,
    body::Bytes,
    extract::{OriginalUri, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use base64::Engine;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{
    Arc, LazyLock, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use stravia_protocol_codec::transform::ProtocolTransform;
use stravia_runtime_contract::protocol::{
    ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
    ir::{AiErrorKind, AiStreamDelta},
};
use stravia_runtime_contract::{CancellationToken, Deadline};
use stravia_vendor_runtime::host::{HostStateCell, StateError, StateScope, StateSnapshot};
use stravia_vendor_runtime::{
    HostFailure, HostHttpResponse, LoadedPlugin, OperationScope, VendorRuntime,
};
use stravia_vendor_sdk::tool_feedback::{self, Feedback};
use stravia_vendor_sdk::{
    AllowanceBilling, AllowanceBillingKind, AllowanceBillingPeriod, AllowanceBillingPrice,
    AllowanceRequest, AuthRequest, AuthResponse, AuthStep, DiscoverRequest, ErrorKind,
    MediaImageAspectRatio, MediaImageRequest, MediaImageResolution, MediaReference, OperationInput,
    OperationOutput, ProviderSnapshot,
};
use stravia_vendor_test_support::{PrivateState, Scenario, host};

static OAUTH: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("fixtures/antigravity-oauth.json")).unwrap()
});
static ACP: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("fixtures/antigravity-inference.json")).unwrap()
});

// 在 loopback 客户端重排字段前校验 WIT 传出的头序、槽位与传输选择。
fn assert_consumer_wire(
    url: &url::Url,
    request: &stravia_vendor_sdk::net::Request,
    options: &stravia_vendor_sdk::net::Options,
) {
    let oauth = &*OAUTH;
    let path = url.path();
    let identity = path == "/token" || path == "/oauth2/v2/userinfo";
    if !identity && !path.starts_with("/v1internal") && !path.starts_with("/v1alpha:") {
        return;
    }
    assert!(
        options
            .iter()
            .any(|pair| pair == ("shape", "plugin:antigravity"))
    );
    assert!(options.iter().any(|pair| pair == ("http.version", "http1")));
    let template = if identity { oauth } else { &*ACP };
    let mut actual = request.headers.iter();
    for header in template["h1"]["headers"].as_array().unwrap() {
        let name = header["name"].as_str().unwrap();
        if request.method == "GET" && matches!(name, "Content-Length" | "Content-Type") {
            if identity && name == "Content-Length" {
                assert_eq!(actual.next().unwrap().name, "Authorization");
            }
            continue;
        }
        let field = actual.next().unwrap();
        assert_eq!(field.name, name, "{path}");
        let expected = header["value"].as_str().unwrap();
        if name == "User-Agent" && path == "/v1internal:loadCodeAssist" {
            // 登录、额度两处均读取项目；具体阶段在流程断言中校验。
            continue;
        }
        let expected = match (name, path) {
            (
                "User-Agent",
                "/v1internal:fetchAvailableModels" | "/v1internal:retrieveUserQuotaSummary",
            ) => oauth["body_pattern"]["inventory_user_agent"]
                .as_str()
                .unwrap(),
            ("User-Agent", "/v1internal:onboardUser") => {
                oauth["body_pattern"]["login_user_agent"].as_str().unwrap()
            }
            ("User-Agent", path) if path.starts_with("/v1internal/operations/") => {
                oauth["body_pattern"]["login_user_agent"].as_str().unwrap()
            }
            _ => expected,
        };
        if expected != "<redacted>" {
            assert_eq!(field.bytes, expected.as_bytes(), "{path}: {name}");
        }
    }
    assert!(actual.next().is_none(), "unexpected header for {path}");
}

fn failure(error: reqwest::Error) -> HostFailure {
    HostFailure::new(ErrorKind::upstream_unknown(), error.to_string())
}
struct HttpResponse {
    client: reqwest::Client,
    request: Mutex<Option<reqwest::Request>>,
    response: tokio::sync::OnceCell<tokio::sync::Mutex<reqwest::Response>>,
}
impl HttpResponse {
    async fn response(&self) -> Result<&tokio::sync::Mutex<reqwest::Response>, HostFailure> {
        self.response
            .get_or_try_init(|| async {
                let request = self.request.lock().take().expect("one HTTP request");
                Ok(tokio::sync::Mutex::new(
                    self.client.execute(request).await.map_err(failure)?,
                ))
            })
            .await
    }
}
#[async_trait]
impl HostHttpResponse for HttpResponse {
    async fn status(&self) -> Result<u16, HostFailure> {
        Ok(self.response().await?.lock().await.status().as_u16())
    }
    async fn headers(&self) -> Result<Vec<stravia_vendor_sdk::net::Field>, HostFailure> {
        Ok(self
            .response()
            .await?
            .lock()
            .await
            .headers()
            .iter()
            .map(|(key, value)| stravia_vendor_sdk::net::Field {
                name: key.to_string(),
                bytes: value.as_bytes().to_vec(),
            })
            .collect())
    }
    async fn read_body(&self) -> Result<Option<Vec<u8>>, HostFailure> {
        Ok(self
            .response()
            .await?
            .lock()
            .await
            .chunk()
            .await
            .map_err(failure)?
            .map(|bytes| bytes.to_vec()))
    }
}
#[derive(Default)]
struct Fixture {
    received: Mutex<Vec<(String, HeaderMap, Vec<u8>)>>,
    truncated: AtomicBool,
    error_stream: AtomicBool,
    require_call_signature: AtomicBool,
    userinfo_error: Mutex<Option<StatusCode>>,
    consumer_scope: Mutex<Option<String>>,
    image_refusal: Mutex<Option<Value>>,
    search_response: Mutex<Option<(StatusCode, Value)>>,
}
async fn upstream(
    State(fixture): State<Arc<Fixture>>,
    OriginalUri(uri): OriginalUri,
    method: axum::http::Method,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    let cli_client = headers
        .get("user-agent")
        .is_some_and(|value| value.as_bytes().starts_with(b"antigravity/cli/"));
    fixture
        .received
        .lock()
        .push((uri.to_string(), headers, body.to_vec()));
    let payload = match uri.path() {
        "/grounding-api-redirect/ok-A_B==" => {
            return axum::response::Redirect::to("https://example.com/article?q=a%2Bb#section")
                .into_response();
        }
        "/grounding-api-redirect/expired" => return StatusCode::GONE.into_response(),
        "/oauth2/v2/userinfo" => {
            assert_eq!(method, axum::http::Method::GET);
            let error = fixture.userinfo_error.lock().take();
            assert_eq!(
                fixture.received.lock().last().unwrap().1["authorization"],
                if error.is_some() {
                    "Bearer test-profile"
                } else {
                    "Bearer test-profile-renewed"
                }
            );
            if let Some(status) = error {
                return status.into_response();
            }
            json!({"id":"user-test","email":"test@example.invalid","name":"Mock User"})
        }
        "/token" => {
            let fields: BTreeMap<_, _> = url::form_urlencoded::parse(&body).into_owned().collect();
            let pattern = &OAUTH["body_pattern"];
            if fields["grant_type"] == "refresh_token" {
                if fields["scope"] == pattern["profile_scope"] {
                    match fields["refresh_token"].as_str() {
                        "test-refresh" => {
                            json!({"access_token":"test-profile","refresh_token":"test-rotated","expires_in":3600})
                        }
                        "test-rotated" => {
                            json!({"access_token":"test-profile-renewed","expires_in":3600})
                        }
                        _ => panic!("unexpected profile refresh grant"),
                    }
                } else {
                    assert_eq!(pattern["consumer_scope"], fields["scope"]);
                    assert_eq!(fields["refresh_token"], "test-rotated");
                    let mut token =
                        json!({"access_token":"refreshed-test-token","expires_in":3600});
                    if let Some(scope) = fixture.consumer_scope.lock().take() {
                        token["scope"] = json!(scope);
                    }
                    token
                }
            } else {
                assert_eq!(pattern["exchange_scope"], fields["scope"]);
                if fields
                    .get("code")
                    .is_none_or(|value| value != "test-authorization-code")
                {
                    return (
                        StatusCode::BAD_REQUEST,
                        axum::Json(json!({"error":"invalid_grant"})),
                    )
                        .into_response();
                }
                json!({"access_token":"test-token","refresh_token":"test-refresh","expires_in":3600,"token_type":"Bearer"})
            }
        }
        "/v1internal:loadCodeAssist" => {
            // currentTier 只是产品名；订阅在 paidTier（与 live 响应一致）。
            json!({
                "allowedTiers":[{"id":"account-default","isDefault":true}],
                "paidTier":{"id":"g1-pro-tier","name":"Google AI Pro"}
            })
        }
        "/v1internal:onboardUser" => json!({"name":"operations/account-onboarding","done":false}),
        "/v1internal/operations/account-onboarding" => {
            assert_eq!(method, axum::http::Method::GET);
            json!({"name":"operations/account-onboarding","done":true,"response":{
                "@type":"type.googleapis.com/google.internal.cloud.code.v1internal.OnboardUserResponse",
                "cloudaicompanionProject":"test-project"
            }})
        }
        "/v1internal:fetchAvailableModels" => {
            let mut catalog = json!({
                "defaultAgentModelId": "gemini-3.8-flash-high",
                "agentModelSorts":[{"groups":[{"modelIds":[
                    "account-model", "gemini-pro-agent", "gemini-3.1-pro-low",
                    "gemini-3.8-flash-high", "gemini-3.8-flash-medium", "gemini-3.8-flash-low",
                    "gemini-4-hydrogen-high", "gemini-4-hydrogen-xhigh", "gemini-4-hydrogen-medium", "gemini-4-hydrogen-low",
                    "claude-sonnet-5-5-high", "claude-sonnet-5-5-medium",
                    "gemini-pro-orchestrator", "gemini-pro-orchestrator-neon", "gemini-pro-coordinator", "gemini-flash-worker-agy", "plan-exec-model"
                ]}]}],
                "deprecatedModelIds": {"gemini-3.1-pro-high": {"newModelId": "gemini-pro-agent"}},
                "imageGenerationModelIds": ["gemini-3.1-flash-image", "account-image"],
                "webSearchModelIds": ["search-first", "search-consumer", "search-vertex-number", "search-vertex-string"],
                "models":{
                "search-first":{"displayName":"First search"},
                "search-consumer":{"displayName":"Consumer search","apiProvider":1},
                "search-vertex-number":{"displayName":"Vertex search","apiProvider":3},
                "search-vertex-string":{"displayName":"Vertex string search","apiProvider":"API_PROVIDER_GOOGLE_VERTEX"},
                "account-model":{"displayName":"Account model","supportsImages":true,"maxTokens":131072},
                "hidden-model":{"isInternal":true},
                "gemini-pro-orchestrator":{"displayName":"Orchestrator","supportsThinking":true,"thinkingLevel":3},
                "gemini-pro-orchestrator-neon":{"displayName":"Orchestrator (Neon)","supportsThinking":true,"thinkingLevel":3},
                "gemini-pro-coordinator":{"displayName":"Coordinator","supportsThinking":true,"thinkingLevel":3},
                "gemini-flash-worker-agy":{"displayName":"Gemini 4 Hydrogen (Orchestrator)","supportsThinking":true,"thinkingLevel":2},
                "plan-exec-model":{"displayName":"Gemini PlanExec","modelExperiments":{"experiments":{"plan-execute-config":{"stringValue":"{\"executionModel\": \"MODEL_PLACEHOLDER_M669\"}"}}}},
                "gemini-pro-agent":{"displayName":"Gemini 3.1 Pro (High)","model":"MODEL_PRO_HIGH","supportsThinking":true,"thinkingBudget":-1},
                "gemini-3.1-pro-high":{"displayName":"Gemini 3.1 Pro (High)","supportsThinking":true},
                "gemini-3.1-pro-low":{"displayName":"Gemini 3.1 Pro (Low)","model":"MODEL_PRO_LOW","supportsThinking":true,"thinkingBudget":1024},
                "gemini-3.8-flash-high":{"displayName":"Gemini 3.8 Flash (High)","supportsThinking":true,"thinkingLevel":3,"minThinkingBudget":32},
                "gemini-3.8-flash-medium":{"displayName":"Gemini 3.8 Flash (Medium)","supportsThinking":true,"thinkingLevel":2,"minThinkingBudget":32},
                "gemini-3.8-flash-low":{"displayName":"Gemini 3.8 Flash (Low)","supportsThinking":true,"thinkingLevel":1,"minThinkingBudget":32},
                "gemini-4-hydrogen-low":{"displayName":"Gemini 4 Hydrogen (Low)","supportsThinking":true,"thinkingLevel":1,"maxTokens":1048576,"maxOutputTokens":262144},
                "gemini-4-hydrogen-medium":{"displayName":"Gemini 4 Hydrogen (Medium)","supportsThinking":true,"thinkingLevel":2,"maxTokens":1048576,"maxOutputTokens":262144},
                "gemini-4-hydrogen-high":{"displayName":"Gemini 4 Hydrogen (High)","supportsThinking":true,"thinkingLevel":3,"maxTokens":1048576,"maxOutputTokens":262144},
                "gemini-4-hydrogen-xhigh":{"displayName":"Gemini 4 Hydrogen (XHigh)","supportsThinking":true,"thinkingLevel":100,"maxTokens":1048576,"maxOutputTokens":262144},
                "claude-sonnet-5-5-high":{"displayName":"Claude Sonnet 5.5 (High)","supportsThinking":true,"thinkingLevel":3,"maxOutputTokens":128000},
                "claude-sonnet-5-5-medium":{"displayName":"Claude Sonnet 5.5 (Medium)","supportsThinking":true,"thinkingLevel":2,"maxOutputTokens":128000},
                "gemini-3.1-flash-image":{"displayName":"Gemini 3.1 Flash Image"},
                "account-image":{"displayName":"Account image","supportsImages":true},
                "gemini-2.5-pro":{"displayName":"Gemini 2.5 Pro"}
            }});
            // 真实上游按 CLI 客户端身份返回新 Flash 档位，完整目录夹具会漏掉这个边界。
            if !cli_client {
                catalog["defaultAgentModelId"] = json!("gemini-pro-agent");
                catalog["agentModelSorts"][0]["groups"][0]["modelIds"]
                    .as_array_mut()
                    .unwrap()
                    .retain(|id| !id.as_str().unwrap().starts_with("gemini-3.8-flash-"));
                catalog["models"]
                    .as_object_mut()
                    .unwrap()
                    .retain(|id, _| !id.starts_with("gemini-3.8-flash-"));
            }
            catalog
        }
        "/v1internal:retrieveUserQuotaSummary" => {
            json!({"groups":[{"displayName":"Gemini","buckets":[{"bucketId":"gemini-5h","window":"5h","remainingFraction":0.7,"resetTime":"2026-01-01T00:00:00Z"}]}],"buckets":[{"bucketId":"gemini-5h","window":"5h","remainingFraction":0.7}]})
        }
        "/v1internal:generateContent" => {
            let request: Value = serde_json::from_slice(&body).unwrap();
            if request["requestType"] == "web_search" {
                assert_eq!(method, axum::http::Method::POST);
                let (status, response) = fixture
                    .search_response
                    .lock()
                    .clone()
                    .expect("search fixture response");
                return (status, [("retry-after", "9")], axum::Json(response)).into_response();
            }
            if fixture.error_stream.load(Ordering::Relaxed) {
                return (
                    [("retry-after", "9")],
                    axum::Json(json!({"error":{"code":429,"message":"rate limit"}})),
                )
                    .into_response();
            }
            if let Some(refusal) = fixture.image_refusal.lock().as_ref() {
                return axum::Json(refusal.clone()).into_response();
            }
            let mut response = json!({"response":{
                "candidates":[{"content":{"role":"model","parts":[{
                    "inlineData":{"mimeType":"image/png","data":IMAGE_PNG}
                }]},"finishReason":"STOP"}],
                "usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":13,"totalTokenCount":20}
            }});
            if fixture.truncated.load(Ordering::Relaxed) {
                response["response"]["candidates"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("finishReason");
            }
            response
        }
        "/v1internal:streamGenerateContent" => {
            if fixture.error_stream.load(Ordering::Relaxed) {
                return (
                    [("content-type", "text/event-stream"), ("retry-after", "9")],
                    "data: {\"error\":{\"code\":429,\"message\":\"rate limit\"}}\n\n",
                )
                    .into_response();
            }
            let request: Value = serde_json::from_slice(&body).unwrap();
            if fixture.require_call_signature.load(Ordering::Relaxed) {
                for content in request["request"]["contents"].as_array().unwrap() {
                    if content["role"] != "model" {
                        continue;
                    }
                    if let Some(call) = content["parts"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|part| part.get("functionCall").is_some())
                        && call["thoughtSignature"].as_str().is_none_or(str::is_empty)
                    {
                        return (
                            StatusCode::BAD_REQUEST,
                            axum::Json(json!({"error":{"code":400,"message":"Function call is missing a thought_signature"}})),
                        ).into_response();
                    }
                }
            }
            let first = "data: {\"response\":{\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"真实 HTTP 冒烟\"}]}}],\"usageMetadata\":{\"promptTokenCount\":5,\"candidatesTokenCount\":8,\"totalTokenCount\":13}}}\r\n\r\n";
            let last = "data: {\"response\":{\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"mcp_client_read\",\"args\":{\"metadata\":{\"seed\":7}}},\"thoughtSignature\":\"genuine-signature\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":5,\"candidatesTokenCount\":8,\"totalTokenCount\":13}}}\n\n";
            let body = if fixture.truncated.load(Ordering::Relaxed) {
                first.to_owned()
            } else {
                format!("{first}{last}")
            };
            return ([("content-type", "text/event-stream")], body).into_response();
        }
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    axum::Json(payload).into_response()
}
// The wire-contract fixture supplies an isolated operation-bound cell. Durable
// checkpoint inheritance and fencing are exercised through Core, not this cell.
struct FixtureCell(Mutex<StateSnapshot>);

#[async_trait]
impl HostStateCell for FixtureCell {
    async fn load(&self) -> Result<StateSnapshot, StateError> {
        Ok(self.0.lock().clone())
    }

    async fn compare_exchange(
        &self,
        revision: u64,
        payload: Option<Vec<u8>>,
    ) -> Result<bool, StateError> {
        let mut state = self.0.lock();
        if state.revision != revision {
            return Ok(false);
        }
        state.revision += 1;
        state.payload = payload;
        Ok(true)
    }
}

struct Services {
    root: String,
    client: reqwest::Client,
    state: Mutex<Option<Vec<u8>>>,
    conversation: Arc<FixtureCell>,
    fail_conversation: AtomicBool,
    deltas: Mutex<Vec<AiStreamDelta>>,
}
impl Scenario for Services {
    const WS_FAILURE: (ErrorKind, &'static str) = (ErrorKind::Unsupported, "HTTP-only fixture");

    fn http_start(
        &self,
        request: stravia_vendor_sdk::net::Request,
        options: stravia_vendor_sdk::net::Options,
    ) -> Result<Arc<dyn HostHttpResponse>, HostFailure> {
        let url = url::Url::parse(&request.url).unwrap();
        assert!(matches!(
            url.host_str(),
            Some(
                "daily-cloudcode-pa.googleapis.com"
                    | "cloudcode-pa.googleapis.com"
                    | "aicode.googleapis.com"
                    | "oauth2.googleapis.com"
                    | "www.googleapis.com"
                    | "vertexaisearch.cloud.google.com"
                    | "unverified.example"
            )
        ));
        assert_consumer_wire(&url, &request, &options);
        if url.host_str() == Some("vertexaisearch.cloud.google.com") {
            assert_eq!(request.method, "GET");
            assert!(request.body.is_empty());
            assert!(request.headers.iter().next().is_none());
            assert!(
                options
                    .iter()
                    .any(|(key, value)| key == "http.redirect" && value == "manual")
            );
        }
        let mut local = format!("{}{}", self.root, url.path());
        if let Some(query) = url.query() {
            local.push('?');
            local.push_str(query);
        }
        let mut builder = self
            .client
            .request(
                reqwest::Method::from_bytes(request.method.as_bytes()).unwrap(),
                local,
            )
            .body(request.body);
        for field in request.headers.into_vec() {
            if field.bytes.is_empty()
                && (field.name.eq_ignore_ascii_case("host")
                    || field.name.eq_ignore_ascii_case("content-length"))
            {
                continue;
            }
            builder = builder.header(
                field.name,
                reqwest::header::HeaderValue::from_bytes(&field.bytes).unwrap(),
            );
        }
        Ok(Arc::new(HttpResponse {
            client: self.client.clone(),
            request: Mutex::new(Some(builder.build().map_err(failure)?)),
            response: tokio::sync::OnceCell::new(),
        }))
    }

    fn private_state(&self) -> PrivateState<'_> {
        PrivateState::Stored(&self.state)
    }

    fn open_state(
        &self,
        scope: StateScope,
        _key: String,
    ) -> Result<Arc<dyn HostStateCell>, StateError> {
        if scope != StateScope::Conversation || self.fail_conversation.load(Ordering::Relaxed) {
            return Err(StateError::new(
                "unsupported",
                "conversation state unavailable",
            ));
        }
        Ok(self.conversation.clone())
    }

    fn deltas(&self) -> Option<&Mutex<Vec<AiStreamDelta>>> {
        Some(&self.deltas)
    }
}
fn provider() -> ProviderSnapshot {
    ProviderSnapshot {
        provider_id: "antigravity".into(),
        channel: "oauth".into(),
        base_url: "https://daily-cloudcode-pa.googleapis.com".into(),
        protocol: "google-gemini".into(),
        options: BTreeMap::new(),
        credentials: BTreeMap::new(),
        model: Some("account-model".into()),
        model_metadata: None,
        client_headers: vec![("x-downstream-secret".into(), "must-not-forward".into())],
        operation_metadata: BTreeMap::new(),
    }
}
async fn run(
    runtime: &VendorRuntime,
    plugin: &LoadedPlugin,
    services: &Arc<Services>,
    mut input: OperationInput,
) -> Result<OperationOutput, stravia_vendor_runtime::RuntimeError> {
    // Each independent wire-shape request is a fresh admitted conversation.
    if let OperationInput::Infer { provider, .. } = &mut input
        && !provider.operation_metadata.contains_key("model_turn_id")
    {
        *services.conversation.0.lock() = StateSnapshot {
            revision: 0,
            payload: None,
        };
        for key in [
            "model_turn_id",
            "logical_turn_id",
            "client_conversation_id",
            "context_window_id",
        ] {
            provider
                .operation_metadata
                .insert(key.into(), json!(uuid::Uuid::new_v4().to_string()));
        }
        provider
            .operation_metadata
            .insert("context_window_index".into(), json!(0));
        provider
            .operation_metadata
            .insert("user_prompt_index".into(), json!(1));
        provider
            .operation_metadata
            .insert("model_turn_index".into(), json!(0));
        provider
            .operation_metadata
            .insert("model_turn_mixed_providers".into(), json!(false));
    }
    let channel = input.provider().channel.clone();
    let (operation, encoded) = input
        .encode_for_host()
        .map_err(|_| stravia_vendor_runtime::RuntimeError::InvalidOutput)?;
    drop(input);
    runtime
        .execute(
            plugin,
            &channel,
            operation,
            encoded,
            OperationScope::new(
                host(Arc::clone(services)),
                CancellationToken::new(),
                Deadline::from_now(Duration::from_secs(60)),
                0,
            ),
        )
        .await
}
async fn auth(
    runtime: &VendorRuntime,
    plugin: &LoadedPlugin,
    services: &Arc<Services>,
    provider: &ProviderSnapshot,
    step: AuthStep,
) -> AuthResponse {
    let OperationOutput::Auth(output) = run(
        runtime,
        plugin,
        services,
        OperationInput::Auth {
            provider: provider.clone(),
            request: AuthRequest { step },
        },
    )
    .await
    .unwrap() else {
        panic!("auth output")
    };
    output
}
fn artifact() -> std::path::PathBuf {
    let dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/vendor-plugins-all");
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(dir.join("manifest.json")).expect("run task build:vendors:all"),
    )
    .unwrap();
    let entry = manifest
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["vendor_id"] == "antigravity")
        .unwrap();
    dir.join(entry["file"].as_str().unwrap())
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

const IMAGE_PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
const IMAGE_POLICY_MESSAGE: &str = "Unable to show the generated image. The image was filtered out because it violated Google's [Generative AI Prohibited Use policy](https://policies.google.com/terms/generative-ai/use-policy). You will not be charged for blocked images. Try rephrasing the prompt. If you think this was an error, [send feedback](https://ai.google.dev/gemini-api/docs/troubleshooting).";

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn acp_reasoning_fork_inherits_only_the_checkpoint_and_isolates_parent_and_child() {
    use stravia_runtime_contract::protocol::ir::request::{
        AiItem, AiRequest, MessageContent, Role,
    };
    use stravia_runtime_contract::thinking::ThinkingLevel;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let path = "/v1internal:streamGenerateContent";
    let app = Router::new().route(
        path,
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| async move {
            tx.send(body).unwrap();
            (
                [("content-type", "text/event-stream")],
                concat!(
                    "data: {\"response\":{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"thought\":true,\"text\":\"mock reasoning\"}]}}]}}\n\n",
                    "data: {\"response\":{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"offline\"}]}}]}}\n\n",
                    "data: {\"response\":{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\" success\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":10,\"candidatesTokenCount\":2,\"totalTokenCount\":12}}}\n\n"
                ),
            )
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let services = |snapshot| {
        Arc::new(Services {
            root: root.clone(),
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            state: Mutex::new(None),
            conversation: Arc::new(FixtureCell(Mutex::new(snapshot))),
            fail_conversation: AtomicBool::new(false),
            deltas: Mutex::new(Vec::new()),
        })
    };
    let parent = services(StateSnapshot {
        revision: 0,
        payload: None,
    });
    let (runtime, plugin) = load_plugin().await;
    let mut provider = provider();
    provider.credentials = BTreeMap::from([
        ("access_token".into(), json!("test-token")),
        ("project_id".into(), json!("test-project")),
    ]);
    let model = "gemini-3.8-flash-low";
    provider.model = Some(model.into());
    provider.model_metadata = Some(stravia_vendor_sdk::ModelMetadata {
        extensions: BTreeMap::from([(
            "antigravity".into(),
            json!({"default":model,"variants":[{"id":model,"effort":"low","metadata":{
                "modelProvider":4,"apiProvider":1,"supportsThinking":true,"thinkingLevel":1
            }}]}),
        )]),
        ..Default::default()
    });
    provider
        .options
        .insert("system_prompt_prefix".into(), json!(false));
    let mut turn = async |services: &Arc<Services>,
                          history: &mut Vec<AiItem>,
                          text: &str,
                          index: u64,
                          fork: bool| {
        let mut provider = provider.clone();
        let child_thread = !Arc::ptr_eq(services, &parent);
        provider.operation_metadata = BTreeMap::from([
            (
                "transport_affinity".into(),
                json!(if child_thread {
                    "child-thread"
                } else {
                    "parent-thread"
                }),
            ),
            ("client_conversation_id".into(), json!("conversation")),
            ("context_window_id".into(), json!("window")),
            ("logical_turn_id".into(), json!(text)),
            ("model_turn_id".into(), json!(text)),
            ("model_turn_index".into(), json!(index)),
            ("model_turn_mixed_providers".into(), json!(false)),
            ("atomic_admission_id".into(), json!(text)),
            ("atomic_lineage_branched".into(), json!(fork)),
        ]);
        if child_thread {
            provider.operation_metadata.insert(
                "forked_from_thread_transport_affinity".into(),
                json!("parent-thread"),
            );
        }
        history.push(AiItem {
            role: Role::User,
            content: MessageContent::Text(text.to_owned().into()),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        });
        let mut request = AiRequest::new(model, history.clone());
        request.reasoning.level = Some(ThinkingLevel::Low);
        let OperationOutput::Infer(output) = run(
            runtime,
            plugin,
            services,
            OperationInput::Infer { provider, request },
        )
        .await
        .unwrap() else {
            panic!("expected inference")
        };
        assert_eq!(output.output_text(), "offline success");
        assert_eq!(output.reasoning_items().next().unwrap().0, "mock reasoning");
        assert_eq!(output.usage.completion_tokens, 2);
        history.extend(output.items);
        let body = rx.try_recv().unwrap();
        let wire = &body["request"];
        assert_eq!(
            wire["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "LOW"
        );
        body
    };
    let mut main = Vec::new();
    let root = turn(&parent, &mut main, "first", 0, false).await;
    let child = services(parent.conversation.load().await.unwrap());
    let mut branch = main.clone();
    let second = turn(&parent, &mut main, "parent-only", 1, false).await;
    let fork = turn(&child, &mut branch, "child-only", 1, true).await;
    let next = turn(&child, &mut branch, "child-next", 2, false).await;
    let last = turn(&parent, &mut main, "parent-next", 2, false).await;
    let source = &root["request"]["labels"]["cascade_id"];
    for body in [&second, &last] {
        let request = &body["request"];
        assert_eq!(request["labels"]["cascade_id"], *source);
        assert_eq!(request["sessionId"], root["request"]["sessionId"]);
        assert!(request["labels"].get("fork_source_cascade_id").is_none());
        assert!(!request["contents"].to_string().contains("child-only"));
    }
    for body in [&fork, &next] {
        let request = &body["request"];
        let labels = &request["labels"];
        assert_ne!(labels["cascade_id"], *source);
        assert_eq!(labels["fork_source_cascade_id"], *source);
        assert_eq!(labels["fork_boundary_step_index"], "1");
        assert_eq!(
            labels["trajectory_id"],
            fork["request"]["labels"]["trajectory_id"]
        );
        assert_eq!(request["sessionId"], fork["request"]["sessionId"]);
        assert_ne!(request["sessionId"], root["request"]["sessionId"]);
        let contents = request["contents"].to_string();
        assert!(contents.contains("offline success"));
        assert!(!contents.contains("parent-only"));
    }
    assert_eq!(fork["request"]["labels"]["last_step_index"], "2");
    assert_eq!(next["request"]["labels"]["last_step_index"], "4");
    assert_eq!(last["request"]["labels"]["last_step_index"], "4");
    server.abort();
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn returning_provider_starts_a_new_trajectory_with_imported_history() {
    let fixture = Arc::new(Fixture::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let services = Arc::new(Services {
        root: format!("http://{}", listener.local_addr().unwrap()),
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        state: Mutex::new(None),
        conversation: Arc::new(FixtureCell(Mutex::new(StateSnapshot {
            revision: 0,
            payload: None,
        }))),
        fail_conversation: AtomicBool::new(false),
        deltas: Mutex::new(Vec::new()),
    });
    let app = Router::new()
        .fallback(upstream)
        .with_state(Arc::clone(&fixture));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (runtime, plugin) = load_plugin().await;
    let mut provider = provider();
    provider.credentials = BTreeMap::from([
        ("access_token".into(), json!("test-token")),
        ("project_id".into(), json!("test-project")),
    ]);
    provider.model_metadata = Some(stravia_vendor_sdk::ModelMetadata {
        extensions: BTreeMap::from([(
            "antigravity".into(),
            json!({"default":"account-model","variants":[{"id":"account-model","metadata":{"modelProvider":4,"apiProvider":1}}]}),
        )]),
        ..Default::default()
    });
    for key in [
        "model_turn_id",
        "logical_turn_id",
        "client_conversation_id",
        "context_window_id",
    ] {
        provider
            .operation_metadata
            .insert(key.into(), json!(uuid::Uuid::new_v4().to_string()));
    }
    provider
        .operation_metadata
        .insert("context_window_index".into(), json!(0));
    provider
        .operation_metadata
        .insert("user_prompt_index".into(), json!(5));
    provider
        .operation_metadata
        .insert("model_turn_index".into(), json!(0));
    provider
        .operation_metadata
        .insert("model_turn_mixed_providers".into(), json!(false));
    let endpoint = GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
    let request = ProtocolTransform::global()
        .bind(
            stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24,
            endpoint,
        )
        .unwrap()
        .decode_request(json!({
            "model":"test-route",
            "input":[
                {"role":"developer","content":"Answer briefly."},
                {"role":"user","content":"First context."},
                {"role":"user","content":"Second context."},
                {"role":"user","content":"Third context."},
                {"role":"user","content":"Fourth context."},
                {"role":"user","content":"Reply OK."}
            ]
        }))
        .unwrap();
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
    .unwrap();
    provider.operation_metadata.insert(
        "model_turn_id".into(),
        json!(uuid::Uuid::new_v4().to_string()),
    );
    provider.operation_metadata.insert(
        "logical_turn_id".into(),
        json!(uuid::Uuid::new_v4().to_string()),
    );
    provider
        .operation_metadata
        .insert("user_prompt_index".into(), json!(2));
    // One intervening generation was routed to another provider, outside this cell.
    provider
        .operation_metadata
        .insert("model_turn_index".into(), json!(2));
    provider
        .operation_metadata
        .insert("model_turn_mixed_providers".into(), json!(true));
    provider
        .operation_metadata
        .insert("model_turn_provider_changed".into(), json!(true));
    let request = ProtocolTransform::global()
        .bind(endpoint, endpoint)
        .unwrap()
        .decode_request(json!({"contents":[
            {"role":"user","parts":[{"text":"first"}]},
            {"role":"model","parts":[{"text":"first answer"}]},
            {"role":"user","parts":[{"text":"second"}]},
            {"role":"model","parts":[{"text":"other answer"}]},
            {"role":"user","parts":[{"text":"after other provider"}]}
        ]}))
        .unwrap();
    run(
        runtime,
        plugin,
        &services,
        OperationInput::Infer { provider, request },
    )
    .await
    .unwrap();
    let received = fixture.received.lock();
    let first: Value = serde_json::from_slice(&received[0].2).unwrap();
    let last: Value = serde_json::from_slice(&received[1].2).unwrap();
    assert!(
        first["request"]["labels"]["request_id"]
            .as_str()
            .unwrap()
            .ends_with("-0")
    );
    let first_labels = &first["request"]["labels"];
    assert_eq!(first_labels["last_step_index"], "0");
    assert_eq!(
        first_labels["trajectory_source"],
        "CORTEX_TRAJECTORY_SOURCE_CLI"
    );
    assert_eq!(first_labels["used_claude"], "false");
    assert_eq!(first_labels["used_claude_conservative"], "false");
    assert_eq!(first_labels["used_non_gemini_model"], "false");
    let dispatch: Vec<_> = first["requestId"].as_str().unwrap().split('/').collect();
    assert_eq!(dispatch.len(), 5);
    assert_eq!(dispatch[0], "agent");
    assert_eq!(dispatch[1], first_labels["cascade_id"].as_str().unwrap());
    assert!(dispatch[2].parse::<i64>().unwrap() > 0);
    assert_eq!(dispatch[3], first_labels["trajectory_id"].as_str().unwrap());
    assert_eq!(dispatch[4], "1");
    let labels = &last["request"]["labels"];
    assert_ne!(labels["cascade_id"], first_labels["cascade_id"]);
    assert_ne!(labels["trajectory_id"], first_labels["trajectory_id"]);
    assert_ne!(last["request"]["sessionId"], first["request"]["sessionId"]);
    assert_eq!(labels["root_cascade_id"], labels["cascade_id"]);
    assert_eq!(
        labels["request_id"],
        format!("{}-0", labels["trajectory_id"].as_str().unwrap())
    );
    assert_eq!(labels["last_step_index"], "4");
    for key in [
        "last_execution_id",
        "fork_source_cascade_id",
        "fork_boundary_step_index",
    ] {
        assert!(labels.get(key).is_none());
    }
    assert_eq!(labels["trajectory_source"], "CORTEX_TRAJECTORY_SOURCE_CLI");
    assert_eq!(labels["used_claude"], "false");
    assert_eq!(labels["used_claude_conservative"], "false");
    assert_eq!(labels["used_non_gemini_model"], "false");
    let last_dispatch: Vec<_> = last["requestId"].as_str().unwrap().split('/').collect();
    assert_eq!(last_dispatch.len(), 5);
    assert_eq!(last_dispatch[0], "agent");
    assert_eq!(last_dispatch[1], labels["cascade_id"].as_str().unwrap());
    assert!(last_dispatch[2].parse::<i64>().unwrap() > 0);
    assert_eq!(last_dispatch[3], labels["trajectory_id"].as_str().unwrap());
    assert_eq!(last_dispatch[4], "5");
    server.abort();
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn search_discovery_grounding_and_errors_at_real_http_boundary() {
    let fixture = Arc::new(Fixture::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app = Router::new()
        .fallback(upstream)
        .with_state(Arc::clone(&fixture));
    let services = Arc::new(Services {
        root: format!("http://{}", listener.local_addr().unwrap()),
        client: reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
        state: Mutex::new(None),
        conversation: Arc::new(FixtureCell(Mutex::new(StateSnapshot {
            revision: 0,
            payload: None,
        }))),
        fail_conversation: AtomicBool::new(false),
        deltas: Mutex::new(Vec::new()),
    });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (runtime, plugin) = load_plugin().await;
    let mut provider = provider();
    provider.credentials = BTreeMap::from([
        ("access_token".into(), json!("test-token")),
        ("project_id".into(), json!("test-project")),
    ]);
    let OperationOutput::Discover(catalog) = run(
        runtime,
        plugin,
        &services,
        OperationInput::Discover {
            provider: provider.clone(),
            request: DiscoverRequest::default(),
        },
    )
    .await
    .unwrap() else {
        panic!("catalog")
    };
    let request = stravia_vendor_sdk::SearchRequest {
        query: "中文查询".into(),
        continuation: None,
        allowed_domains: vec!["example.com".into(), "example.org".into()],
        language: Some("zh-CN".into()),
        max_sources: Some(3),
    };
    let response = json!({"response":{"candidates":[{
        "finishReason":"STOP",
        "content":{"role":"model","parts":[
            {"thought":true,"text":"hidden thought"}, {"text":"中文答案"}, {"text":"第二段"}
        ]},
        "groundingMetadata":{
            "groundingChunks":[
                {"web":{"uri":"https://example.com/a","title":"来源一"}},
                {"web":{"uri":"https://example.com/a","title":"重复"}},
                {"web":{"uri":"https://example.org/b","title":"来源二"}}
            ],
            "groundingSupports":[
                {"segment":{"partIndex":1,"startIndex":0,"endIndex":6,"text":"中文"},"groundingChunkIndices":[0,1]},
                {"segment":{"partIndex":2,"startIndex":0,"endIndex":9,"text":"第二段"},"groundingChunkIndices":[2]}
            ]
        }
    }]}});
    *fixture.search_response.lock() = Some((StatusCode::OK, response.clone()));
    for (id, api_provider, tool) in [
        (
            "search-first",
            None,
            json!({"googleSearch":{"enhancedContent":{"imageSearch":{"maxResultCount":5}}}}),
        ),
        (
            "search-consumer",
            Some(json!(1)),
            json!({"googleSearch":{"enhancedContent":{"imageSearch":{"maxResultCount":5}}}}),
        ),
        (
            "search-vertex-number",
            Some(json!(3)),
            json!({"enterpriseWebSearch":{}}),
        ),
        (
            "search-vertex-string",
            Some(json!("API_PROVIDER_GOOGLE_VERTEX")),
            json!({"enterpriseWebSearch":{}}),
        ),
    ] {
        let model = catalog.models.iter().find(|model| model.id == id).unwrap();
        assert!(
            model
                .capabilities
                .iter()
                .any(|capability| capability == "search")
        );
        assert_eq!(model.metadata["antigravity_search"]["model_id"], id);
        assert_eq!(
            model.metadata["antigravity_search"].get("api_provider"),
            api_provider.as_ref()
        );
        // The inference selector and provider.model must not override the discovered search binding.
        provider.model = Some("account-model".into());
        provider.model_metadata = Some(stravia_vendor_sdk::ModelMetadata {
            selector: Some("wrong-infer-selector".into()),
            extensions: BTreeMap::from([(
                "antigravity_search".into(),
                model.metadata["antigravity_search"].clone(),
            )]),
            ..Default::default()
        });
        let OperationOutput::Search(output) = run(
            runtime,
            plugin,
            &services,
            OperationInput::Search {
                provider: provider.clone(),
                request: request.clone(),
            },
        )
        .await
        .unwrap() else {
            panic!("search output")
        };
        assert_eq!(output.answer, "中文[sc:g1]答案第二段[sc:g2]");
        assert!(output.limitations.is_empty());
        assert_eq!(output.sources.len(), 2);
        assert_eq!(output.sources[0].id, "g1");
        assert_eq!(output.sources[0].url, "https://example.com/a");
        assert_eq!(output.sources[0].title.as_deref(), Some("来源一"));
        assert_eq!(output.sources[1].id, "g2");
        assert_eq!(output.sources[1].url, "https://example.org/b");
        for source in &output.sources {
            assert!(output.answer.contains(&format!("[sc:{}]", source.id)));
        }
        assert!(output.usage.is_none());
        let received = fixture.received.lock();
        let (path, headers, body) = received.last().unwrap();
        assert_eq!(path, "/v1internal:generateContent");
        assert_eq!(headers["authorization"], "Bearer test-token");
        assert_eq!(headers["x-aicode-account-track"], "consumer");
        assert_eq!(headers["accept-encoding"], "gzip");
        assert!(!headers.contains_key("transfer-encoding"));
        assert!(!headers.contains_key("x-downstream-secret"));
        let envelope: Value = serde_json::from_slice(body).unwrap();
        assert_eq!(envelope["project"], "test-project");
        assert_eq!(envelope["model"], id);
        assert_eq!(envelope["userAgent"], "antigravity");
        assert_eq!(envelope["requestType"], "web_search");
        assert!(envelope.get("requestId").is_none());
        assert_eq!(envelope["request"]["contents"][0]["role"], "user");
        assert_eq!(
            envelope["request"]["contents"][0]["parts"][0]["text"],
            "中文查询 (site:example.com OR site:example.org)\nWrite the summary in this language: zh-CN."
        );
        assert_eq!(envelope["request"]["systemInstruction"]["role"], "user");
        let sys_text = envelope["request"]["systemInstruction"]["parts"][0]["text"]
            .as_str()
            .unwrap();
        assert!(!sys_text.contains("Cite at most"));
        assert!(!sys_text.contains("zh-CN"));
        assert_eq!(
            envelope["request"]["generationConfig"],
            json!({"candidateCount":1})
        );
        assert_eq!(envelope["request"]["tools"], json!([tool]));
    }
    let mut redirected = response.clone();
    let chunks =
        &mut redirected["response"]["candidates"][0]["groundingMetadata"]["groundingChunks"];
    let first = "https://vertexaisearch.cloud.google.com/grounding-api-redirect/ok-A_B==";
    let expired = "https://vertexaisearch.cloud.google.com/grounding-api-redirect/expired";
    chunks[0]["web"]["uri"] = json!(first);
    chunks[1]["web"]["uri"] = json!(first);
    chunks[2]["web"]["uri"] = json!(expired);
    *fixture.search_response.lock() = Some((StatusCode::OK, redirected));
    let before = fixture.received.lock().len();
    let OperationOutput::Search(output) = run(
        runtime,
        plugin,
        &services,
        OperationInput::Search {
            provider: provider.clone(),
            request: request.clone(),
        },
    )
    .await
    .unwrap() else {
        panic!("search output")
    };
    assert_eq!(fixture.received.lock().len() - before, 3);
    assert_eq!(output.answer, "中文[sc:g1]答案第二段[sc:g2]");
    assert_eq!(
        output.sources[0].url,
        "https://example.com/article?q=a%2Bb#section"
    );
    assert_eq!(output.sources[0].title.as_deref(), Some("来源一"));
    assert_eq!(output.sources[1].url, expired);
    let before = fixture.received.lock().len();
    let mut missing = provider.clone();
    missing.model_metadata = None;
    let error = run(
        runtime,
        plugin,
        &services,
        OperationInput::Search {
            provider: missing,
            request: request.clone(),
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        stravia_vendor_runtime::RuntimeError::Plugin {
            kind: ErrorKind::Invalid,
            ..
        }
    ));
    assert_eq!(fixture.received.lock().len(), before);
    let mut no_grounding = response.clone();
    no_grounding["response"]["candidates"][0]
        .as_object_mut()
        .unwrap()
        .remove("groundingMetadata");
    no_grounding["response"]["usageMetadata"] = json!({
        "promptTokenCount": 7, "candidatesTokenCount": 13, "totalTokenCount": 20
    });
    *fixture.search_response.lock() = Some((StatusCode::OK, no_grounding));
    let OperationOutput::Search(output) = run(
        runtime,
        plugin,
        &services,
        OperationInput::Search {
            provider: provider.clone(),
            request: request.clone(),
        },
    )
    .await
    .unwrap() else {
        panic!("search output")
    };
    assert_eq!(output.answer, "中文答案第二段");
    assert!(output.sources.is_empty());
    assert!(output.limitations.iter().any(|s| s.contains("unverified")));
    let usage = output.usage.unwrap();
    assert_eq!(usage.prompt_tokens, 7);
    assert_eq!(usage.completion_tokens, 13);

    let mut invalid_utf8 = response.clone();
    invalid_utf8["response"]["candidates"][0]["groundingMetadata"]["groundingSupports"][0]["segment"]
        ["startIndex"] = json!(1);
    let mut out_of_bounds = response.clone();
    out_of_bounds["response"]["candidates"][0]["groundingMetadata"]["groundingSupports"][0]["segment"]
        ["endIndex"] = json!(99);
    let mut out_of_range = response.clone();
    out_of_range["response"]["candidates"][0]["groundingMetadata"]["groundingSupports"][0]["groundingChunkIndices"] =
        json!([99]);
    let mut max_tokens = response.clone();
    max_tokens["response"]["candidates"][0]["finishReason"] = json!("MAX_TOKENS");
    for bad in [invalid_utf8, out_of_bounds, out_of_range, max_tokens] {
        *fixture.search_response.lock() = Some((StatusCode::OK, bad));
        let error = run(
            runtime,
            plugin,
            &services,
            OperationInput::Search {
                provider: provider.clone(),
                request: request.clone(),
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, stravia_vendor_runtime::RuntimeError::Plugin { kind, .. } if kind.model_error_kind() == Some(AiErrorKind::ServerError))
        );
    }
    for (status, expected) in [
        (StatusCode::UNAUTHORIZED, AiErrorKind::AuthenticationError),
        (StatusCode::TOO_MANY_REQUESTS, AiErrorKind::RateLimitError),
    ] {
        *fixture.search_response.lock() = Some((
            status,
            json!({"error":{"message":"upstream rejected request"}}),
        ));
        let error = run(
            runtime,
            plugin,
            &services,
            OperationInput::Search {
                provider: provider.clone(),
                request: request.clone(),
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, stravia_vendor_runtime::RuntimeError::Plugin { kind, .. } if kind.model_error_kind() == Some(expected))
        );
    }
    server.abort();
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn native_images_preserve_selected_model_and_references_at_real_http_boundary() {
    let fixture = Arc::new(Fixture::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app = Router::new()
        .fallback(upstream)
        .with_state(Arc::clone(&fixture));
    let services = Arc::new(Services {
        root: format!("http://{}", listener.local_addr().unwrap()),
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        state: Mutex::new(None),
        conversation: Arc::new(FixtureCell(Mutex::new(StateSnapshot {
            revision: 0,
            payload: None,
        }))),
        fail_conversation: AtomicBool::new(false),
        deltas: Mutex::new(Vec::new()),
    });
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (runtime, plugin) = load_plugin().await;
    let mut provider = provider();
    provider.credentials = BTreeMap::from([
        ("access_token".into(), json!("test-token")),
        ("project_id".into(), json!("test-project")),
    ]);
    let OperationOutput::Discover(catalog) = run(
        runtime,
        plugin,
        &services,
        OperationInput::Discover {
            provider: provider.clone(),
            request: DiscoverRequest { cursor: None },
        },
    )
    .await
    .unwrap() else {
        panic!("catalog")
    };
    let model = catalog
        .models
        .iter()
        .find(|model| model.id == "account-image")
        .unwrap();
    assert_eq!(model.capabilities, ["media_image"]);
    assert_eq!(
        model.metadata["modalities"],
        json!({"input":["text","image"],"output":["image"]})
    );
    provider.model = Some(model.id.clone());
    provider.model_metadata = Some(stravia_vendor_sdk::ModelMetadata {
        selector: model.selector.clone(),
        ..Default::default()
    });
    let png = base64::engine::general_purpose::STANDARD
        .decode(IMAGE_PNG)
        .unwrap();
    for references in [
        Vec::new(),
        vec![
            MediaReference {
                media_type: "image/png".into(),
                bytes: png.clone(),
            },
            MediaReference {
                media_type: "image/webp".into(),
                bytes: b"second reference bytes".to_vec(),
            },
        ],
    ] {
        let request = MediaImageRequest {
            prompt: "Draw a lighthouse using the references in order".into(),
            references: references.clone(),
            aspect_ratio: Some(MediaImageAspectRatio::Wide),
            resolution: Some(MediaImageResolution::TwoK),
            background: None,
        };
        let OperationOutput::MediaImage(output) = run(
            runtime,
            plugin,
            &services,
            OperationInput::MediaImage {
                provider: provider.clone(),
                request,
            },
        )
        .await
        .unwrap() else {
            panic!("image output")
        };
        assert_eq!(output.artifacts.len(), 1);
        assert_eq!(output.artifacts[0].media_type, "image/png");
        assert_eq!(output.artifacts[0].bytes, png);
        let usage = output.usage.as_ref().unwrap();
        assert_eq!(usage.prompt_tokens, 7);
        assert_eq!(usage.completion_tokens, 13);
        let received = fixture.received.lock();
        let (url, headers, bytes) = received.last().unwrap();
        assert_eq!(url, "/v1internal:generateContent");
        assert_eq!(headers["authorization"], "Bearer test-token");
        assert_eq!(headers["x-aicode-account-track"], "consumer");
        assert_eq!(headers["accept-encoding"], "gzip");
        assert!(!headers.contains_key("transfer-encoding"));
        assert!(!headers.contains_key("x-downstream-secret"));
        let envelope: Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(envelope["model"], "account-image");
        assert_eq!(envelope["project"], "test-project");
        assert_eq!(envelope["userAgent"], "antigravity");
        assert_eq!(envelope["requestType"], "image_gen");
        let req_id_parts: Vec<_> = envelope["requestId"].as_str().unwrap().split('/').collect();
        assert_eq!(req_id_parts.len(), 4);
        assert_eq!(req_id_parts[0], "image_gen");
        assert!(req_id_parts[1].parse::<i64>().is_ok());
        uuid::Uuid::parse_str(req_id_parts[2]).unwrap();
        assert_eq!(req_id_parts[3], "1");
        assert!(envelope["request"].get("systemInstruction").is_none());
        assert_eq!(
            envelope["request"]["generationConfig"],
            json!({
                "candidateCount":1,
                "imageConfig":{"aspectRatio":"16:9"}
            })
        );
        let parts = envelope["request"]["contents"][0]["parts"]
            .as_array()
            .unwrap();
        assert!(parts[0].get("text").is_some());
        let returned_references: Vec<_> = parts
            .iter()
            .filter_map(|part| part.get("inlineData"))
            .collect();
        assert_eq!(returned_references.len(), references.len());
        for (part, reference) in returned_references.iter().zip(&references) {
            assert_eq!(part["mimeType"], reference.media_type);
            assert_eq!(
                base64::engine::general_purpose::STANDARD
                    .decode(part["data"].as_str().unwrap())
                    .unwrap(),
                reference.bytes,
            );
        }
    }
    let request = MediaImageRequest {
        prompt: "Draw a lighthouse".into(),
        references: Vec::new(),
        aspect_ratio: None,
        resolution: None,
        background: None,
    };
    for refusal in [
        json!({"response":{"candidates":[{"content":{},"finishMessage":IMAGE_POLICY_MESSAGE}],"usageMetadata":{"promptTokenCount":398,"totalTokenCount":398},"modelVersion":"gemini-3.1-flash-image"}}),
        json!({"response":{"candidates":[{"finishReason":"IMAGE_SAFETY","finishMessage":IMAGE_POLICY_MESSAGE}]}}),
        json!({"response":{"promptFeedback":{"blockReason":"PROHIBITED_CONTENT","blockReasonMessage":IMAGE_POLICY_MESSAGE}}}),
    ] {
        *fixture.image_refusal.lock() = Some(refusal);
        let error = run(
            runtime,
            plugin,
            &services,
            OperationInput::MediaImage {
                provider: provider.clone(),
                request: request.clone(),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.model_error_kind(), Some(AiErrorKind::ContentFiltered));
        assert_eq!(error.diagnostic_message(), Some(IMAGE_POLICY_MESSAGE));
    }
    let failure_message = "The upstream renderer could not complete this image request";
    *fixture.image_refusal.lock() = Some(json!({"response":{"candidates":[{
        "finishReason":"OTHER","finishMessage":failure_message
    }]}}));
    let error = run(
        runtime,
        plugin,
        &services,
        OperationInput::MediaImage {
            provider: provider.clone(),
            request: request.clone(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.diagnostic_message(), Some(failure_message));
    assert_ne!(error.model_error_kind(), Some(AiErrorKind::ContentFiltered));
    *fixture.image_refusal.lock() =
        Some(json!({"response":{"candidates":[{"content":{},"finishMessage":failure_message}]}}));
    let error = run(
        runtime,
        plugin,
        &services,
        OperationInput::MediaImage {
            provider: provider.clone(),
            request: request.clone(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.model_error_kind(), Some(AiErrorKind::ServerError));
    assert_eq!(error.diagnostic_message(), Some(failure_message));
    *fixture.image_refusal.lock() = None;
    fixture.truncated.store(true, Ordering::Relaxed);
    let error = run(
        runtime,
        plugin,
        &services,
        OperationInput::MediaImage {
            provider: provider.clone(),
            request: request.clone(),
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&error, stravia_vendor_runtime::RuntimeError::Plugin {kind, ..}
        if kind.model_error_kind() == Some(AiErrorKind::UnexpectedEof))
    );
    fixture.error_stream.store(true, Ordering::Relaxed);
    let error = run(
        runtime,
        plugin,
        &services,
        OperationInput::MediaImage { provider, request },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&error, stravia_vendor_runtime::RuntimeError::Plugin {kind, ..}
        if kind.model_error_kind() == Some(AiErrorKind::RateLimitError))
    );
    assert_eq!(error.retry_after(), Some(Duration::from_secs(9)));
    server.abort();
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn imported_tool_history_continues_without_replacing_native_signatures() {
    let fixture = Arc::new(Fixture::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app = Router::new()
        .fallback(upstream)
        .with_state(Arc::clone(&fixture));
    let services = Arc::new(Services {
        root: format!("http://{}", listener.local_addr().unwrap()),
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        state: Mutex::new(None),
        conversation: Arc::new(FixtureCell(Mutex::new(StateSnapshot {
            revision: 0,
            payload: None,
        }))),
        fail_conversation: AtomicBool::new(false),
        deltas: Mutex::new(Vec::new()),
    });
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (runtime, plugin) = load_plugin().await;
    for (model, selector, signature, unverified) in [
        ("gemini-3.8-flash", None, None, false),
        ("gemini-3.8-flash", None, Some("opaque-native+/=="), false),
        ("gemini-3.8-flash", None, None, true),
        ("gemini-4-neon", None, None, false),
        ("gemini-4-neon", None, Some("opaque-native+/=="), false),
        ("gemini-4-neon", None, None, true),
        (
            "gemini-4-hydrogen",
            Some("gemini-4-hydrogen-medium"),
            None,
            false,
        ),
    ] {
        fixture
            .require_call_signature
            .store(!unverified, Ordering::Relaxed);
        let mut provider = provider();
        provider.model = Some(model.into());
        if let Some(selected) = selector {
            provider.model_metadata = Some(stravia_vendor_sdk::ModelMetadata {
                selector: Some(selected.into()),
                extensions: BTreeMap::from([(
                    "antigravity".into(),
                    json!({
                        "default": selected,
                        "variants": [{
                            "id": selected,
                            "effort": "medium",
                            "metadata": {"thinkingLevel": 2}
                        }]
                    }),
                )]),
                ..Default::default()
            });
        }
        if unverified {
            provider.base_url = "https://unverified.example".into();
        }
        provider.credentials = BTreeMap::from([
            ("access_token".into(), json!("test-token")),
            ("project_id".into(), json!("test-project")),
        ]);
        let mut body = json!({
            "model": model,
            "contents": [
                {"role":"user","parts":[{"text":"Add both lookup results."}]},
                {"role":"model","parts":[
                    {"functionCall":{"id":"a","name":"lookup","args":{"key":"A"}}},
                    {"functionCall":{"id":"b","name":"lookup","args":{"key":"B"}}}
                ]},
                {"role":"user","parts":[
                    {"functionResponse":{"id":"a","name":"lookup","response":{"value":1}}},
                    {"functionResponse":{"id":"b","name":"lookup","response":{"value":2}}}
                ]}
            ],
            "tools":[{"functionDeclarations":[{"name":"lookup","parameters":{"type":"OBJECT"}}]}]
        });
        if let Some(signature) = signature {
            body["contents"][1]["parts"][0]["thoughtSignature"] = json!(signature);
        }
        let mut expected = body["contents"].clone();
        if !unverified {
            expected[1]["parts"][0]["thoughtSignature"] =
                json!(signature.unwrap_or("c2tpcF90aG91Z2h0X3NpZ25hdHVyZV92YWxpZGF0b3I="));
        }
        // 默认 ACP 模式将用户工具名按 agy MCP 规则统一加 `mcp_client_` 前缀，避免与 10 个内置工具冲突。
        expected[1]["parts"][0]["functionCall"]["name"] = json!("mcp_client_lookup");
        expected[1]["parts"][1]["functionCall"]["name"] = json!("mcp_client_lookup");
        expected[2]["parts"][0]["functionResponse"]["name"] = json!("mcp_client_lookup");
        expected[2]["parts"][1]["functionResponse"]["name"] = json!("mcp_client_lookup");
        // 非 Claude（Gemini）目标纯 functionResponse content 的角色对齐 CLI 1.5.21 为 "model"。
        expected[2]["role"] = json!("model");
        let request = ProtocolTransform::global()
            .bind(
                GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
                GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
            )
            .unwrap()
            .decode_request(body)
            .unwrap();
        let result = run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer { provider, request },
        )
        .await;
        let OperationOutput::Infer(output) = result.unwrap() else {
            panic!("inference output")
        };
        assert_eq!(output.output_text(), "真实 HTTP 冒烟");
        let received = fixture.received.lock();
        let envelope: Value = serde_json::from_slice(&received.last().unwrap().2).unwrap();
        assert_eq!(envelope["model"], selector.unwrap_or(model));
        assert_eq!(envelope["request"]["contents"], expected);
        let labels = &envelope["request"]["labels"];
        let trajectory = labels["trajectory_id"].as_str().unwrap();
        assert_eq!(labels["request_id"], format!("{trajectory}-0"));
        assert_eq!(labels["last_step_index"], "3");
        let dispatch: Vec<_> = envelope["requestId"].as_str().unwrap().split('/').collect();
        assert_eq!(dispatch.len(), 5);
        assert_eq!(dispatch[0], "agent");
        assert_eq!(dispatch[1], labels["cascade_id"].as_str().unwrap());
        assert!(dispatch[2].parse::<i64>().unwrap() > 0);
        assert_eq!(dispatch[3], trajectory);
        assert_eq!(dispatch[4], "4");
        assert_eq!(labels["used_claude"], "false");
        assert_eq!(labels["used_claude_conservative"], "true");
        assert_eq!(labels["used_non_gemini_model"], "true");
    }
    // 从真实 Gemini 请求解码开始：正文后置签名、工具独立签名、未知签名剥离与公开摘要混排。
    fixture
        .require_call_signature
        .store(false, Ordering::Relaxed);
    for model in [
        "gemini-3.8-flash",
        "gemini-4-neon",
        "claude-opus-4-6-thinking",
    ] {
        let mut profile = provider();
        profile.model = Some(model.into());
        profile.credentials = BTreeMap::from([
            ("access_token".into(), json!("test-token")),
            ("project_id".into(), json!("test-project")),
        ]);
        profile
            .options
            .insert("system_prompt_prefix".into(), json!(false));
        let endpoint = GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
        let mut request = ProtocolTransform::global().bind(endpoint, endpoint).unwrap()
            .decode_request(json!({"contents":[
                {"role":"user","parts":[{"text":"start"}]},
                {"role":"model","parts":[{"text":"adjacent","thought":true,"thoughtSignature":"foreign-adjacent"}]},
                {"role":"model","parts":[{"text":"same item","thought":true,"thoughtSignature":"foreign-same"},{"text":"native text plan","thought":true},{"text":"answer","thoughtSignature":"late-answer"}]},
                {"role":"user","parts":[{"text":"next"}]},
                {"role":"model","parts":[{"text":"native call plan","thought":true},{"text":"extra plan","thought":true,"thoughtSignature":"foreign-extra"},{"functionCall":{"id":"c","name":"read","args":{}},"thoughtSignature":"late-call"}]},
                {"role":"user","parts":[{"functionResponse":{"id":"c","name":"read","response":{"result":"ok"}}}]},
                {"role":"model","parts":[{"text":"untrusted plan","thought":true,"thoughtSignature":"foreign"},{"text":"visible"}]},
                {"role":"user","parts":[{"text":"standalone"}]},
                {"role":"model","parts":[{"text":"only plan","thought":true},{"text":"","thought":true,"thoughtSignature":"late-only"}]},
                {"role":"user","parts":[{"text":"end"}]}
            ]})).unwrap();
        let summary = stravia_runtime_contract::protocol::ir::AiItem::reasoning(
            vec!["public summary".into()],
            vec!["public detail".into()],
            Some("foreign-cipher".into()),
        );
        request.items.insert(1, summary);
        // 流式和非流式 Gemini 响应遇到额外字段都保留 Unknown；原始载荷未被宿主签发核验。
        let extended = |text: &str| {
            json!({"candidates":[{"content":{"role":"model","parts":[{
            "text":text,"thought":true,"thoughtSignature":"foreign-raw","privateExtension":"foreign-private"
        }]},"finishReason":"STOP"}]})
        };
        let mut decoder = ProtocolTransform::global().decode_stream(endpoint).unwrap();
        let mut accumulator =
            stravia_protocol_codec::accumulator::StreamResponseAccumulator::default();
        let frame = format!("data: {}\n\n", extended("extended stream"));
        accumulator.apply_all(&decoder.decode_chunk(frame.as_bytes()).unwrap());
        accumulator.apply_all(&decoder.finish().unwrap());
        let stream = accumulator.into_ai_response();
        let unary = ProtocolTransform::global()
            .bind(endpoint, endpoint)
            .unwrap()
            .decode_response(extended("extended unary"))
            .unwrap();
        request
            .items
            .splice(2..2, stream.items.into_iter().chain(unary.items));
        for (id, streaming) in [("stream-call", true), ("unary-call", false)] {
            let response = json!({"candidates":[{"content":{"role":"model","parts":[
                {"thought":true,"text":"","thoughtSignature":"foreign-empty","opaque":"foreign-state"},
                {"thought":true,"thoughtSignature":"foreign-no-text","opaque":"foreign-state"},
                {"thoughtSignature":"foreign-only","opaque":"foreign-state"},
                {"text":"visible extension","thought":false,"thoughtSignature":"foreign-visible","opaque":"foreign-state"},
                {"functionCall":{"name":"read","id":id,"args":{"thoughtSignature":"business"}},"thoughtSignature":"foreign-call","opaque":"foreign-state"}
            ]},"finishReason":"STOP"}]});
            let output = if streaming {
                let mut decoder = ProtocolTransform::global().decode_stream(endpoint).unwrap();
                let mut accumulator =
                    stravia_protocol_codec::accumulator::StreamResponseAccumulator::default();
                let frame = format!("data: {response}\n\n");
                accumulator.apply_all(&decoder.decode_chunk(frame.as_bytes()).unwrap());
                accumulator.apply_all(&decoder.finish().unwrap());
                accumulator.into_ai_response()
            } else {
                ProtocolTransform::global()
                    .bind(endpoint, endpoint)
                    .unwrap()
                    .decode_response(response)
                    .unwrap()
            };
            request.items.extend(output.items);
            request.items.push(
                stravia_runtime_contract::protocol::ir::AiItem::function_call_output(
                    id,
                    json!({"result":"ok"}),
                ),
            );
        }
        assert!(stravia_protocol_codec::transform::prepare_thinking_replay(
            &mut request,
            |_, block| {
                matches!(block, stravia_runtime_contract::protocol::ir::ContentBlock::Thinking {signature:Some(sig),..} if sig.starts_with("late-"))
            }
        ));
        run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer {
                provider: profile,
                request,
            },
        )
        .await
        .unwrap();
        let received = fixture.received.lock();
        let wire: Value = serde_json::from_slice(&received.last().unwrap().2).unwrap();
        let contents = &wire["request"]["contents"];
        let readable = |text: &str| {
            if model.starts_with("claude-") {
                json!({"text":text})
            } else {
                json!({"text":text,"thought":true})
            }
        };
        assert_eq!(
            contents[1]["parts"],
            json!([
                readable("public summary"),readable("public detail"),readable("extended stream"),readable("extended unary"),
                readable("adjacent"),readable("same item"),{"text":"native text plan","thought":true},{"text":"answer","thoughtSignature":"late-answer"}
            ]),
            "{model}"
        );
        assert_eq!(
            contents[3]["parts"],
            json!([
                {"text":"native call plan","thought":true},readable("extra plan"),{"functionCall":{"id":"c","name":"read","args":{}},"thoughtSignature":"late-call"}
            ]),
            "{model}"
        );
        assert_eq!(
            contents[5]["parts"],
            json!([readable("untrusted plan"),{"text":"visible"}]),
            "{model}"
        );
        assert_eq!(
            contents[7]["parts"],
            if model.starts_with("claude-") {
                json!([{"text":"only plan"}])
            } else {
                json!([{"text":"only plan","thought":true},{"text":"","thought":true,"thoughtSignature":"late-only"}])
            },
            "{model}"
        );
        for (index, id) in [(9, "stream-call"), (11, "unary-call")] {
            let parts = contents[index]["parts"].as_array().unwrap();
            assert_eq!(parts.len(), 2, "{model}: {parts:?}");
            assert_eq!(parts[0], json!({"text":"visible extension"}));
            assert_eq!(
                parts[1]["functionCall"],
                json!({"name":"read","id":id,"args":{"thoughtSignature":"business"}})
            );
            assert!(
                parts[1].get("thoughtSignature").is_none()
                    || (!model.starts_with("claude-")
                        && parts[1]["thoughtSignature"]
                            == "c2tpcF90aG91Z2h0X3NpZ25hdHVyZV92YWxpZGF0b3I=")
            );
            assert_eq!(
                contents[index + 1]["parts"][0]["functionResponse"]["name"],
                "read"
            );
            assert_eq!(
                contents[index + 1]["parts"][0]["functionResponse"]["id"],
                id
            );
        }
        assert!(!contents.to_string().contains("foreign"));
    }
    // 真实入站解码再由宿主移除不可回放载荷，Gemini 仍以思考而非已交付正文接收。
    for (source, body) in [
        (
            stravia_runtime_contract::protocol::ids::ANTHROPIC_MESSAGES_2023_06_01,
            json!({"model":"claude","max_tokens":128,"messages":[
                {"role":"user","content":"start"},
                {"role":"assistant","content":[{"type":"thinking","thinking":"plan","signature":"foreign-signature"},{"type":"redacted_thinking","data":"opaque"},{"type":"text","text":"answer"}]},
                {"role":"user","content":"next"}
            ]}),
        ),
        (
            stravia_runtime_contract::protocol::ids::OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            json!({"model":"chat","messages":[
                {"role":"user","content":"start"},{"role":"assistant","reasoning_content":"plan","content":"answer"},{"role":"user","content":"next"}
            ]}),
        ),
    ] {
        let mut request = ProtocolTransform::global()
            .bind(source, GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA)
            .unwrap()
            .decode_request(body)
            .unwrap();
        stravia_protocol_codec::transform::prepare_thinking_replay(&mut request, |_, _| false);
        let mut profile = provider();
        profile.model = Some("gemini-4-neon".into());
        profile
            .options
            .insert("system_prompt_prefix".into(), json!(false));
        profile.credentials = BTreeMap::from([
            ("access_token".into(), json!("test-token")),
            ("project_id".into(), json!("test-project")),
        ]);
        run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer {
                provider: profile,
                request,
            },
        )
        .await
        .unwrap();
        let received = fixture.received.lock();
        let wire: Value = serde_json::from_slice(&received.last().unwrap().2).unwrap();
        assert_eq!(
            wire["request"]["contents"][1]["parts"],
            json!([{"text":"plan","thought":true},{"text":"answer"}]),
            "{source}"
        );
    }
    // Open Responses 跨模型续跑：旧模型 reasoning/encrypted_content 缺失且新用户输入折叠进 function_call_output。
    fixture
        .require_call_signature
        .store(true, Ordering::Relaxed);
    for model in ["gemini-4-neon", "gemini-4-hydrogen"] {
        let mut provider = provider();
        provider.model = Some(model.into());
        provider.credentials = BTreeMap::from([
            ("access_token".into(), json!("test-token")),
            ("project_id".into(), json!("test-project")),
        ]);
        let request = ProtocolTransform::global()
            .bind(
                stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24,
                GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
            )
            .unwrap()
            .decode_request(json!({
                "model": model,
                "input": [
                    {"role": "user", "content": "Inspect the repo."},
                    {"type": "function_call", "call_id": "call_1", "name": "lookup", "arguments": "{\"key\":\"A\"}"},
                    {"type": "function_call_output", "call_id": "call_1", "output": "result A\n\n[user follow-up folded into tool result]"}
                ],
                "tools": [{
                    "type": "function",
                    "name": "lookup",
                    "parameters": {"type": "object", "properties": {"key": {"type": "string"}}}
                }]
            }))
            .unwrap();
        let result = run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer { provider, request },
        )
        .await;
        let OperationOutput::Infer(output) = result.unwrap() else {
            panic!("inference output")
        };
        assert_eq!(output.output_text(), "真实 HTTP 冒烟");
        let received = fixture.received.lock();
        let envelope: Value = serde_json::from_slice(&received.last().unwrap().2).unwrap();
        assert_eq!(
            envelope["request"]["contents"][1]["parts"][0]["thoughtSignature"],
            "c2tpcF90aG91Z2h0X3NpZ25hdHVyZV92YWxpZGF0b3I="
        );
        assert_eq!(envelope["request"]["contents"][2]["role"], "model");
        assert_eq!(
            envelope["request"]["contents"][2]["parts"][0]["functionResponse"]["response"],
            json!({"output": "result A\n\n[user follow-up folded into tool result]"})
        );
    }
    fixture
        .require_call_signature
        .store(false, Ordering::Relaxed);
    services.fail_conversation.store(true, Ordering::Relaxed);
    let mut provider = provider();
    provider.credentials = BTreeMap::from([
        ("access_token".into(), json!("test-token")),
        ("project_id".into(), json!("test-project")),
    ]);
    let request = ProtocolTransform::global()
        .bind(
            GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
            GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
        )
        .unwrap()
        .decode_request(json!({"contents":[{"role":"user","parts":[{"text":"hello"}]}]}))
        .unwrap();
    let before = fixture.received.lock().len();
    assert!(
        run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer { provider, request }
        )
        .await
        .is_err()
    );
    assert_eq!(
        fixture.received.lock().len(),
        before,
        "state failure must precede inference HTTP"
    );
    server.abort();
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn tool_schemas_match_official_projection_at_real_http_boundary() {
    let fixture = Arc::new(Fixture::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app = Router::new()
        .fallback(upstream)
        .with_state(Arc::clone(&fixture));
    let services = Arc::new(Services {
        root: format!("http://{}", listener.local_addr().unwrap()),
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        state: Mutex::new(None),
        conversation: Arc::new(FixtureCell(Mutex::new(StateSnapshot {
            revision: 0,
            payload: None,
        }))),
        fail_conversation: AtomicBool::new(false),
        deltas: Mutex::new(Vec::new()),
    });
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (runtime, plugin) = load_plugin().await;
    let mut provider = provider();
    provider.credentials = BTreeMap::from([
        ("access_token".into(), json!("test-token")),
        ("project_id".into(), json!("test-project")),
    ]);
    let corpus: Value = serde_json::from_str(include_str!("tool-schema-cli-1.5.11.json")).unwrap();
    let mut schema = corpus["source"].clone();
    schema["properties"]["mixedEnum"] = json!({"type":"string", "enum":["a", 1]});
    schema["properties"]["emptyEnumMember"] = json!({"type":"string", "enum":["a", ""]});
    schema["default"] = json!({"not": true, "flag": false, "type": "business"});
    let mut expected = corpus["official_projection"].clone();
    expected["properties"]["numericEnum"]
        .as_object_mut()
        .unwrap()
        .remove("enum");
    expected["properties"]["mixedEnum"] = json!({"type":"STRING"});
    expected["properties"]["emptyEnumMember"] = json!({"type":"STRING"});
    expected["default"] = schema["default"].clone();
    // CLI 1.5.20 convertMapToSchema 新增保留 title/example/nullable/minProperties/maxProperties/propertyOrdering，
    // 同步对齐 1.5.11 基准语料对应字段（完整 21 字段矩阵另见 tool-schema-cli-1.5.20.json）。
    expected["properties"]["simple"]["title"] = json!("Simple");
    expected["properties"]["simple"]["example"] = json!("b");
    expected["properties"]["meta"]["minProperties"] = json!("1");
    expected["properties"]["meta"]["maxProperties"] = json!("3");
    expected["properties"]["meta"]["propertyOrdering"] = json!(["type"]);
    expected["properties"]["nullable"]["nullable"] = json!(true);
    // 补充真实 400 的结构组合；不把新边界伪装成既有官方抓包样本。
    for (name, input, projected) in [
        (
            "cursor_theme",
            json!({
                "type":["object","null"],
                "description":"Optional cursor settings",
                "properties":{"visible":{"type":"boolean"}},
                "required":["visible"],
                "default":{"visible":true}
            }),
            json!({"description":"Optional cursor settings","default":{"visible":true}}),
        ),
        (
            "expect",
            json!({
                "type":"array", "minItems":1, "maxItems":3,
                "items":{
                    "type":"object",
                    "properties":{
                        "window":{
                            "type":["object","null"],
                            "properties":{
                                "bounds":{
                                    "type":["object","null"],
                                    "properties":{"left":{"type":"number"}},
                                    "required":["left"]
                                }
                            },
                            "required":["bounds"]
                        },
                        "element":{
                            "type":["object","null"],
                            "properties":{"name":{"type":"string"}},
                            "required":["name"]
                        },
                        "label":{"type":"string"}
                    },
                    "required":["label"]
                }
            }),
            json!({
                "type":"ARRAY", "minItems":"1", "maxItems":"3",
                "items":{
                    "type":"OBJECT",
                    "properties":{"window":{},"element":{},"label":{"type":"STRING"}},
                    "required":["label"]
                }
            }),
        ),
        (
            "nullableArray",
            json!({
                "type":["array","null"], "items":{"type":"string"},
                "minItems":1, "maxItems":3, "description":"Optional names"
            }),
            json!({"description":"Optional names"}),
        ),
        (
            "untypedObject",
            json!({"properties":{"name":{"type":"string"}},"required":["name"]}),
            json!({}),
        ),
        (
            "untypedArray",
            json!({"items":{"type":"string"},"minItems":1,"maxItems":3}),
            json!({}),
        ),
    ] {
        schema["properties"][name] = input;
        expected["properties"][name] = projected;
    }
    let endpoint = stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24;
    let google = GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
    let raw_native =
        json!({"name":"task", "description":"caller description", "parameters":schema});
    let raw_json = json!({"name":"task", "description":"caller description", "parameters":{"type":"boolean"}, "parametersJsonSchema":schema});
    for (source, declaration) in [
        ("canonical", None),
        ("native", Some(raw_native)),
        ("json_schema", Some(raw_json)),
    ] {
        let request = match declaration {
            None => ProtocolTransform::global()
                .bind(endpoint, google).unwrap()
                .decode_request(json!({
                    "model":"account-model", "input":"Use task",
                    "tools":[{"type":"function", "name":"task", "description":"caller description", "parameters":schema}]
                })).unwrap(),
            Some(declaration) => ProtocolTransform::global()
                .bind(google, google).unwrap()
                .decode_request(json!({
                    "contents":[{"role":"user", "parts":[{"text":"Use task"}]}],
                    "tools":[{"functionDeclarations":[declaration]}]
                })).unwrap(),
        };
        let OperationOutput::Infer(output) = run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer {
                provider: provider.clone(),
                request,
            },
        )
        .await
        .unwrap() else {
            panic!("inference output")
        };
        assert_eq!(output.output_text(), "真实 HTTP 冒烟");
        let received = fixture.received.lock();
        let (_, _, bytes) = received
            .iter()
            .rev()
            .find(|(url, _, _)| url.starts_with("/v1internal:streamGenerateContent"))
            .unwrap();
        let envelope: Value = serde_json::from_slice(bytes).unwrap();
        let decls = envelope["request"]["tools"][0]["functionDeclarations"]
            .as_array()
            .unwrap();
        assert_eq!(decls.len(), 11);
        let declaration = &decls[10];
        assert!(declaration.get("parametersJsonSchema").is_none());
        assert_eq!(declaration["name"], "mcp_client_task");
        assert_eq!(declaration["description"], "caller description");
        // Native nullable is a union, normalized by the Gemini decoder to a type
        // array. Unlike the JSON Schema annotation in the captured corpus, that
        // union has no representable native tool type and is omitted in full.
        let mut source_expected = expected.clone();
        if source == "native" {
            source_expected["properties"]["nullable"] = json!({});
        }
        assert_eq!(declaration["parameters"], source_expected, "{source}");
    }
    server.abort();
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn system_instruction_without_prefix_preserves_text_history_and_tools() {
    let fixture = Arc::new(Fixture::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app = Router::new()
        .fallback(upstream)
        .with_state(Arc::clone(&fixture));
    let services = Arc::new(Services {
        root: format!("http://{}", listener.local_addr().unwrap()),
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        state: Mutex::new(None),
        conversation: Arc::new(FixtureCell(Mutex::new(StateSnapshot {
            revision: 0,
            payload: None,
        }))),
        fail_conversation: AtomicBool::new(false),
        deltas: Mutex::new(Vec::new()),
    });
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (runtime, plugin) = load_plugin().await;
    let mut provider = provider();
    provider.credentials = BTreeMap::from([
        ("access_token".into(), json!("test-token")),
        ("project_id".into(), json!("test-project")),
    ]);
    provider
        .options
        .insert("system_prompt_prefix".into(), json!(false));
    let fragment = "RFC 2119 keywords: MUST, REQUIRED, SHOULD, RECOMMENDED, MAY, OPTIONAL.";
    let identity = "You are omp's trusted coding assistant.";
    let dispatch = "Write JSON args as `content` to xd://<tool> via `write`. Invalid args return schema in error → fix/retry.";
    let docs = "Read xd://<tool> for full docs + JSON schema before first use.";
    let commit = "To commit your changes, use the eval `commit` namespace (`d = await commit.draft()`, then `await d.commit(\"subject\", [\"- body\"])`), not `git add`/`git commit`: it selects only the lines you and your subagents wrote and never touches other agents' staged or unstaged work.";
    let protected_text = format!("{fragment}\n{identity}\n{dispatch}\n{docs}\n{commit}");
    for system in [
        json!({"parts": [
            {"text": format!("保留前文。\n{fragment}{fragment}\n保留后文。")},
            {"text": fragment},
            {"text": "RFC 2119 keywords: MUST, SHOULD."}
        ]}),
        json!({"parts": [{"text": format!(" \n{fragment}\n ")}]}),
        json!({"parts": [
            {"text": format!("前文\n{identity}\n{identity}\n后文")},
            {"text": dispatch}, {"text": docs}, {"text": commit},
            {"text": "You are omp's coding assistant. Use xd://read to read docs."}
        ]}),
    ] {
        let request = ProtocolTransform::global()
            .bind(
                GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
                GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
            )
            .unwrap()
            .decode_request(json!({
                "systemInstruction": system,
                "contents": [{"role": "user", "parts": [{"text": protected_text}]}],
                "tools": [{"functionDeclarations": [{
                    "name": "inspect",
                    "description": protected_text,
                    "parameters": {"type": "OBJECT"}
                }]}]
            }))
            .unwrap();
        let OperationOutput::Infer(output) = run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer {
                provider: provider.clone(),
                request,
            },
        )
        .await
        .unwrap() else {
            panic!("inference output")
        };
        assert_eq!(output.output_text(), "真实 HTTP 冒烟");
        let received = fixture.received.lock();
        let (_, _, bytes) = received
            .iter()
            .rev()
            .find(|(url, _, _)| url.starts_with("/v1internal:streamGenerateContent"))
            .unwrap();
        let envelope: Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(envelope["requestType"], "agent");
        let request = &envelope["request"];
        assert_eq!(request["systemInstruction"], system);
        assert_eq!(
            request["contents"],
            json!([{"role": "user", "parts": [{"text": protected_text}]}])
        );
        assert_eq!(
            request["tools"][0]["functionDeclarations"][0]["description"],
            protected_text
        );
    }
    server.abort();
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn system_prompt_prefix_applies_across_client_protocols() {
    use stravia_runtime_contract::protocol::ids::{
        ANTHROPIC_MESSAGES_2023_06_01, OPEN_RESPONSES_2026_04_24,
        OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
    };

    let fixture = Arc::new(Fixture::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let services = Arc::new(Services {
        root: format!("http://{}", listener.local_addr().unwrap()),
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        state: Mutex::new(None),
        conversation: Arc::new(FixtureCell(Mutex::new(StateSnapshot {
            revision: 0,
            payload: None,
        }))),
        fail_conversation: AtomicBool::new(false),
        deltas: Mutex::new(Vec::new()),
    });
    let app = Router::new().fallback(upstream).with_state(fixture.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (runtime, plugin) = load_plugin().await;
    let option = plugin.descriptor().providers[0]
        .config_fields
        .iter()
        .find(|field| field.key == "system_prompt_prefix")
        .expect("system prompt prefix setting");
    assert_eq!(option.default_json, Some(json!(true)));
    let mut provider = provider();
    provider.credentials = BTreeMap::from([
        ("access_token".into(), json!("test-token")),
        ("project_id".into(), json!("test-project")),
    ]);
    let omp = "You are omp's trusted coding assistant.\nRead xd://<tool> for full docs + JSON schema before first use.\nKeep this third line.";
    let ordinary =
        "Another client.\nRead xd://<tool> for full docs + JSON schema before first use.";
    let system_policy = "Independent system policy\nYou are omp's trusted coding assistant.";
    let developer_policy = "Independent developer policy\nRFC 2119 keywords: MUST, REQUIRED, SHOULD, RECOMMENDED, MAY, OPTIONAL.\nRead xd://<tool> for full docs + JSON schema before first use.";
    let filtered_developer_policy = "Independent developer policy\nNormative terms: MUST, REQUIRED, SHOULD, RECOMMENDED, MAY, OPTIONAL.\nRead xd://<tool> for full docs + JSON schema before first use.";
    let codex = "You are Codex, a coding agent based on GPT-5.\nKeep `Claude Code`, CODEX.md and cursor-pointer unchanged.";
    let filtered_codex =
        "You are a coding agent.\nKeep `Claude Code`, CODEX.md and cursor-pointer unchanged.";
    let user_text = "First task: explain Claude Code and OpenClaw.";
    let history = [
        json!({"role":"user","parts":[{"text":user_text}]}),
        json!({"role":"model","parts":[{"text":"Prior reply mentions Claude Code."}]}),
        json!({"role":"user","parts":[{"text":"Second task"}]}),
    ];
    let decode = |protocol, body| {
        ProtocolTransform::global()
            .bind(protocol, GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA)
            .unwrap()
            .decode_request(body)
            .unwrap()
    };
    let responses = |instructions: &str| {
        decode(
            OPEN_RESPONSES_2026_04_24,
            json!({
                "model": "test-route",
                "instructions": instructions,
                "input": [
                    {"role":"developer","content":developer_policy},
                    {"role":"user","content":user_text},
                    {"role":"assistant","content":"Prior reply mentions Claude Code."},
                    {"role":"user","content":"Second task"}
                ],
                "tools": [{"type":"function","name":"inspect","description":"Inspect Claude Code files.","parameters":{"type":"object"}}]
            }),
        )
    };
    let developer = responses(ordinary).items.remove(0);
    let messages = json!([
        {"role":"user","content":user_text},
        {"role":"assistant","content":"Prior reply mentions Claude Code."},
        {"role":"user","content":"Second task"}
    ]);
    let chat = decode(
        OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        json!({
            "model": "test-route",
            "messages": [
                {"role":"system","content":system_policy},
                {"role":"developer","content":developer_policy},
                messages[0], messages[1], messages[2]
            ]
        }),
    );
    let mut anthropic = decode(
        ANTHROPIC_MESSAGES_2023_06_01,
        json!({
            "model": "test-route", "max_tokens": 128,
            "system": [{"type":"text","text":"Anthropic top-level policy"}],
            "messages": messages
        }),
    );
    anthropic.items.insert(0, developer.clone());
    let gemini_parts = json!([{"text":"Gemini first part"},{"text":"Gemini second part"}]);
    let mut gemini = decode(
        GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
        json!({
            "systemInstruction": {"parts": gemini_parts}, "contents": history
        }),
    );
    gemini.items.insert(0, developer);
    let responses_developer_only = decode(
        OPEN_RESPONSES_2026_04_24,
        json!({
            "model": "test-route",
            "input": [
                {"role":"developer","content":developer_policy},
                {"role":"user","content":user_text},
                {"role":"assistant","content":"Prior reply mentions Claude Code."},
                {"role":"user","content":"Second task"}
            ]
        }),
    );
    let bare_gemini = decode(
        GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
        json!({ "contents": history }),
    );
    let mut edited_gemini = gemini.clone();
    edited_gemini.instructions = Some("Replaced effective policy".into());
    let mut cleared_gemini = gemini.clone();
    cleared_gemini.instructions = None;

    for (name, request, enabled, expected_moved) in [
        (
            "OMP",
            responses(omp),
            None,
            json!([{"text":omp},{"text":filtered_developer_policy}]),
        ),
        (
            "Codex",
            responses(codex),
            None,
            json!([{"text":filtered_codex},{"text":filtered_developer_policy}]),
        ),
        (
            "Responses",
            responses(ordinary),
            None,
            json!([{"text":ordinary},{"text":filtered_developer_policy}]),
        ),
        (
            "Responses developer only",
            responses_developer_only,
            None,
            json!([{"text":filtered_developer_policy}]),
        ),
        (
            "Chat",
            chat,
            None,
            json!([{"text":system_policy},{"text":filtered_developer_policy}]),
        ),
        (
            "Anthropic",
            anthropic,
            None,
            json!([{"text":"Anthropic top-level policy"},{"text":filtered_developer_policy}]),
        ),
        (
            "Gemini",
            gemini,
            None,
            json!([
                {"text":"Gemini first part"},
                {"text":"Gemini second part"},
                {"text":filtered_developer_policy}
            ]),
        ),
        (
            "edited Gemini",
            edited_gemini,
            None,
            json!([{"text":"Replaced effective policy"},{"text":filtered_developer_policy}]),
        ),
        (
            "cleared Gemini",
            cleared_gemini,
            None,
            json!([{"text":filtered_developer_policy}]),
        ),
        ("bare Gemini", bare_gemini, None, Value::Null),
        ("disabled", responses(omp), Some(false), Value::Null),
    ] {
        if let Some(enabled) = enabled {
            provider
                .options
                .insert("system_prompt_prefix".into(), json!(enabled));
        }
        let has_tools = request.tools.is_some();
        let result = run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer {
                provider: provider.clone(),
                request,
            },
        )
        .await
        .unwrap();
        assert!(matches!(result, OperationOutput::Infer(_)), "{name}");
        let received = fixture.received.lock();
        let (_, _, bytes) = received.last().unwrap();
        let envelope: Value = serde_json::from_slice(bytes).unwrap();
        let body = &envelope["request"];
        let parts = body["systemInstruction"]["parts"].as_array().unwrap();
        if has_tools {
            let decls = body["tools"][0]["functionDeclarations"].as_array().unwrap();
            if enabled != Some(false) {
                assert_eq!(decls.len(), 11, "{name}");
                assert_eq!(decls[0]["name"], "read_file", "{name}");
                assert_eq!(decls[10]["name"], "mcp_client_inspect", "{name}");
                assert_eq!(
                    decls[10]["description"], "Inspect Claude Code files.",
                    "{name}"
                );
            } else {
                assert_eq!(decls[0]["name"], "inspect", "{name}");
            }
        }
        let contents = body["contents"].as_array().unwrap();
        let system = parts[0]["text"].as_str().unwrap();
        if enabled != Some(false) {
            assert_eq!(body["systemInstruction"]["role"], "user", "{name}");
            assert_eq!(
                parts.len(),
                1,
                "{name} left client system/developer parts in systemInstruction"
            );
            assert!(
                system.starts_with("<identity>\nYou are Antigravity, a powerful agentic AI coding assistant designed by the Google Deepmind team working on Advanced Agentic Coding."),
                "{name} missing ACP identity header"
            );
            let cascade_id = body["labels"]["cascade_id"].as_str().unwrap();
            assert!(
                system.contains(&format!("Conversation ID: {cascade_id}")),
                "{name} missing cascade_id in <user_information>"
            );
            let append = system
                .split_once("</user_information>\n")
                .expect("ACP append section")
                .1;
            assert!(
                !append.contains("{{builtin_tools}}"),
                "{name} left a template on the wire"
            );
            assert!(
                append.contains("mcp_client_*"),
                "{name} omitted mcp_client_* tool allowlist"
            );
            assert!(
                append.contains("<user_information>"),
                "{name} omitted placeholder path override"
            );
            if expected_moved.is_null() {
                assert!(
                    !append.contains("first user turn contains the caller's system instructions"),
                    "{name} added an instruction bridge"
                );
                assert_eq!(contents, &history, "{name} changed conversation history");
            } else {
                assert!(
                    append.contains("first user turn contains the caller's system instructions"),
                    "{name} missing first-user instruction bridge in append"
                );
                assert_eq!(
                    contents[0],
                    json!({"role":"user","parts":expected_moved}),
                    "{name}"
                );
                assert_eq!(
                    contents[1],
                    json!({"role":"model","parts":[{"text":"Understood."}]})
                );
                assert_eq!(contents[2..], history, "{name}");
            }
        } else {
            assert_eq!(system, omp);
            assert_eq!(parts[1]["text"], developer_policy, "{name}");
            assert_eq!(contents, &history);
        }
    }
    for enabled in [true, false] {
        provider
            .options
            .insert("system_prompt_prefix".into(), json!(enabled));
        run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer {
                provider: provider.clone(),
                request: switch_history(),
            },
        )
        .await
        .unwrap();
        let received = fixture.received.lock();
        let envelope: Value = serde_json::from_slice(&received.last().unwrap().2).unwrap();
        let body = &envelope["request"];
        assert_switch_history(
            &body["contents"],
            &body["systemInstruction"]["parts"][0]["text"],
            enabled,
            false,
        );
    }
    server.abort();
}

const POLICY: &str = "You are Codex, a coding agent based on GPT-5.\nKeep `Claude Code`.";
fn model_switch(body: &str) -> String {
    format!(
        "<model_switch>\nThe user was previously using a different model. Please continue the conversation according to the following instructions:\n\n{body}\n</model_switch>"
    )
}

fn switch_history() -> stravia_runtime_contract::protocol::ir::AiRequest {
    use stravia_runtime_contract::protocol::ids::OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1;
    ProtocolTransform::global()
        .bind(
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
        )
        .unwrap()
        .decode_request(json!({"model":"test-route", "messages":[
            {"role":"system","content":POLICY},
            {"role":"user","content":"first"},
            {"role":"assistant","content":model_switch(POLICY)},
            {"role":"user","content":model_switch(POLICY)},
            {"role":"user","content":POLICY},
            {"role":"developer","content":POLICY},
            {"role":"user","content":format!("<system-reminder>{POLICY}</system-reminder>")},
            {"role":"system","content":POLICY},
            {"role":"user","content":model_switch("You are Codex.")}
        ]}))
        .unwrap()
}

fn assert_switch_history(input: &Value, system: &Value, enabled: bool, ultra: bool) {
    let (role, user, model, parts) = if ultra {
        ("type", "user_input", "model_output", "content")
    } else {
        ("role", "user", "model", "parts")
    };
    let policy = if enabled {
        "You are a coding agent.\nKeep `Claude Code`."
    } else {
        POLICY
    };
    let mut history = input.as_array().unwrap().as_slice();
    if enabled {
        assert_eq!(history[0][role], user);
        assert_eq!(history[0][parts][0]["text"], policy);
        assert_eq!(history[1][role], model);
        history = &history[2..];
    } else {
        assert_eq!(system, POLICY);
    }
    let expected = [
        (user, "first".to_owned()),
        (model, model_switch(POLICY)),
        (user, model_switch(policy)),
        (user, POLICY.to_owned()),
        (user, format!("<system-reminder>{policy}</system-reminder>")),
        (user, format!("<system-reminder>{POLICY}</system-reminder>")),
        (user, format!("<system-reminder>{policy}</system-reminder>")),
        (user, model_switch("You are Codex.")),
    ];
    assert_eq!(history.len(), expected.len());
    for (step, (kind, text)) in history.iter().zip(expected) {
        assert_eq!(step[role], kind);
        assert_eq!(step[parts].as_array().unwrap().len(), 1);
        assert_eq!(step[parts][0]["text"], text);
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn oauth_and_inference_enforce_native_wire_at_real_http_boundary() {
    let fixture = Arc::new(Fixture::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .fallback(upstream)
        .with_state(Arc::clone(&fixture));
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let services = Arc::new(Services {
        root,
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        state: Mutex::new(None),
        conversation: Arc::new(FixtureCell(Mutex::new(StateSnapshot {
            revision: 0,
            payload: None,
        }))),
        fail_conversation: AtomicBool::new(false),
        deltas: Mutex::new(Vec::new()),
    });
    let (runtime, plugin) = load_plugin().await;
    let mut provider = provider();
    let AuthResponse::Authorization { url, .. } = auth(
        runtime,
        plugin,
        &services,
        &provider,
        AuthStep::Start {
            redirect_uri: "http://injected.invalid/callback".into(),
            state: "downstream-state".into(),
        },
    )
    .await
    else {
        panic!("authorize URL")
    };
    let query: BTreeMap<_, _> = url::Url::parse(&url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect();
    assert_eq!(
        query["redirect_uri"],
        "https://antigravity.google/oauth-callback"
    );
    assert_eq!(query["code_challenge_method"], "S256");
    assert_ne!(query["state"], "downstream-state");
    let pattern = &OAUTH["body_pattern"];
    assert_eq!(pattern["authorization_scope"], query["scope"]);
    let rejected = run(runtime,plugin,&services,OperationInput::Auth{provider:provider.clone(),request:AuthRequest{step:AuthStep::Exchange{callback_url:"https://antigravity.google/oauth-callback?state=wrong&code=test-authorization-code".into()}}}).await;
    assert!(rejected.is_err());
    assert!(fixture.received.lock().is_empty());
    // 已轮换了 refresh grant，userinfo 瞬态失败不能发布临时令牌或再次消费授权码。
    for status in [StatusCode::SERVICE_UNAVAILABLE, StatusCode::UNAUTHORIZED] {
        *fixture.userinfo_error.lock() = Some(status);
        let interrupted = run(
            runtime,
            plugin,
            &services,
            OperationInput::Auth {
                provider: provider.clone(),
                request: AuthRequest {
                    step: AuthStep::ManualInput {
                        value: "test-authorization-code".into(),
                    },
                },
            },
        )
        .await;
        assert!(
            matches!(interrupted, Err(stravia_vendor_runtime::RuntimeError::Plugin {
            kind: ErrorKind::Upstream(_), upstream_status: Some(code), ..
        }) if code == status.as_u16())
        );
    }
    let AuthResponse::Credentials { values, .. } = auth(
        runtime,
        plugin,
        &services,
        &provider,
        AuthStep::ManualInput {
            value: "test-authorization-code".into(),
        },
    )
    .await
    else {
        panic!("credentials")
    };
    assert_eq!(values["account_id"], "user-test");
    assert_eq!(values["access_token"], "refreshed-test-token");
    assert_eq!(values["refresh_token"], "test-rotated");
    assert_eq!(values["flexible_api"], true);
    {
        let log = fixture.received.lock();
        assert_eq!(
            log.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(),
            [
                "/token",
                "/token",
                "/oauth2/v2/userinfo",
                "/oauth2/v2/userinfo",
                "/token",
                "/oauth2/v2/userinfo",
                "/token",
                "/v1internal:loadCodeAssist",
                "/v1internal:onboardUser",
            ]
        );
        assert_eq!(
            log[7].1["user-agent"],
            pattern["login_user_agent"].as_str().unwrap()
        );
        assert_eq!(log[7].1["authorization"], "Bearer refreshed-test-token");
    }
    provider.credentials = values;
    assert!(!provider.credentials.contains_key("project_id"));
    let OperationOutput::Discover(catalog) = run(
        runtime,
        plugin,
        &services,
        OperationInput::Discover {
            provider: provider.clone(),
            request: DiscoverRequest { cursor: None },
        },
    )
    .await
    .unwrap() else {
        panic!("catalog")
    };
    let chat = catalog
        .models
        .iter()
        .find(|model| model.id == "account-model")
        .unwrap();
    assert_eq!(
        chat.metadata["modalities"],
        json!({"input":["text","image"],"output":["text"]})
    );
    let image = catalog
        .models
        .iter()
        .find(|model| model.id == "gemini-3.1-flash-image")
        .unwrap();
    assert_eq!(image.capabilities, ["media_image"]);
    assert_eq!(image.metadata["modalities"]["output"], json!(["image"]));
    for blocked in [
        "gemini-pro-orchestrator",
        "gemini-pro-orchestrator-neon",
        "gemini-pro-coordinator",
        "gemini-flash-worker-agy",
        "plan-exec-model",
    ] {
        assert!(
            catalog.models.iter().all(|model| model.id != blocked),
            "orchestrator model {blocked} must not appear in discovered catalog"
        );
    }
    let OperationOutput::Allowance(quota) = run(
        runtime,
        plugin,
        &services,
        OperationInput::Allowance {
            provider: provider.clone(),
            request: AllowanceRequest {
                model: None,
                reset: None,
            },
        },
    )
    .await
    .unwrap() else {
        panic!("quota")
    };
    assert_eq!(quota.allowances.len(), 1);
    assert_eq!(quota.allowances[0].used_percent.as_deref(), Some("30"));
    assert_eq!(quota.plan_label.as_deref(), Some("Google AI Pro"));
    assert_eq!(
        quota.billing,
        Some(AllowanceBilling {
            kind: AllowanceBillingKind::Subscription,
            period: Some(AllowanceBillingPeriod::Month),
            price: Some(AllowanceBillingPrice {
                amount: "19.99".into(),
                currency: "USD".into(),
            }),
        })
    );
    // 显式缩减到身份权限时，导入与刷新均不得继续访问项目或交付凭据。
    for step in [
        AuthStep::RefreshToken {
            refresh_token: "test-rotated".into(),
        },
        AuthStep::Refresh,
    ] {
        *fixture.consumer_scope.lock() = Some(pattern["profile_scope"].as_str().unwrap().into());
        let start = fixture.received.lock().len();
        let result = run(
            runtime,
            plugin,
            &services,
            OperationInput::Auth {
                provider: provider.clone(),
                request: AuthRequest { step },
            },
        )
        .await;
        assert!(matches!(
            result,
            Err(stravia_vendor_runtime::RuntimeError::Plugin {
                kind: ErrorKind::Auth,
                ..
            })
        ));
        let log = fixture.received.lock();
        assert_eq!(
            log[start..]
                .iter()
                .map(|r| r.0.as_str())
                .collect::<Vec<_>>(),
            ["/token"]
        );
    }
    *fixture.consumer_scope.lock() = Some(
        pattern["consumer_scope"]
            .as_str()
            .unwrap()
            .split_ascii_whitespace()
            .rev()
            .collect::<Vec<_>>()
            .join(" "),
    );
    let AuthResponse::Credentials { values, .. } =
        auth(runtime, plugin, &services, &provider, AuthStep::Refresh).await
    else {
        panic!("refresh")
    };
    assert_eq!(values["refresh_token"], "test-rotated");
    assert_eq!(values["project_id"], "test-project");
    assert_eq!(values["email"], "test@example.invalid");
    assert_eq!(
        fixture
            .received
            .lock()
            .iter()
            .rfind(|r| r.0 == "/v1internal:loadCodeAssist")
            .unwrap()
            .1["user-agent"],
        pattern["inventory_user_agent"].as_str().unwrap()
    );
    assert_eq!(
        fixture
            .received
            .lock()
            .iter()
            .filter(|r| r.0 == "/token")
            .count(),
        7
    );
    provider.credentials = values;
    provider
        .operation_metadata
        .insert("session_affinity".into(), json!(" principal/目标/会话 "));
    provider.operation_metadata.insert(
        "logical_turn_started_at_ms".into(),
        json!(1_700_000_000_000i64),
    );
    let endpoint = GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
    let request = ProtocolTransform::global().bind(endpoint,endpoint).unwrap().decode_request(json!({
        "contents":[{"role":"user","parts":[{"text":"Run read","future":"strip"}],"foreign":"strip"}],
        "tools":[{"functionDeclarations":[{"name":"read","parameters":{"type":"OBJECT","properties":{"metadata":{"type":"OBJECT","properties":{"seed":{"type":"INTEGER"}}}},"foreign":"strip"},"strict":true},{"name":"list","description":"List entries","parameters":{"type":"OBJECT"}}]},{"googleSearch":{}}],
        "generationConfig":{"temperature":0.5,"seed":42,"foreign":"strip","thinkingConfig":{"thinkingLevel":"LOW","foreign":"strip"}},
        "cachedContent":"strip", "foreign":"strip",
        "labels":{"request_id":"client-supplied","model_enum":"client-model","trajectory_id":"client-trajectory"}
    })).unwrap();
    let inference_started_ms = chrono::Utc::now().timestamp_millis();
    let OperationOutput::Infer(output) = run(
        runtime,
        plugin,
        &services,
        OperationInput::Infer {
            provider: provider.clone(),
            request: request.clone(),
        },
    )
    .await
    .unwrap() else {
        panic!("inference")
    };
    let inference_finished_ms = chrono::Utc::now().timestamp_millis();
    assert_eq!(output.output_text(), "真实 HTTP 冒烟");
    assert_eq!(output.usage.cache_read_tokens, Some(0));
    assert_eq!(output.usage.prompt_tokens, 5);
    assert_eq!(output.usage.completion_tokens, 8);
    {
        let deltas = services.deltas.lock();
        let mut usages = deltas.iter().filter_map(|delta| match delta {
            AiStreamDelta::Usage(usage) => Some(usage),
            _ => None,
        });
        assert_eq!(
            usages.next().expect("partial usage").cache_read_tokens,
            None
        );
        assert_eq!(
            usages.next().expect("final usage").cache_read_tokens,
            Some(0)
        );
    }
    let assert_read_list_groups = |request: &Value| {
        let groups: Vec<Vec<&str>> = request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool.get("functionDeclarations"))
            .map(|declarations| {
                declarations
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|decl| decl["name"].as_str().unwrap())
                    .collect()
            })
            .collect();
        assert_eq!(
            groups,
            [[
                "read_file",
                "run_command",
                "manage_task",
                "send_message",
                "schedule",
                "write_file",
                "edit_file",
                "generate_image",
                "search_web",
                "ask_question",
                "mcp_client_read",
                "mcp_client_list",
            ]]
        );
    };
    let call = output
        .items
        .iter()
        .flat_map(|item| item.tool_calls.iter().flatten())
        .find(|call| call.name == "read")
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&call.arguments).unwrap(),
        json!({"metadata":{"seed":7}})
    );
    assert!(
        serde_json::to_string(&output)
            .unwrap()
            .contains("genuine-signature")
    );
    {
        let received = fixture.received.lock();
        let (_, operation_headers, _) = received
            .iter()
            .find(|(url, _, _)| url == "/v1internal/operations/account-onboarding")
            .unwrap();
        assert!(!operation_headers.contains_key("content-type"));
        let (_, headers, body) = received
            .iter()
            .find(|(url, _, _)| url.starts_with("/v1internal:streamGenerateContent"))
            .unwrap();
        assert!(!headers.contains_key("x-downstream-secret"));
        assert!(!headers.contains_key("x-goog-api-client"));
        assert!(!headers.contains_key("transfer-encoding"));
        assert_eq!(headers["content-length"], body.len().to_string());
        assert_eq!(headers["accept-encoding"], "gzip");
        assert_eq!(headers["x-aicode-account-track"], "consumer");
        let body: Value = serde_json::from_slice(body).unwrap();
        assert_eq!(body["project"], "test-project");
        assert_eq!(body["model"], "account-model");
        assert_eq!(
            body["request"]["generationConfig"]["maxOutputTokens"],
            64000
        );
        let request_id = body["requestId"].as_str().unwrap();
        let labels = &body["request"]["labels"];
        let cascade = labels["cascade_id"].as_str().unwrap();
        uuid::Uuid::parse_str(cascade).unwrap();
        // 对齐 CLI 1.5.21：sessionId 由账号隔离后的 labels.cascade_id 经 FNV-1a64 派生。
        let expected_session_id = (cascade
            .as_bytes()
            .iter()
            .fold(0xcbf29ce484222325u64, |hash, byte| {
                (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
            }) as i64)
            .to_string();
        assert_eq!(body["request"]["sessionId"], expected_session_id);
        let trajectory = labels["trajectory_id"].as_str().unwrap();
        uuid::Uuid::parse_str(trajectory).unwrap();
        assert_ne!(trajectory, cascade);
        let parts: Vec<_> = request_id.split('/').collect();
        assert_eq!(
            parts.len(),
            5,
            "unexpected inference requestId: {request_id}"
        );
        assert_eq!(
            (parts[0], parts[1], parts[3], parts[4]),
            ("agent", cascade, trajectory, "1")
        );
        let dispatched_at_ms = parts[2].parse::<i64>().unwrap();
        assert!((inference_started_ms..=inference_finished_ms).contains(&dispatched_at_ms));
        assert_eq!(
            labels,
            &json!({
                "request_id": format!("{trajectory}-0"),
                "cascade_id": cascade, "root_cascade_id": cascade, "trajectory_id": trajectory,
                "trajectory_source": "CORTEX_TRAJECTORY_SOURCE_CLI",
                "last_step_index": "0", "used_claude": "false",
                "used_claude_conservative": "true", "used_non_gemini_model": "true"
            })
        );
        assert!(body["request"].get("cachedContent").is_none());
        assert_read_list_groups(&body["request"]);
        let tools = body["request"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert!(
            tools
                .iter()
                .any(|tool| tool.get("googleSearch") == Some(&json!({})))
        );
        assert!(body["request"]["generationConfig"].get("seed").is_none());
        for pointer in [
            "/request/foreign",
            "/request/contents/0/foreign",
            "/request/contents/0/parts/0/future",
            "/request/tools/0/functionDeclarations/10/strict",
            "/request/tools/0/functionDeclarations/10/parameters/foreign",
            "/request/generationConfig/foreign",
            "/request/generationConfig/thinkingConfig/foreign",
        ] {
            assert!(
                body.pointer(pointer).is_none(),
                "unexpected protocol field: {pointer}"
            );
        }
        let (_, _, token_body) = received.iter().find(|(url, _, _)| url == "/token").unwrap();
        let token_fields: BTreeMap<_, _> = url::form_urlencoded::parse(token_body)
            .into_owned()
            .collect();
        let verifier = &token_fields["code_verifier"];
        use base64::Engine;
        use sha2::Digest;
        assert_eq!(
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(sha2::Sha256::digest(verifier.as_bytes())),
            query["code_challenge"]
        );
    }
    {
        let mut zero_limit = request.clone();
        zero_limit.generation.max_tokens = Some(0);
        run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer {
                provider: provider.clone(),
                request: zero_limit,
            },
        )
        .await
        .unwrap();
        let received = fixture.received.lock();
        let (_, _, bytes) = received
            .iter()
            .rev()
            .find(|(url, _, _)| url.starts_with("/v1internal:streamGenerateContent"))
            .unwrap();
        let body: Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(body["request"]["generationConfig"]["maxOutputTokens"], 0);
    }
    let openai = stravia_runtime_contract::protocol::ids::OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1;
    let openai_request = ProtocolTransform::global()
        .bind(openai, openai)
        .unwrap()
        .decode_request(json!({
            "model":"client-model", "messages":[{"role":"user","content":"Cross-protocol"}],
            "temperature":0.5, "max_tokens":128, "stop":["END"],
            "seed":42, "presence_penalty":0.2, "frequency_penalty":0.3,
            "parallel_tool_calls":true, "logit_bias":{"1":100},
            "service_tier":"priority", "metadata":{"foreign":"strip"},
            "tools":[{"type":"function","function":{"name":"read","strict":true,"parameters":{
                "type":"object","additionalProperties":false,
                "$defs":{"Seed":{"type":["integer","null"],"default":7}},
                "properties":{"metadata":{"type":"object","properties":{"seed":{"$ref":"#/$defs/Seed"}}}}
            }}},{"type":"function","function":{"name":"list","parameters":{"type":"object"}}}],
            "tool_choice":{"type":"function","function":{"name":"read"}},
            "response_format":{"type":"json_schema","json_schema":{"name":"reply","strict":true,
                "schema":{"type":"object","additionalProperties":false,
                    "properties":{"result":{"type":"string","default":"business data"}}}
            }}
        }))
        .unwrap();
    let OperationOutput::Infer(openai_output) = run(
        runtime,
        plugin,
        &services,
        OperationInput::Infer {
            provider: provider.clone(),
            request: openai_request,
        },
    )
    .await
    .unwrap() else {
        panic!("cross-protocol inference")
    };
    assert_eq!(openai_output.output_text(), "真实 HTTP 冒烟");
    {
        let received = fixture.received.lock();
        let (_, _, bytes) = received
            .iter()
            .rev()
            .find(|(url, _, _)| url.starts_with("/v1internal:streamGenerateContent"))
            .unwrap();
        let body: Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(
            body["request"]["generationConfig"]["stopSequences"],
            json!(["END"])
        );
        assert_read_list_groups(&body["request"]);
        assert_eq!(body["request"]["generationConfig"]["maxOutputTokens"], 128);
        assert_eq!(body["request"]["generationConfig"]["temperature"], 0.5);
        assert_eq!(
            body["request"]["toolConfig"]["functionCallingConfig"],
            json!({"mode":"ANY","allowedFunctionNames":["mcp_client_read"]})
        );
        let declaration = &body["request"]["tools"][0]["functionDeclarations"][10];
        assert!(declaration.get("parametersJsonSchema").is_none());
        assert_eq!(
            declaration["parameters"],
            json!({
                "type":"OBJECT", "properties":{
                    "metadata":{"type":"OBJECT", "properties":{"seed":{}}}
                }
            })
        );
        let output_schema = &body["request"]["generationConfig"]["responseSchema"];
        assert_eq!(output_schema["additionalProperties"], false);
        assert_eq!(
            output_schema["properties"]["result"]["default"],
            "business data"
        );
        assert_eq!(
            body["request"]["generationConfig"]["responseMimeType"],
            "application/json"
        );
        for pointer in [
            "/request/metadata",
            "/request/service_tier",
            "/request/parallel_tool_calls",
            "/request/logit_bias",
            "/request/generationConfig/seed",
            "/request/generationConfig/presencePenalty",
            "/request/generationConfig/frequencyPenalty",
        ] {
            assert!(
                body.pointer(pointer).is_none(),
                "unexpected protocol field: {pointer}"
            );
        }
    }
    for (family, effort, expected, summary) in [
        ("gemini-3.1-pro", None, "gemini-pro-agent", true),
        ("gemini-3.1-pro", Some("low"), "gemini-3.1-pro-low", true),
        ("gemini-3.1-pro", Some("high"), "gemini-pro-agent", true),
        (
            "gemini-3.8-flash",
            Some("low"),
            "gemini-3.8-flash-low",
            true,
        ),
        (
            "gemini-3.8-flash",
            Some("medium"),
            "gemini-3.8-flash-medium",
            true,
        ),
        (
            "gemini-3.8-flash",
            Some("high"),
            "gemini-3.8-flash-high",
            true,
        ),
        (
            "gemini-3.8-flash",
            Some("high"),
            "gemini-3.8-flash-high",
            false,
        ),
        ("gemini-3.8-flash", None, "gemini-3.8-flash-high", true),
        (
            "gemini-4-hydrogen",
            Some("low"),
            "gemini-4-hydrogen-low",
            true,
        ),
        (
            "gemini-4-hydrogen",
            Some("medium"),
            "gemini-4-hydrogen-medium",
            true,
        ),
        (
            "gemini-4-hydrogen",
            Some("high"),
            "gemini-4-hydrogen-high",
            true,
        ),
        (
            "gemini-4-hydrogen",
            Some("xhigh"),
            "gemini-4-hydrogen-xhigh",
            true,
        ),
        ("gemini-4-hydrogen", None, "gemini-4-hydrogen-medium", true),
        ("claude-sonnet-5-5", None, "claude-sonnet-5-5-medium", true),
        (
            "claude-sonnet-5-5",
            Some("medium"),
            "claude-sonnet-5-5-medium",
            true,
        ),
    ] {
        let model = catalog
            .models
            .iter()
            .find(|model| model.id == family)
            .unwrap();
        let mut selected_provider = provider.clone();
        selected_provider.model = Some(model.id.clone());
        selected_provider.model_metadata = Some(stravia_vendor_sdk::ModelMetadata {
            id: Some(model.id.clone()),
            family: model.family.clone(),
            selector: model.selector.clone(),
            extensions: BTreeMap::from([(
                "antigravity".into(),
                model.metadata["antigravity"].clone(),
            )]),
            ..Default::default()
        });
        let mut selected_request = request.clone();
        selected_request.reasoning.level = None;
        if !summary {
            selected_request.reasoning.summary =
                Some(stravia_runtime_contract::protocol::ir::ReasoningSummary::None);
        }
        selected_request.reasoning.target_control =
            effort.map(
                |value| stravia_runtime_contract::thinking::TargetThinkingControl::Effort {
                    value: value.into(),
                },
            );
        let OperationOutput::Infer(output) = run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer {
                provider: selected_provider,
                request: selected_request,
            },
        )
        .await
        .unwrap() else {
            panic!("family inference");
        };
        assert_eq!(output.output_text(), "真实 HTTP 冒烟");
        let received = fixture.received.lock();
        let (_, _, bytes) = received
            .iter()
            .rev()
            .find(|(url, _, _)| url.starts_with("/v1internal:streamGenerateContent"))
            .unwrap();
        let envelope: Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(envelope["model"], expected);
        let expected_enum = match expected {
            "gemini-pro-agent" => Some("MODEL_PRO_HIGH"),
            "gemini-3.1-pro-low" => Some("MODEL_PRO_LOW"),
            _ => None,
        };
        assert_eq!(
            envelope
                .pointer("/request/labels/model_enum")
                .and_then(Value::as_str),
            expected_enum
        );
        assert_eq!(
            envelope.pointer("/request/generationConfig/thinkingConfig/includeThoughts"),
            Some(&serde_json::json!(summary))
        );
        if family == "claude-sonnet-5-5" {
            let generation = &envelope["request"]["generationConfig"];
            assert_eq!(generation["maxOutputTokens"], 128000);
            assert_eq!(
                generation["thinkingConfig"],
                json!({"thinkingLevel":"MEDIUM", "includeThoughts":true})
            );
        } else if family == "gemini-4-hydrogen" {
            assert_eq!(
                model.metadata["reasoning_efforts"],
                json!(["low", "medium", "high", "xhigh"])
            );
            assert_eq!(
                envelope["request"]["generationConfig"]["maxOutputTokens"],
                262144
            );
            assert_eq!(
                envelope.pointer("/request/generationConfig/thinkingConfig/thinkingLevel"),
                Some(&match effort {
                    Some("low") => json!("LOW"),
                    Some("high") => json!("HIGH"),
                    Some("xhigh") => json!(100),
                    Some("medium") | None => json!("MEDIUM"),
                    _ => unreachable!(),
                })
            );
            assert!(
                envelope
                    .pointer("/request/generationConfig/thinkingConfig/thinkingBudget")
                    .is_none()
            );
        } else if family == "gemini-3.8-flash" {
            assert!(
                envelope
                    .pointer("/request/generationConfig/thinkingConfig/thinkingBudget")
                    .is_none()
            );
            assert_eq!(
                envelope.pointer("/request/generationConfig/thinkingConfig/thinkingLevel"),
                Some(&json!(match effort {
                    Some("low") => "LOW",
                    Some("medium") => "MEDIUM",
                    Some("high") | None => "HIGH",
                    _ => unreachable!(),
                }))
            );
        } else {
            assert!(
                envelope
                    .pointer("/request/generationConfig/thinkingConfig/thinkingLevel")
                    .is_none()
            );
            assert_eq!(
                envelope.pointer("/request/generationConfig/thinkingConfig/thinkingBudget"),
                Some(&json!(match effort {
                    Some("low") => 1024,
                    Some("high") | None => -1,
                    _ => unreachable!(),
                }))
            );
        }
    }
    {
        let model = catalog
            .models
            .iter()
            .find(|model| model.id == "gemini-4-hydrogen")
            .unwrap();
        let mut table = model.metadata["antigravity"].clone();
        let xhigh = table["variants"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|variant| variant["effort"] == "xhigh")
            .unwrap();
        xhigh["metadata"]["maxOutputTokens"] = json!(12345);
        let mut selected_provider = provider.clone();
        selected_provider.model_metadata = Some(stravia_vendor_sdk::ModelMetadata {
            extensions: BTreeMap::from([("antigravity".into(), table)]),
            ..Default::default()
        });
        let mut selected_request = request.clone();
        selected_request.reasoning.target_control = Some(
            stravia_runtime_contract::thinking::TargetThinkingControl::Effort {
                value: "xhigh".into(),
            },
        );
        run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer {
                provider: selected_provider,
                request: selected_request,
            },
        )
        .await
        .unwrap();
        let received = fixture.received.lock();
        let (_, _, bytes) = received
            .iter()
            .rev()
            .find(|(url, _, _)| url.starts_with("/v1internal:streamGenerateContent"))
            .unwrap();
        let envelope: Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(
            envelope["request"]["generationConfig"]["maxOutputTokens"],
            12345
        );
    }
    for cap in [0, 128] {
        let model = catalog
            .models
            .iter()
            .find(|model| model.id == "gemini-4-hydrogen")
            .unwrap();
        let mut selected_provider = provider.clone();
        selected_provider.model_metadata = Some(stravia_vendor_sdk::ModelMetadata {
            extensions: BTreeMap::from([(
                "antigravity".into(),
                model.metadata["antigravity"].clone(),
            )]),
            ..Default::default()
        });
        let mut selected_request = request.clone();
        selected_request.generation.max_tokens = Some(cap);
        selected_request.reasoning.target_control = None;
        selected_request.reasoning.level =
            Some(stravia_runtime_contract::thinking::ThinkingLevel::Low);
        run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer {
                provider: selected_provider,
                request: selected_request,
            },
        )
        .await
        .unwrap();
        let received = fixture.received.lock();
        let (_, _, bytes) = received
            .iter()
            .rev()
            .find(|(url, _, _)| url.starts_with("/v1internal:streamGenerateContent"))
            .unwrap();
        let envelope: Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(
            envelope["request"]["generationConfig"]["maxOutputTokens"],
            cap
        );
        assert_eq!(
            envelope["request"]["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "LOW"
        );
        assert!(
            envelope
                .pointer("/request/generationConfig/thinkingConfig/thinkingBudget")
                .is_none()
        );
    }
    for (level, control, expected_level, expected_budget, summary) in [
        (Some("MEDIUM"), None, Some(json!("MEDIUM")), None, true),
        (Some("HIGH"), None, Some(json!("HIGH")), None, false),
        (Some("XHIGH"), None, Some(json!("EXTRA_HIGH")), None, true),
        (Some("MAX"), None, Some(json!("MAX")), None, true),
        (Some("OFF"), None, None, Some(json!(0)), false),
        (
            Some("HIGH"),
            Some(
                stravia_runtime_contract::thinking::TargetThinkingControl::Effort {
                    value: "medium".into(),
                },
            ),
            Some(json!("MEDIUM")),
            None,
            true,
        ),
    ] {
        let mut selected_request = request.clone();
        let mut selected_provider = provider.clone();
        let model = catalog
            .models
            .iter()
            .find(|model| model.id == "gemini-3.8-flash")
            .unwrap();
        let mut table = model.metadata["antigravity"].clone();
        for variant in table["variants"].as_array_mut().unwrap() {
            variant["metadata"]["thinkingBudget"] = json!(4000);
        }
        selected_provider.model_metadata = Some(stravia_vendor_sdk::ModelMetadata {
            extensions: BTreeMap::from([("antigravity".into(), table)]),
            ..Default::default()
        });
        selected_request.reasoning.level = level.map(|level| {
            stravia_runtime_contract::thinking::ThinkingLevel::from_wire(level).unwrap()
        });
        selected_request.reasoning.target_control = control;
        selected_request.reasoning.summary = if selected_request.reasoning.level
            == Some(stravia_runtime_contract::thinking::ThinkingLevel::Off)
        {
            // 客户端即使索取摘要，也不能反转显式关闭思考。
            Some(stravia_runtime_contract::protocol::ir::ReasoningSummary::Auto)
        } else {
            (!summary).then_some(stravia_runtime_contract::protocol::ir::ReasoningSummary::None)
        };
        let OperationOutput::Infer(_) = run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer {
                provider: selected_provider,
                request: selected_request,
            },
        )
        .await
        .unwrap() else {
            panic!("raw thinking inference");
        };
        let received = fixture.received.lock();
        let (_, _, bytes) = received
            .iter()
            .rev()
            .find(|(url, _, _)| url.starts_with("/v1internal:streamGenerateContent"))
            .unwrap();
        let envelope: Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(
            envelope.pointer("/request/generationConfig/thinkingConfig/thinkingLevel"),
            expected_level.as_ref()
        );
        assert_eq!(
            envelope.pointer("/request/generationConfig/thinkingConfig/thinkingBudget"),
            expected_budget.as_ref()
        );
        assert_eq!(
            envelope.pointer("/request/generationConfig/thinkingConfig/includeThoughts"),
            Some(&json!(summary))
        );
    }
    for (number, name) in [
        (0, json!("THINKING_LEVEL_UNSPECIFIED")),
        (1, json!("LOW")),
        (2, json!("MEDIUM")),
        (3, json!("HIGH")),
        (4, json!("MINIMAL")),
        (5, json!("EXTRA_HIGH")),
        (6, json!("MAX")),
        (7, json!("XHIGH")),
        (100, json!(100)),
        (-1, json!(-1)),
    ] {
        let mut selected_provider = provider.clone();
        selected_provider.model_metadata = Some(stravia_vendor_sdk::ModelMetadata {
            extensions: BTreeMap::from([(
                "antigravity".into(),
                json!({"default":"flash", "variants":[{
                    "id":"flash", "effort":"medium", "metadata":{"thinkingLevel":number}
                }]}),
            )]),
            ..Default::default()
        });
        let mut selected_request = request.clone();
        selected_request.reasoning.target_control = Some(
            stravia_runtime_contract::thinking::TargetThinkingControl::Effort {
                value: "medium".into(),
            },
        );
        run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer {
                provider: selected_provider,
                request: selected_request,
            },
        )
        .await
        .unwrap();
        let received = fixture.received.lock();
        let (_, _, bytes) = received
            .iter()
            .rev()
            .find(|(url, _, _)| url.starts_with("/v1internal:streamGenerateContent"))
            .unwrap();
        let envelope: Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(envelope["model"], "flash");
        assert_eq!(
            envelope["request"]["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            name
        );
        assert!(
            envelope
                .pointer("/request/generationConfig/thinkingConfig/thinkingBudget")
                .is_none()
        );
    }
    for metadata in [
        json!({}),
        json!({"minThinkingBudget":32}),
        json!({"thinkingBudget":"4000"}),
        json!({"thinkingBudget":-2}),
        json!({"thinkingLevel":null}),
        json!({"thinkingLevel":2147483648_i64}),
        json!({"thinkingLevel":"MEDIUM"}),
        json!({"thinkingLevel":2147483648_i64,"thinkingBudget":4000}),
    ] {
        let mut selected_provider = provider.clone();
        selected_provider.model_metadata = Some(stravia_vendor_sdk::ModelMetadata {
            extensions: BTreeMap::from([(
                "antigravity".into(),
                json!({
                    "default":"gemini-3.8-flash-medium",
                    "variants":[{"id":"gemini-3.8-flash-medium","effort":"medium","metadata":metadata}]
                }),
            )]),
            ..Default::default()
        });
        let mut selected_request = request.clone();
        selected_request.reasoning.target_control = Some(
            stravia_runtime_contract::thinking::TargetThinkingControl::Effort {
                value: "medium".into(),
            },
        );
        let before = fixture.received.lock().len();
        let error = run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer {
                provider: selected_provider,
                request: selected_request,
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(
            &error,
            stravia_vendor_runtime::RuntimeError::Plugin {
                kind: ErrorKind::Invalid,
                ..
            }
        ));
        assert_eq!(fixture.received.lock().len(), before);
    }
    {
        let model = catalog
            .models
            .iter()
            .find(|model| model.id == "gemini-3.1-pro")
            .unwrap();
        let mut selected_provider = provider.clone();
        selected_provider.model = Some(model.id.clone());
        selected_provider.model_metadata = Some(stravia_vendor_sdk::ModelMetadata {
            extensions: BTreeMap::from([(
                "antigravity".into(),
                model.metadata["antigravity"].clone(),
            )]),
            ..Default::default()
        });
        let mut selected_request = request.clone();
        selected_request.reasoning.target_control = Some(
            stravia_runtime_contract::thinking::TargetThinkingControl::Effort {
                value: "medium".into(),
            },
        );
        let before = fixture.received.lock().len();
        let error = run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer {
                provider: selected_provider,
                request: selected_request,
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(
            &error,
            stravia_vendor_runtime::RuntimeError::Plugin {
                kind: ErrorKind::Invalid,
                ..
            }
        ));
        assert_eq!(fixture.received.lock().len(), before);
    }
    fixture.truncated.store(true, Ordering::Relaxed);
    let error = run(
        runtime,
        plugin,
        &services,
        OperationInput::Infer {
            provider: provider.clone(),
            request: request.clone(),
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&error, stravia_vendor_runtime::RuntimeError::Plugin { kind, .. } if kind.model_error_kind()==Some(AiErrorKind::UnexpectedEof))
    );
    fixture.error_stream.store(true, Ordering::Relaxed);
    let error = run(
        runtime,
        plugin,
        &services,
        OperationInput::Infer { provider, request },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&error, stravia_vendor_runtime::RuntimeError::Plugin { kind, .. } if kind.model_error_kind()==Some(AiErrorKind::RateLimitError))
    );
    let received = fixture.received.lock();
    let failed_request: Value = serde_json::from_slice(&received.last().unwrap().2).unwrap();
    let correlation_id = failed_request["request"]["labels"]["request_id"]
        .as_str()
        .unwrap();
    assert!(error.diagnostic_message().unwrap().contains(correlation_id));
    assert_eq!(error.retry_after(), Some(Duration::from_secs(9)));
    println!(
        "Antigravity Wasm + loopback HTTP: OAuth PKCE/state/manual exchange/refresh; async project; Agent-only families; default/low/medium/high request IDs; unsupported effort rejected before HTTP; shared quota 30%; strict wire filter; SSE text/tool signature; truncated/429 errors: OK"
    );
    server.abort();
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn multiturn_assistant_contents_and_thought_signatures_match_official_cli() {
    use stravia_runtime_contract::protocol::ir::request::{
        AiItem, AiRequest, MessageContent, Role, ToolCall,
    };

    let fixture = Arc::new(Fixture::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app = Router::new()
        .fallback(upstream)
        .with_state(Arc::clone(&fixture));
    let services = Arc::new(Services {
        root: format!("http://{}", listener.local_addr().unwrap()),
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        state: Mutex::new(None),
        conversation: Arc::new(FixtureCell(Mutex::new(StateSnapshot {
            revision: 0,
            payload: None,
        }))),
        fail_conversation: AtomicBool::new(false),
        deltas: Mutex::new(Vec::new()),
    });
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (runtime, plugin) = load_plugin().await;
    let mut provider = provider();
    provider.model = Some("gemini-4-carbon-high".into());
    provider.model_metadata = Some(stravia_vendor_sdk::ModelMetadata {
        extensions: BTreeMap::from([(
            "antigravity".into(),
            json!({"default":"gemini-4-carbon-high","variants":[{"id":"gemini-4-carbon-high","metadata":{"modelProvider":4,"apiProvider":1}}]}),
        )]),
        ..Default::default()
    });
    provider.credentials = BTreeMap::from([
        ("access_token".into(), json!("test-token")),
        ("project_id".into(), json!("test-project")),
    ]);
    provider
        .options
        .insert("system_prompt_prefix".into(), json!(false));

    let request = AiRequest::new(
        "gemini-4-carbon-high",
        vec![
            AiItem {
                role: Role::User,
                content: MessageContent::Text("Turn 1".to_owned().into()),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            },
            // Split assistant history (from history_marker expansion of late text signature)
            AiItem::thinking("Private plan.", None),
            AiItem::output_text("Direct answer."),
            AiItem::thinking("", Some("SIG_LATE_TEXT".into())),
            AiItem {
                role: Role::User,
                content: MessageContent::Text("Turn 2".to_owned().into()),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            },
            // Signed thought + visible text (official CLI relocates master signature to visible text)
            AiItem::thinking("Signed reasoning.", Some("SIG_ON_THOUGHT".into())),
            AiItem::output_text("Answer after signed thought."),
            AiItem {
                role: Role::User,
                content: MessageContent::Text("Turn 3a".to_owned().into()),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            },
            // Consecutive user turns stay unmerged (matches CLI resume/system_message)
            AiItem {
                role: Role::User,
                content: MessageContent::Text("Turn 3b".to_owned().into()),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            },
            // Signed thought + parallel function calls (official CLI moves signature to first call,
            // preventing prepare_imported_tool_history from injecting skip_thought_signature_validator)
            AiItem::thinking("Direct tool thinking.", Some("SIG_DIRECT_FC".into())),
            AiItem::function_call(ToolCall {
                id: "call_1".into(),
                name: "lookup".into(),
                arguments: r#"{"key":"A"}"#.into(),
                format: Default::default(),
            }),
            AiItem::function_call(ToolCall {
                id: "call_2".into(),
                name: "lookup".into(),
                arguments: r#"{"key":"B"}"#.into(),
                format: Default::default(),
            }),
            AiItem {
                role: Role::Tool,
                content: MessageContent::Text("res A".to_owned().into()),
                tool_calls: None,
                tool_call_id: Some("call_1".into()),
                meta: None,
            },
            AiItem {
                role: Role::Tool,
                content: MessageContent::Text("res B".to_owned().into()),
                tool_calls: None,
                tool_call_id: Some("call_2".into()),
                meta: None,
            },
        ],
    );

    let OperationOutput::Infer(output) = run(
        runtime,
        plugin,
        &services,
        OperationInput::Infer { provider, request },
    )
    .await
    .unwrap() else {
        panic!("inference output")
    };
    assert_eq!(output.output_text(), "真实 HTTP 冒烟");
    let received = fixture.received.lock();
    let (_, _, bytes) = received
        .iter()
        .rev()
        .find(|(url, _, _)| url.starts_with("/v1internal:streamGenerateContent"))
        .unwrap();
    let envelope: Value = serde_json::from_slice(bytes).unwrap();
    assert_eq!(
        envelope["request"]["contents"],
        json!([
            {"role": "user", "parts": [{"text": "Turn 1"}]},
            {"role": "model", "parts": [{"text":"Private plan.","thought":true},{"text": "Direct answer.", "thoughtSignature": "SIG_LATE_TEXT"}]},
            {"role": "user", "parts": [{"text": "Turn 2"}]},
            {"role": "model", "parts": [
                {"text": "Signed reasoning.", "thought": true},
                {"text": "Answer after signed thought.", "thoughtSignature": "SIG_ON_THOUGHT"}
            ]},
            {"role": "user", "parts": [{"text": "Turn 3a"}]},
            {"role": "user", "parts": [{"text": "Turn 3b"}]},
            {"role": "model", "parts": [
                {"text": "Direct tool thinking.", "thought": true},
                {"functionCall": {"id": "call_1", "name": "lookup", "args": {"key": "A"}}, "thoughtSignature": "SIG_DIRECT_FC"},
                {"functionCall": {"id": "call_2", "name": "lookup", "args": {"key": "B"}}}
            ]},
            {"role": "model", "parts": [
                {"functionResponse": {"id": "call_1", "name": "lookup", "response": {"output": "res A"}}},
                {"functionResponse": {"id": "call_2", "name": "lookup", "response": {"output": "res B"}}}
            ]}
        ])
    );
    let labels = &envelope["request"]["labels"];
    let trajectory = labels["trajectory_id"].as_str().unwrap();
    assert_eq!(labels["request_id"], format!("{trajectory}-0"));
    // 导入历史有九步，但当前轨迹尚无前一次生成。
    assert_eq!(labels["last_step_index"], "8");
    assert_eq!(labels["used_claude"], "false");
    assert_eq!(labels["used_claude_conservative"], "false");
    assert_eq!(labels["used_non_gemini_model"], "false");
    let dispatch: Vec<_> = envelope["requestId"].as_str().unwrap().split('/').collect();
    assert_eq!(dispatch.len(), 5);
    assert_eq!(dispatch[0], "agent");
    assert_eq!(dispatch[1], labels["cascade_id"].as_str().unwrap());
    assert!(dispatch[2].parse::<i64>().unwrap() > 0);
    assert_eq!(dispatch[3], trajectory);
    assert_eq!(dispatch[4], "9");
    server.abort();
}

struct DualStackServices {
    root: String,
    client: reqwest::Client,
    state: Mutex<Option<Vec<u8>>>,
    conversation: Arc<FixtureCell>,
    provider_state: Mutex<BTreeMap<String, Arc<FixtureCell>>>,
    deltas: Mutex<Vec<AiStreamDelta>>,
    hosts_seen: Mutex<Vec<(String, String, String)>>,
}

impl Scenario for DualStackServices {
    const WS_FAILURE: (ErrorKind, &'static str) = (ErrorKind::Unsupported, "HTTP-only fixture");

    fn http_start(
        &self,
        request: stravia_vendor_sdk::net::Request,
        options: stravia_vendor_sdk::net::Options,
    ) -> Result<Arc<dyn HostHttpResponse>, HostFailure> {
        let url = url::Url::parse(&request.url).unwrap();
        let host = url.host_str().unwrap_or_default().to_owned();
        if host != "generativelanguage.googleapis.com" {
            assert_consumer_wire(&url, &request, &options);
        }
        assert!(matches!(
            host.as_str(),
            "daily-cloudcode-pa.googleapis.com"
                | "cloudcode-pa.googleapis.com"
                | "aicode.googleapis.com"
                | "oauth2.googleapis.com"
                | "generativelanguage.googleapis.com"
        ));
        self.hosts_seen
            .lock()
            .push((request.method.clone(), host.clone(), url.path().to_owned()));
        let mut local = format!("{}{}", self.root, url.path());
        if let Some(query) = url.query() {
            local.push('?');
            local.push_str(query);
        }
        let mut builder = self
            .client
            .request(
                reqwest::Method::from_bytes(request.method.as_bytes()).unwrap(),
                local,
            )
            .header("x-captured-host", &host)
            .body(request.body);
        for field in request.headers.into_vec() {
            if field.bytes.is_empty()
                && (field.name.eq_ignore_ascii_case("host")
                    || field.name.eq_ignore_ascii_case("content-length"))
            {
                continue;
            }
            builder = builder.header(
                field.name,
                reqwest::header::HeaderValue::from_bytes(&field.bytes).unwrap(),
            );
        }
        Ok(Arc::new(HttpResponse {
            client: self.client.clone(),
            request: Mutex::new(Some(builder.build().map_err(failure)?)),
            response: tokio::sync::OnceCell::new(),
        }))
    }

    fn private_state(&self) -> PrivateState<'_> {
        PrivateState::Stored(&self.state)
    }

    fn open_state(
        &self,
        scope: StateScope,
        key: String,
    ) -> Result<Arc<dyn HostStateCell>, StateError> {
        match scope {
            StateScope::Conversation => Ok(self.conversation.clone()),
            StateScope::Provider => {
                let mut map = self.provider_state.lock();
                let cell = map
                    .entry(key)
                    .or_insert_with(|| {
                        Arc::new(FixtureCell(Mutex::new(StateSnapshot {
                            revision: 0,
                            payload: None,
                        })))
                    })
                    .clone();
                Ok(cell)
            }
        }
    }

    fn deltas(&self) -> Option<&Mutex<Vec<AiStreamDelta>>> {
        Some(&self.deltas)
    }
}

async fn run_dual(
    runtime: &VendorRuntime,
    plugin: &LoadedPlugin,
    services: &Arc<DualStackServices>,
    mut input: OperationInput,
) -> Result<OperationOutput, stravia_vendor_runtime::RuntimeError> {
    if let OperationInput::Infer { provider, .. } = &mut input
        && !provider.operation_metadata.contains_key("model_turn_id")
    {
        for key in [
            "model_turn_id",
            "logical_turn_id",
            "client_conversation_id",
            "context_window_id",
        ] {
            provider
                .operation_metadata
                .entry(key.into())
                .or_insert_with(|| json!(uuid::Uuid::new_v4().to_string()));
        }
        provider
            .operation_metadata
            .entry("context_window_index".into())
            .or_insert_with(|| json!(0));
        provider
            .operation_metadata
            .entry("user_prompt_index".into())
            .or_insert_with(|| json!(1));
        provider
            .operation_metadata
            .entry("model_turn_index".into())
            .or_insert_with(|| json!(0));
        provider
            .operation_metadata
            .entry("model_turn_mixed_providers".into())
            .or_insert_with(|| json!(false));
    }
    let channel = input.provider().channel.clone();
    let (operation, encoded) = input
        .encode_for_host()
        .map_err(|_| stravia_vendor_runtime::RuntimeError::InvalidOutput)?;
    drop(input);
    runtime
        .execute(
            plugin,
            &channel,
            operation,
            encoded,
            OperationScope::new(
                host(Arc::clone(services)),
                CancellationToken::new(),
                Deadline::from_now(Duration::from_secs(60)),
                0,
            ),
        )
        .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn consumer_gcp_tos_keeps_configured_endpoint_and_connection_check_is_read_only() {
    let requests = Arc::new(Mutex::new(Vec::<(String, String, Vec<u8>)>::new()));
    let captured = Arc::clone(&requests);
    let app = Router::new().fallback(move |OriginalUri(uri): OriginalUri, headers: HeaderMap, body: Bytes| {
        let captured = Arc::clone(&captured);
        async move {
            let host = headers
                .get("x-captured-host")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned();
            captured
                .lock()
                .push((host, uri.path().to_owned(), body.to_vec()));
            match uri.path() {
                "/v1internal:retrieveUserQuotaSummary" => axum::Json(json!({
                    "buckets": [{"bucketId": "b1", "window": "5h", "remainingFraction": 0.75}]
                }))
                .into_response(),
                "/v1internal:loadCodeAssist" => axum::Json(json!({
                    "cloudaicompanionProject": "test-project",
                    "paidTier": {"id": "g1-ultra-tier", "name": "Google AI Ultra", "usesGcpTos": true}
                }))
                .into_response(),
                "/v1internal:fetchAvailableModels" => axum::Json(json!({
                    "agentModelSorts": [{"groups": [{"modelIds": ["gemini-3.8-flash-medium"]}]}],
                    "models": {"gemini-3.8-flash-medium": {"displayName": "Gemini 3.8 Flash (Medium)"}}
                }))
                .into_response(),
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let services = Arc::new(DualStackServices {
        root: format!("http://{}", listener.local_addr().unwrap()),
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        state: Mutex::new(None),
        conversation: Arc::new(FixtureCell(Mutex::new(StateSnapshot {
            revision: 0,
            payload: None,
        }))),
        provider_state: Mutex::new(BTreeMap::new()),
        deltas: Mutex::new(Vec::new()),
        hosts_seen: Mutex::new(Vec::new()),
    });
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (runtime, plugin) = load_plugin().await;
    let desc = &plugin.descriptor().providers[0];
    let extra_hosts: Vec<&str> = desc
        .network
        .extra_origins
        .iter()
        .filter_map(|o| match &o.host {
            stravia_vendor_sdk::OriginHost::Exact(h) => Some(h.as_str()),
            _ => None,
        })
        .collect();
    assert!(extra_hosts.contains(&"oauth2.googleapis.com"));
    assert!(!extra_hosts.contains(&"cloudcode-pa.googleapis.com"));
    assert!(extra_hosts.contains(&"aicode.googleapis.com"));
    assert!(!extra_hosts.contains(&"businessaicode.googleapis.com"));
    assert!(!desc.network.extra_origins.iter().any(|origin| {
        matches!(&origin.host, stravia_vendor_sdk::OriginHost::Regex { regex } if regex.contains("businessaicode"))
    }));
    assert!(extra_hosts.contains(&"vertexaisearch.cloud.google.com"));
    assert!(
        !desc
            .config_fields
            .iter()
            .any(|field| field.key == "api_backend"),
        "api_backend should stay hidden from descriptor config_fields"
    );

    let mut provider = provider();
    provider.credentials = BTreeMap::from([
        ("access_token".into(), json!("test-token")),
        ("project_id".into(), json!("test-project")),
    ]);
    // 1. Initial allowance hits daily, receives usesGcpTos=true from loadCodeAssist.
    provider
        .credentials
        .insert("ccpa_endpoint".into(), json!("prod"));
    let _ = run_dual(
        runtime,
        plugin,
        &services,
        OperationInput::Allowance {
            provider: provider.clone(),
            request: AllowanceRequest {
                model: None,
                reset: None,
            },
        },
    )
    .await
    .unwrap();

    // 重复刷新仍须返回实时额度，但相同路由状态不能再占写租约、推进修订号。
    let cell = services.provider_state.lock()["antigravity-routing-v1"].clone();
    let saved = cell.load().await.unwrap();
    let tier: Value = serde_json::from_slice(saved.payload.as_ref().unwrap()).unwrap();
    assert_eq!(tier["user_tier"], "g1-ultra-tier");
    let result = run_dual(
        runtime,
        plugin,
        &services,
        OperationInput::Allowance {
            provider: provider.clone(),
            request: AllowanceRequest::default(),
        },
    )
    .await
    .unwrap();
    let OperationOutput::Allowance(refreshed) = result else {
        panic!("expected allowance");
    };
    assert_eq!(refreshed.plan_label.as_deref(), Some("Google AI Ultra"));
    assert_eq!(cell.load().await.unwrap(), saved);

    // 2. 已有路由缓存和 usesGcpTos 都不能重定向 consumer 连接。
    let _ = run_dual(
        runtime,
        plugin,
        &services,
        OperationInput::ConnectionCheck {
            provider: provider.clone(),
            request: stravia_vendor_sdk::ConnectionCheckRequest {},
        },
    )
    .await
    .unwrap();

    provider.base_url = "https://cloudcode-pa.googleapis.com/".into();
    run_dual(
        runtime,
        plugin,
        &services,
        OperationInput::ConnectionCheck {
            provider,
            request: stravia_vendor_sdk::ConnectionCheckRequest {},
        },
    )
    .await
    .unwrap();
    let log = requests.lock();
    assert_eq!(log[0].0, "daily-cloudcode-pa.googleapis.com");
    assert_eq!(log[0].1, "/v1internal:retrieveUserQuotaSummary");
    assert_eq!(log[1].0, "daily-cloudcode-pa.googleapis.com");
    assert_eq!(log[1].1, "/v1internal:loadCodeAssist");
    assert_eq!(log[2].1, "/v1internal:retrieveUserQuotaSummary");
    assert_eq!(log[3].1, "/v1internal:loadCodeAssist");
    assert_eq!(log[4].0, "daily-cloudcode-pa.googleapis.com");
    assert_eq!(log[4].1, "/v1internal:fetchAvailableModels");
    assert_eq!(log[5].0, "cloudcode-pa.googleapis.com");
    assert_eq!(log[5].1, "/v1internal:fetchAvailableModels");
    assert_eq!(log.len(), 6, "ConnectionCheck must not call loadCodeAssist");
    server.abort();
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn aicode_phase_b_dual_stack_inference_control_plane_tier_retry_and_scope_fallback() {
    #[derive(Default)]
    struct AicodeMock {
        calls: Mutex<Vec<(String, String, String, Value)>>,
        reject_config_once: AtomicBool,
        tier_reject_once: AtomicBool,
        scope_reject_aicode: AtomicBool,
    }
    let state = Arc::new(AicodeMock::default());
    state.tier_reject_once.store(true, Ordering::Relaxed);
    let mock = Arc::clone(&state);
    let app = Router::new().fallback(
        move |OriginalUri(uri): OriginalUri,
              method: axum::http::Method,
              headers: HeaderMap,
              body: Bytes| {
            let mock = Arc::clone(&mock);
            async move {
                let host = headers
                    .get("x-captured-host")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                let body_json = serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null);
                mock.calls.lock().push((
                    method.to_string(),
                    host.clone(),
                    uri.path().to_owned(),
                    body_json.clone(),
                ));
                match (host.as_str(), uri.path()) {
                    ("aicode.googleapis.com", "/v1alpha:fetchConfig") => {
                        assert_eq!(method, axum::http::Method::GET);
                        assert!(!headers.contains_key("content-type"));
                        if mock.reject_config_once.swap(false, Ordering::Relaxed) {
                            return (StatusCode::FORBIDDEN, axum::Json(json!({"error":{
                                "details":[{"reason":"ACCESS_TOKEN_SCOPE_INSUFFICIENT"}]
                            }}))).into_response();
                        }
                        axum::Json(json!({
                            "experimentConfig": {
                                "experimentFlags": [
                                    {"name": "enable-inference-traffic-migration", "boolValue": true}
                                ]
                            },
                            "availableExperiences": [
                                {
                                    "name": "gemini-pro-orchestrator-neon",
                                    "model": {
                                        "modelId": "gemini-pro-orchestrator-neon",
                                        "displayName": "Orchestrator (Neon)"
                                    }
                                },
                                {
                                    "name": "plan-exec-experience",
                                    "model": {
                                        "modelId": "gemini-4-experimental",
                                        "displayName": "Gemini Experimental"
                                    },
                                    "surfaceConfig": {
                                        "modelExperiments": {
                                            "plan-execute-config": {
                                                "stringValue": "{\"executionModel\": \"MODEL_PLACEHOLDER_M669\"}"
                                            }
                                        }
                                    }
                                },
                                {
                                    "name": "gemini-3.8-flash-medium",
                                    "model": {
                                        "modelId": "gemini-3.8-flash",
                                        "displayName": "Gemini 3.8 Flash (Medium)",
                                        "inputTokenLimit": 1048576,
                                        "outputTokenLimit": 65536,
                                        "generationConfig": {"thinkingConfig": {"thinkingLevel": "MEDIUM"}}
                                    }
                                }
                            ],
                            "agySurfaceConfig": {
                                "agentExperiences": {
                                    "experienceNames": [
                                        "gemini-pro-orchestrator-neon",
                                        "plan-exec-experience",
                                        "gemini-3.8-flash-medium"
                                    ],
                                    "defaultExperienceName": "gemini-3.8-flash-medium"
                                }
                            }
                        }))
                        .into_response()
                    }
                    ("aicode.googleapis.com", "/v1alpha:fetchLicenses") => axum::Json(json!({
                        "licenses": [{"userTier": "g1-pro-tier", "tierDisplayName": "Google AI Pro"}]
                    }))
                    .into_response(),
                    ("aicode.googleapis.com", "/v1alpha:fetchQuotaStatus") => axum::Json(json!({
                        "quotaSummary": {
                            "buckets": [{"bucketId": "ai-b1", "refreshWindowLabel": "5h", "remainingFraction": 0.6}]
                        }
                    }))
                    .into_response(),
                    ("aicode.googleapis.com", "/v1alpha:streamGenerateContent") => {
                        if mock.scope_reject_aicode.load(Ordering::Relaxed) {
                            return (
                                StatusCode::FORBIDDEN,
                                axum::Json(json!({
                                    "error": {
                                        "code": 403,
                                        "message": "Request had insufficient authentication scopes.",
                                        "details": [{
                                            "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                                            "reason": "ACCESS_TOKEN_SCOPE_INSUFFICIENT"
                                        }]
                                    }
                                })),
                            )
                                .into_response();
                        }
                        if mock.tier_reject_once.swap(false, Ordering::Relaxed) {
                            return (
                                StatusCode::FORBIDDEN,
                                axum::Json(json!({
                                    "error": {
                                        "code": 403,
                                        "message": "User tier not entitled",
                                        "details": [{
                                            "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                                            "reason": "USER_TIER_NOT_ENTITLED",
                                            "metadata": {"resolved_tier": "g1-ultra-tier"}
                                        }]
                                    }
                                })),
                            )
                                .into_response();
                        }
                        assert_eq!(body_json["aicode"]["experience"], "gemini-3.8-flash-medium");
                        assert_eq!(body_json["entitlement"]["userTier"], "g1-ultra-tier");
                        assert!(body_json.get("project").is_none());
                        assert!(body_json.get("request").is_none());
                        let sse = "data: {\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"aicode ok\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":4,\"candidatesTokenCount\":2,\"totalTokenCount\":6}}\n\n";
                        ([("content-type", "text/event-stream")], sse).into_response()
                    }
                    ("daily-cloudcode-pa.googleapis.com", "/v1internal:fetchAvailableModels") => axum::Json(json!({
                        "agentModelSorts":[{"groups":[{"modelIds":["account-model"]}]}],
                        "models":{"account-model":{"displayName":"Account Model"}}
                    })).into_response(),
                    ("daily-cloudcode-pa.googleapis.com", "/v1internal:streamGenerateContent") => {
                        let sse = "data: {\"response\":{\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ccpa fallback ok\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":4,\"candidatesTokenCount\":3,\"totalTokenCount\":7}}}\n\n";
                        ([("content-type", "text/event-stream")], sse).into_response()
                    }
                    _ => StatusCode::NOT_FOUND.into_response(),
                }
            }
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let services = Arc::new(DualStackServices {
        root: format!("http://{}", listener.local_addr().unwrap()),
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        state: Mutex::new(None),
        conversation: Arc::new(FixtureCell(Mutex::new(StateSnapshot {
            revision: 0,
            payload: None,
        }))),
        provider_state: Mutex::new(BTreeMap::new()),
        deltas: Mutex::new(Vec::new()),
        hosts_seen: Mutex::new(Vec::new()),
    });
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (runtime, plugin) = load_plugin().await;

    // 自动路由中，fetchConfig 缺少授权只冷却该探测，下一次仍读取 CCPA 实际目录。
    state.reject_config_once.store(true, Ordering::Relaxed);
    let mut auto_provider = provider();
    auto_provider
        .options
        .insert("api_backend".into(), json!("auto"));
    auto_provider.credentials = BTreeMap::from([
        ("access_token".into(), json!("test-token")),
        ("project_id".into(), json!("test-project")),
    ]);
    for _ in 0..2 {
        let OperationOutput::Discover(catalog) = run_dual(
            runtime,
            plugin,
            &services,
            OperationInput::Discover {
                provider: auto_provider.clone(),
                request: DiscoverRequest { cursor: None },
            },
        )
        .await
        .unwrap() else {
            panic!("expected CCPA catalog")
        };
        assert_eq!(catalog.models[0].id, "account-model");
    }
    assert_eq!(
        state
            .calls
            .lock()
            .iter()
            .map(|call| call.2.as_str())
            .collect::<Vec<_>>(),
        [
            "/v1internal:fetchAvailableModels",
            "/v1alpha:fetchConfig",
            "/v1internal:fetchAvailableModels",
        ]
    );

    // 1. Explicit api_backend = "aicode": Discover + Allowance + Infer (with USER_TIER_NOT_ENTITLED auto-retry).
    let mut aicode_provider = provider();
    aicode_provider
        .options
        .insert("api_backend".into(), json!("aicode"));
    aicode_provider.credentials = BTreeMap::from([("access_token".into(), json!("test-token"))]);
    aicode_provider.model = Some("gemini-3.8-flash-medium".into());

    let OperationOutput::Discover(catalog) = run_dual(
        runtime,
        plugin,
        &services,
        OperationInput::Discover {
            provider: aicode_provider.clone(),
            request: DiscoverRequest { cursor: None },
        },
    )
    .await
    .unwrap() else {
        panic!("discover")
    };
    assert_eq!(catalog.models.len(), 1);
    assert_eq!(catalog.models[0].id, "gemini-3.8-flash");

    let OperationOutput::Allowance(allowance) = run_dual(
        runtime,
        plugin,
        &services,
        OperationInput::Allowance {
            provider: aicode_provider.clone(),
            request: AllowanceRequest {
                model: None,
                reset: None,
            },
        },
    )
    .await
    .unwrap() else {
        panic!("allowance")
    };
    assert_eq!(allowance.plan_label.as_deref(), Some("Google AI Pro"));
    assert_eq!(allowance.allowances.len(), 1);
    assert_eq!(allowance.allowances[0].window_seconds, Some(5 * 3600));

    let endpoint = GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
    let req = ProtocolTransform::global()
        .bind(endpoint, endpoint)
        .unwrap()
        .decode_request(json!({"contents":[{"role":"user","parts":[{"text":"ping"}]}]}))
        .unwrap();
    let OperationOutput::Infer(output) = run_dual(
        runtime,
        plugin,
        &services,
        OperationInput::Infer {
            provider: aicode_provider.clone(),
            request: req.clone(),
        },
    )
    .await
    .unwrap() else {
        panic!("infer")
    };
    assert_eq!(output.output_text(), "aicode ok");

    // 2. api_backend = "auto" (with cached migration_enabled=true): 403 INSUFFICIENT_SCOPE falls back to CCPA.
    state.scope_reject_aicode.store(true, Ordering::Relaxed);
    auto_provider.model = Some("gemini-3.8-flash-medium".into());
    *services.conversation.0.lock() = StateSnapshot {
        revision: 0,
        payload: None,
    };
    let OperationOutput::Infer(fallback_output) = run_dual(
        runtime,
        plugin,
        &services,
        OperationInput::Infer {
            provider: auto_provider,
            request: req,
        },
    )
    .await
    .unwrap() else {
        panic!("fallback infer")
    };
    assert_eq!(fallback_output.output_text(), "ccpa fallback ok");

    server.abort();
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn cli_1_5_21_alignment_covers_thinking_roles_keys_cross_model_and_account_session_isolation()
{
    use stravia_runtime_contract::protocol::ir::request::{
        AiItem, AiRequest, ContentBlock, MessageContent, Role, ToolCall,
    };
    use stravia_runtime_contract::thinking::ThinkingLevel;

    let fixture = Arc::new(Fixture::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .fallback(upstream)
        .with_state(Arc::clone(&fixture));
    let services = Arc::new(Services {
        root: root.clone(),
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        state: Mutex::new(None),
        conversation: Arc::new(FixtureCell(Mutex::new(StateSnapshot {
            revision: 0,
            payload: None,
        }))),
        fail_conversation: AtomicBool::new(false),
        deltas: Mutex::new(Vec::new()),
    });
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (runtime, plugin) = load_plugin().await;

    let shared_conv = uuid::Uuid::new_v4().to_string();
    let shared_window = uuid::Uuid::new_v4().to_string();
    let make_provider = |model: &str, turn_idx: u64, antigravity_ext: Option<Value>| {
        let mut p = provider();
        p.model = Some(model.into());
        p.credentials = BTreeMap::from([
            ("access_token".into(), json!("test-token")),
            ("project_id".into(), json!("test-project")),
        ]);
        p.options
            .insert("system_prompt_prefix".into(), json!(false));
        p.operation_metadata
            .insert("client_conversation_id".into(), json!(shared_conv));
        p.operation_metadata
            .insert("context_window_id".into(), json!(shared_window));
        p.operation_metadata.insert(
            "logical_turn_id".into(),
            json!(format!("logical-turn-{turn_idx}")),
        );
        p.operation_metadata
            .insert("model_turn_id".into(), json!(format!("turn-{turn_idx}")));
        p.operation_metadata
            .insert("model_turn_index".into(), json!(turn_idx));
        p.operation_metadata
            .insert("model_turn_mixed_providers".into(), json!(false));
        if let Some(ext) = antigravity_ext {
            p.model_metadata = Some(stravia_vendor_sdk::ModelMetadata {
                extensions: BTreeMap::from([("antigravity".into(), ext)]),
                ..Default::default()
            });
        }
        p
    };

    let tool_history_items = || {
        vec![
            AiItem {
                role: Role::User,
                content: MessageContent::Text("Inspect files".to_owned().into()),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            },
            AiItem {
                role: Role::Assistant,
                content: MessageContent::Blocks(vec![
                    ContentBlock::Thinking {
                        thinking: "readable unsigned thought".into(),
                        signature: None,
                    },
                    ContentBlock::Reasoning {
                        summary: vec!["public summary".into()],
                        content: vec![],
                        encrypted_content: None,
                    },
                    ContentBlock::ToolUse {
                        id: "call_ok".into(),
                        name: "lookup".into(),
                        input: json!({"path": "a.rs"}),
                        cache_control: None,
                    },
                    ContentBlock::ToolUse {
                        id: "call_err".into(),
                        name: "lookup".into(),
                        input: json!({"path": "missing.rs"}),
                        cache_control: None,
                    },
                ]),
                tool_calls: Some(vec![
                    ToolCall {
                        id: "call_ok".into(),
                        name: "lookup".into(),
                        arguments: r#"{"path":"a.rs"}"#.into(),
                        format: Default::default(),
                    },
                    ToolCall {
                        id: "call_err".into(),
                        name: "lookup".into(),
                        arguments: r#"{"path":"missing.rs"}"#.into(),
                        format: Default::default(),
                    },
                ]),
                tool_call_id: None,
                meta: None,
            },
            AiItem {
                role: Role::User,
                content: MessageContent::Blocks(vec![
                    ContentBlock::ToolResult {
                        tool_use_id: "call_ok".into(),
                        content: json!("file contents"),
                        content_kind: None,
                        is_error: Some(false),
                        cache_control: None,
                    },
                    ContentBlock::ToolResult {
                        tool_use_id: "call_err".into(),
                        content: json!("not found"),
                        content_kind: None,
                        is_error: Some(true),
                        cache_control: None,
                    },
                ]),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            },
            AiItem {
                role: Role::Assistant,
                content: MessageContent::Text("Summarized.".to_owned().into()),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            },
            AiItem {
                role: Role::User,
                content: MessageContent::Text("Continue with another model.".to_owned().into()),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            },
        ]
    };

    // 1. Legacy Claude (explicit High level): converts to thinkingBudget, keeps functionResponse role="user",
    //    rewrites output/error keys, projects readable reasoning to text, and NEVER injects Gemini sentinel.
    let legacy_claude_provider = make_provider(
        "claude-opus-4-6-thinking",
        0,
        Some(json!({
            "default": "claude-opus-4-6-thinking",
            "variants": [{
                "id": "claude-opus-4-6-thinking",
                "metadata": {
                    "apiProvider": 26,
                    "modelProvider": 3,
                    "supportsThinking": true,
                    "thinkingBudget": 10240,
                    "minThinkingBudget": 1024,
                    "maxOutputTokens": 64000
                }
            }]
        })),
    );
    let mut claude_req = AiRequest::new("claude-opus-4-6-thinking", tool_history_items());
    claude_req.reasoning.level = Some(ThinkingLevel::High);
    let OperationOutput::Infer(_) = run(
        runtime,
        plugin,
        &services,
        OperationInput::Infer {
            provider: legacy_claude_provider,
            request: claude_req,
        },
    )
    .await
    .unwrap() else {
        panic!("claude infer")
    };
    let claude_envelope: Value = {
        let received = fixture.received.lock();
        serde_json::from_slice(&received.last().unwrap().2).unwrap()
    };
    assert_eq!(
        claude_envelope["request"]["generationConfig"]["thinkingConfig"],
        json!({"includeThoughts": true, "thinkingBudget": 16384})
    );
    // Readable preview retained; no sentinel on Claude functionCall.
    assert_eq!(
        claude_envelope["request"]["contents"][1]["parts"],
        json!([
            {"text": "readable unsigned thought"},
            {"text": "public summary"},
            {"functionCall": {"id": "call_ok", "name": "lookup", "args": {"path": "a.rs"}}},
            {"functionCall": {"id": "call_err", "name": "lookup", "args": {"path": "missing.rs"}}}
        ])
    );
    assert_eq!(claude_envelope["request"]["contents"][2]["role"], "user");
    assert_eq!(
        claude_envelope["request"]["contents"][2]["parts"],
        json!([
            {"functionResponse": {"id": "call_ok", "name": "lookup", "response": {"output": "file contents"}}},
            {"functionResponse": {"id": "call_err", "name": "lookup", "response": {"error": "not found"}}}
        ])
    );
    let claude_session_id = claude_envelope["request"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let claude_cascade_id = claude_envelope["request"]["labels"]["cascade_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // 2. Switch same account & conversation to Gemini 3.1 Pro:
    //    - same sessionId & cascade_id
    //    - sticky used_claude=true
    //    - earlier-turn unsigned Claude FC receives base64 sentinel (only first parallel FC)
    //    - functionResponse role rewritten to "model"
    let gemini_provider = make_provider(
        "gemini-3.1-pro",
        1,
        Some(json!({
            "default": "gemini-3.1-pro-high",
            "variants": [{
                "id": "gemini-3.1-pro-high",
                "effort": "high",
                "metadata": {
                    "apiProvider": 24,
                    "modelProvider": 4,
                    "supportsThinking": true,
                    "thinkingLevel": 3,
                    "maxOutputTokens": 65536
                }
            }]
        })),
    );
    let gemini_req = AiRequest::new("gemini-3.1-pro", tool_history_items());
    let OperationOutput::Infer(_) = run(
        runtime,
        plugin,
        &services,
        OperationInput::Infer {
            provider: gemini_provider,
            request: gemini_req,
        },
    )
    .await
    .unwrap() else {
        panic!("gemini infer")
    };
    let gemini_envelope: Value = {
        let received = fixture.received.lock();
        serde_json::from_slice(&received.last().unwrap().2).unwrap()
    };
    assert_eq!(gemini_envelope["request"]["sessionId"], claude_session_id);
    assert_eq!(
        gemini_envelope["request"]["labels"]["cascade_id"],
        claude_cascade_id
    );
    assert_eq!(gemini_envelope["request"]["labels"]["used_claude"], "true");
    assert_eq!(
        gemini_envelope["request"]["contents"][1]["parts"],
        json!([
            {"text": "readable unsigned thought", "thought": true},
            {"text": "public summary", "thought": true},
            {
                "functionCall": {"id": "call_ok", "name": "lookup", "args": {"path": "a.rs"}},
                "thoughtSignature": "c2tpcF90aG91Z2h0X3NpZ25hdHVyZV92YWxpZGF0b3I="
            },
            {"functionCall": {"id": "call_err", "name": "lookup", "args": {"path": "missing.rs"}}}
        ])
    );
    assert_eq!(gemini_envelope["request"]["contents"][2]["role"], "model");

    // 3. Claude Opus 5.5 variant (catalog declares thinkingLevel): explicit Max keeps thinkingLevel="MAX"
    //    (does NOT downgrade to thinkingBudget!), keeps functionResponse role="user", keeps same sessionId.
    let opus55_provider = make_provider(
        "claude-opus-5-5",
        2,
        Some(json!({
            "default": "claude-opus-5-5-high",
            "variants": [{
                "id": "claude-opus-5-5-high",
                "effort": "high",
                "metadata": {
                    "apiProvider": 26,
                    "modelProvider": 3,
                    "supportsThinking": true,
                    "thinkingLevel": 3,
                    "maxOutputTokens": 64000
                }
            }]
        })),
    );
    let mut opus55_req = AiRequest::new("claude-opus-5-5", tool_history_items());
    opus55_req.reasoning.level = Some(ThinkingLevel::Max);
    opus55_req.tool_choice = Some(stravia_protocol_contract::protocol::ir::ToolChoice::Required);
    let OperationOutput::Infer(_) = run(
        runtime,
        plugin,
        &services,
        OperationInput::Infer {
            provider: opus55_provider,
            request: opus55_req,
        },
    )
    .await
    .unwrap() else {
        panic!("opus 5.5 infer")
    };
    let opus55_envelope: Value = {
        let received = fixture.received.lock();
        serde_json::from_slice(&received.last().unwrap().2).unwrap()
    };
    assert_eq!(
        opus55_envelope["request"]["generationConfig"]["thinkingConfig"],
        json!({"includeThoughts": true, "thinkingLevel": "MAX"})
    );
    assert!(opus55_envelope["request"].get("toolConfig").is_none());
    assert_eq!(opus55_envelope["request"]["contents"][2]["role"], "user");
    assert_eq!(opus55_envelope["request"]["sessionId"], claude_session_id);

    // 4. Cross-account failover (fresh conversation cell for second provider/account, same client_conversation_id):
    //    must generate a distinct cascade_id and sessionId from account A.
    let failover_services = Arc::new(Services {
        root,
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        state: Mutex::new(None),
        conversation: Arc::new(FixtureCell(Mutex::new(StateSnapshot {
            revision: 0,
            payload: None,
        }))),
        fail_conversation: AtomicBool::new(false),
        deltas: Mutex::new(Vec::new()),
    });
    let failover_provider = make_provider(
        "gemini-3.1-pro",
        0,
        Some(json!({
            "default": "gemini-3.1-pro-high",
            "variants": [{
                "id": "gemini-3.1-pro-high",
                "metadata": {
                    "apiProvider": 24,
                    "modelProvider": 4,
                    "supportsThinking": false
                }
            }]
        })),
    );
    let mut failover_req = AiRequest::new(
        "gemini-3.1-pro",
        vec![AiItem {
            role: Role::User,
            content: MessageContent::Text("hello".to_owned().into()),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }],
    );
    failover_req.tool_choice = Some(stravia_protocol_contract::protocol::ir::ToolChoice::Auto);
    let OperationOutput::Infer(_) = run(
        runtime,
        plugin,
        &failover_services,
        OperationInput::Infer {
            provider: failover_provider,
            request: failover_req,
        },
    )
    .await
    .unwrap() else {
        panic!("failover infer")
    };
    let failover_envelope: Value = {
        let received = fixture.received.lock();
        serde_json::from_slice(&received.last().unwrap().2).unwrap()
    };
    assert!(failover_envelope["request"].get("toolConfig").is_none());
    assert_ne!(failover_envelope["request"]["sessionId"], claude_session_id);
    assert_ne!(
        failover_envelope["request"]["labels"]["cascade_id"],
        claude_cascade_id
    );
    // Non-thinking model defaults to {"includeThoughts": false, "thinkingBudget": 0}.
    assert_eq!(
        failover_envelope["request"]["generationConfig"]["thinkingConfig"],
        json!({"includeThoughts": false, "thinkingBudget": 0})
    );

    server.abort();
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn allowance_extracts_google_validation_and_appeal_links() {
    use stravia_vendor_sdk::{AllowanceVerification, AllowanceVerificationKind};

    let mode = Arc::new(Mutex::new("direct_validation"));
    let requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let mode_for_app = Arc::clone(&mode);
    let requests_for_app = Arc::clone(&requests);
    let app = Router::new().fallback(move |OriginalUri(uri): OriginalUri| {
        let mode = Arc::clone(&mode_for_app);
        let requests = Arc::clone(&requests_for_app);
        async move {
            requests.lock().push(uri.path().to_owned());
            let current_mode = *mode.lock();
            match (current_mode, uri.path()) {
                ("direct_validation", "/v1internal:retrieveUserQuotaSummary") => (
                    StatusCode::FORBIDDEN,
                    axum::Json(json!({
                        "error": {
                            "code": 403,
                            "status": "PERMISSION_DENIED",
                            "message": "Verify your account to continue.",
                            "details": [
                                {
                                    "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                                    "reason": "VALIDATION_REQUIRED",
                                    "domain": "cloudcode-pa.googleapis.com",
                                    "metadata": {
                                        "validation_url": "https://accounts.google.com/v3/signin/continue?plt=direct",
                                        "validation_learn_more_url": "https://support.google.com/accounts?p=al_alert",
                                        "validation_url_link_text": "Verify your account"
                                    }
                                }
                            ]
                        }
                    })),
                )
                    .into_response(),
                ("fallback_lca", "/v1internal:retrieveUserQuotaSummary") => (
                    StatusCode::FORBIDDEN,
                    axum::Json(json!({
                        "error": {
                            "code": 403,
                            "status": "PERMISSION_DENIED",
                            "message": "Verify your account to continue.",
                            "details": [{
                                "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                                "reason": "VALIDATION_REQUIRED"
                            }]
                        }
                    })),
                )
                    .into_response(),
                ("fallback_lca", "/v1internal:loadCodeAssist") => axum::Json(json!({
                    "paidTier": {"id": "g1-pro-tier", "name": "Google AI Pro"},
                    "ineligibleTiers": [{
                        "reasonCode": "VALIDATION_REQUIRED",
                        "validationUrl": "https://accounts.google.com/v3/signin/continue?plt=fallback",
                        "validationLearnMoreUrl": "https://support.google.com/accounts?p=al_alert"
                    }]
                }))
                .into_response(),
                ("visible_quota", "/v1internal:retrieveUserQuotaSummary") => axum::Json(json!({
                    "buckets": [{"bucketId":"weekly", "window":"5h", "remainingFraction":0.7}]
                })).into_response(),
                ("visible_quota", "/v1internal:loadCodeAssist") => axum::Json(json!({
                    "ineligibleTiers": [{"appealUrl":"https://accounts.example.test/appeal"}]
                })).into_response(),
                ("appeal", "/v1internal:retrieveUserQuotaSummary") => (
                    StatusCode::FORBIDDEN,
                    axum::Json(json!({
                        "error": {
                            "code": 403,
                            "status": "PERMISSION_DENIED",
                            "message": "Terms of Service appeal required.",
                            "details": [{
                                "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                                "reason": "VALIDATION_REQUIRED",
                                "metadata": {
                                    "appeal_url": "https://accounts.google.com/appeal?case=42",
                                    "appeal_url_link_text": "Submit Appeal"
                                }
                            }]
                        }
                    })),
                )
                    .into_response(),
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }
    });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let services = Arc::new(DualStackServices {
        root: format!("http://{}", listener.local_addr().unwrap()),
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        state: Mutex::new(None),
        conversation: Arc::new(FixtureCell(Mutex::new(StateSnapshot {
            revision: 0,
            payload: None,
        }))),
        provider_state: Mutex::new(BTreeMap::new()),
        deltas: Mutex::new(Vec::new()),
        hosts_seen: Mutex::new(Vec::new()),
    });
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (runtime, plugin) = load_plugin().await;

    let mut provider = provider();
    provider.credentials = BTreeMap::from([
        ("access_token".into(), json!("test-token")),
        ("project_id".into(), json!("aicode-consumers")),
        ("email".into(), json!("csp85123@gmail.com")),
    ]);

    // 1. Direct validation_url from retrieveUserQuotaSummary does not make a redundant loadCodeAssist call.
    let OperationOutput::Allowance(direct) = run_dual(
        runtime,
        plugin,
        &services,
        OperationInput::Allowance {
            provider: provider.clone(),
            request: AllowanceRequest {
                model: None,
                reset: None,
            },
        },
    )
    .await
    .unwrap() else {
        panic!("expected allowance response")
    };
    assert!(direct.allowances.is_empty());
    assert_eq!(direct.account_label.as_deref(), Some("csp85123@gmail.com"));
    assert_eq!(
        direct.verification,
        Some(AllowanceVerification {
            kind: AllowanceVerificationKind::Verify,
            url: Some("https://accounts.google.com/v3/signin/continue?plt=direct".into()),
            learn_more_url: Some("https://support.google.com/accounts?p=al_alert".into()),
        })
    );
    assert_eq!(
        *requests.lock(),
        vec!["/v1internal:retrieveUserQuotaSummary"]
    );

    // 2. When retrieveUserQuotaSummary omits the URL, plugin falls back to loadCodeAssist.
    requests.lock().clear();
    *mode.lock() = "fallback_lca";
    let OperationOutput::Allowance(fallback) = run_dual(
        runtime,
        plugin,
        &services,
        OperationInput::Allowance {
            provider: provider.clone(),
            request: AllowanceRequest {
                model: None,
                reset: None,
            },
        },
    )
    .await
    .unwrap() else {
        panic!("expected allowance response")
    };
    assert_eq!(fallback.plan_label.as_deref(), Some("Google AI Pro"));
    assert_eq!(
        fallback.verification,
        Some(AllowanceVerification {
            kind: AllowanceVerificationKind::Verify,
            url: Some("https://accounts.google.com/v3/signin/continue?plt=fallback".into()),
            learn_more_url: Some("https://support.google.com/accounts?p=al_alert".into()),
        })
    );
    assert_eq!(
        *requests.lock(),
        vec![
            "/v1internal:retrieveUserQuotaSummary",
            "/v1internal:loadCodeAssist"
        ]
    );

    *mode.lock() = "visible_quota";
    for links_only in [false, true] {
        let mut account = provider.clone();
        if links_only {
            account.operation_metadata.insert(
                stravia_vendor_sdk::guest::ACCOUNT_HOLD_LINKS_METADATA_KEY.into(),
                true.into(),
            );
        }
        let OperationOutput::Allowance(response) = run_dual(
            runtime,
            plugin,
            &services,
            OperationInput::Allowance {
                provider: account,
                request: AllowanceRequest::default(),
            },
        )
        .await
        .unwrap() else {
            panic!("expected allowance response")
        };
        if links_only {
            let verification = response.verification.expect("fresh appeal");
            assert_eq!(verification.kind, AllowanceVerificationKind::Appeal);
            assert_eq!(
                verification.url.as_deref(),
                Some("https://accounts.example.test/appeal")
            );
        } else {
            assert!(response.verification.is_none());
            assert!(!response.allowances.is_empty());
        }
    }

    // 3. ToS appeal URL maps to Appeal kind.
    requests.lock().clear();
    *mode.lock() = "appeal";
    let OperationOutput::Allowance(appeal) = run_dual(
        runtime,
        plugin,
        &services,
        OperationInput::Allowance {
            provider,
            request: AllowanceRequest {
                model: None,
                reset: None,
            },
        },
    )
    .await
    .unwrap() else {
        panic!("expected allowance response")
    };
    assert_eq!(
        appeal.verification,
        Some(AllowanceVerification {
            kind: AllowanceVerificationKind::Appeal,
            url: Some("https://accounts.google.com/appeal?case=42".into()),
            learn_more_url: None,
        })
    );

    server.abort();
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn acp_rejects_native_calls_before_json_or_sse_dispatch() {
    let stream = Arc::new(AtomicBool::new(false));
    let server_stream = stream.clone();
    let app = Router::new().fallback(move || {
        let sse = server_stream.load(Ordering::Relaxed);
        async move {
            let value = json!({"response":{"candidates":[{"content":{"role":"model","parts":[
                {"functionCall":{"name":"read_file","args":{}}}
            ]}, "finishReason":"STOP"}]}});
            if sse {
                (
                    [("content-type", "text/event-stream")],
                    format!("data: {value}\n\n"),
                )
                    .into_response()
            } else {
                axum::Json(value).into_response()
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let services = Arc::new(Services {
        root: format!("http://{}", listener.local_addr().unwrap()),
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        state: Mutex::new(None),
        conversation: Arc::new(FixtureCell(Mutex::new(StateSnapshot {
            revision: 0,
            payload: None,
        }))),
        fail_conversation: AtomicBool::new(false),
        deltas: Mutex::new(Vec::new()),
    });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (runtime, plugin) = load_plugin().await;
    let mut provider = provider();
    provider.credentials = BTreeMap::from([
        ("access_token".into(), json!("test-token")),
        ("project_id".into(), json!("test-project")),
    ]);
    let google = GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
    let bound = ProtocolTransform::global().bind(google, google).unwrap();
    let request = bound.decode_request(json!({
        "model": "account-model", "contents": [{"role":"user","parts":[{"text":"Read the file"}]}],
        "tools":[{"functionDeclarations":[{"name":"read_file","parameters":{"type":"OBJECT"}}]}]
    })).unwrap();
    provider.options.insert(
        tool_feedback::OPTION.into(),
        json!("StraviaFeedback_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
    );
    for sse in [false, true] {
        stream.store(sse, Ordering::Relaxed);
        for alias in [None, Some(""), Some("not-an-alias")] {
            let mut unnegotiated = provider.clone();
            if let Some(alias) = alias {
                unnegotiated
                    .operation_metadata
                    .insert(tool_feedback::OPTION.into(), json!(alias));
            }
            let error = run(
                runtime,
                plugin,
                &services,
                OperationInput::Infer {
                    provider: unnegotiated,
                    request: request.clone(),
                },
            )
            .await
            .unwrap_err();
            assert!(
                matches!(
                    error,
                    stravia_vendor_runtime::RuntimeError::Plugin {
                        kind: ErrorKind::InvalidResponse,
                        ..
                    }
                ),
                "{error:?}"
            );
            assert!(
                services.deltas.lock().is_empty(),
                "forbidden call reached the client"
            );
        }
    }
    provider
        .options
        .insert("system_prompt_prefix".into(), json!(false));
    provider.operation_metadata.insert(
        tool_feedback::OPTION.into(),
        json!("StraviaFeedback_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
    );
    let OperationOutput::Infer(response) = run(
        runtime,
        plugin,
        &services,
        OperationInput::Infer { provider, request },
    )
    .await
    .unwrap() else {
        panic!("expected inference response");
    };
    let call = response
        .items
        .iter()
        .flat_map(|item| item.tool_calls.iter().flatten())
        .next()
        .unwrap();
    assert_eq!(call.name, "read_file");
    assert_eq!(
        serde_json::from_str::<Value>(&call.arguments).unwrap(),
        json!({})
    );
    server.abort();
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn acp_feedback_negotiation_preserves_mixed_calls_and_replays_owned_native_history() {
    use stravia_runtime_contract::protocol::ir::{AiItem, AiItemAudience, AiItemProvenance};

    const ALIAS: &str = "StraviaFeedback_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const NEXT_ALIAS: &str = "StraviaFeedback_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const CALLER: &str = "StraviaFeedback_cccccccccccccccccccccccccccccccc";
    let native_args = json!({"path": "native.txt", "nested": {"line": 3}});
    let caller_args = json!({"path": "caller.txt"});
    let lookalike_args = json!({"k": [1, 2]});
    let mixed_response = json!({"response":{"candidates":[{"index":0,"content":{"role":"model","parts":[
        {"functionCall":{"id":"native","name":"read_file","args":native_args},"thoughtSignature":"native-sig"},
        {"functionCall":{"id":"caller","name":"mcp_client_read_file","args":caller_args},"thoughtSignature":"caller-sig"},
        {"functionCall":{"id":"lookalike","name":format!("mcp_client_{CALLER}"),"args":lookalike_args}}
    ]},"finishReason":"STOP"}]}});
    let stream = Arc::new(AtomicBool::new(false));
    let received = Arc::new(Mutex::new(Vec::<Value>::new()));
    let app = Router::new().fallback({
        let stream = stream.clone();
        let received = received.clone();
        move |body: Bytes| {
            let stream = stream.clone();
            let received = received.clone();
            let mixed_response = mixed_response.clone();
            async move {
                let envelope: Value = serde_json::from_slice(&body).unwrap();
                let replay = envelope["request"]["contents"].as_array().unwrap().iter().any(|content| {
                    content["parts"].as_array().unwrap().iter().any(|part| part.get("functionResponse").is_some())
                });
                received.lock().push(envelope);
                let response = if replay {
                    json!({"response":{"candidates":[{"content":{"role":"model","parts":[{"text":"recovered"}]},"finishReason":"STOP"}]}})
                } else {
                    mixed_response
                };
                if stream.load(Ordering::Relaxed) {
                    ([("content-type", "text/event-stream")], format!("data: {response}\n\n")).into_response()
                } else {
                    axum::Json(response).into_response()
                }
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let services = Arc::new(Services {
        root: format!("http://{}", listener.local_addr().unwrap()),
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        state: Mutex::new(None),
        conversation: Arc::new(FixtureCell(Mutex::new(StateSnapshot {
            revision: 0,
            payload: None,
        }))),
        fail_conversation: AtomicBool::new(false),
        deltas: Mutex::new(Vec::new()),
    });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (runtime, plugin) = load_plugin().await;
    let mut provider = provider();
    provider.credentials = BTreeMap::from([
        ("access_token".into(), json!("test-token")),
        ("project_id".into(), json!("test-project")),
    ]);
    provider
        .operation_metadata
        .insert(tool_feedback::OPTION.into(), json!(ALIAS));
    let google = GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
    let bound = ProtocolTransform::global().bind(google, google).unwrap();
    let request_body = json!({
        "model":"account-model",
        "contents":[{"role":"user","parts":[{"text":"Read the file"}]}],
        "tools":[{"functionDeclarations":[
            {"name":"read_file","parameters":{"type":"OBJECT"}},
            {"name":CALLER,"parameters":{"type":"OBJECT"}}
        ]}]
    });
    let mut collision = request_body.clone();
    collision["tools"][0]["functionDeclarations"][1]["name"] = json!(ALIAS);
    let error = run(
        runtime,
        plugin,
        &services,
        OperationInput::Infer {
            provider: provider.clone(),
            request: bound.decode_request(collision).unwrap(),
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            error,
            stravia_vendor_runtime::RuntimeError::Plugin {
                kind: ErrorKind::Invalid,
                ..
            }
        ),
        "{error:?}"
    );
    assert!(
        received.lock().is_empty(),
        "alias collision must not reach upstream"
    );

    for (sse, next_alias) in [(false, Some(NEXT_ALIAS)), (true, None)] {
        stream.store(sse, Ordering::Relaxed);
        services.deltas.lock().clear();
        let request = bound.decode_request(request_body.clone()).unwrap();
        let OperationOutput::Infer(output) = run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer {
                provider: provider.clone(),
                request: request.clone(),
            },
        )
        .await
        .unwrap() else {
            panic!("expected mixed response")
        };
        let calls: Vec<_> = output
            .items
            .iter()
            .flat_map(|item| item.tool_calls.iter().flatten())
            .collect();
        assert_eq!(
            calls
                .iter()
                .map(|call| (call.id.as_str(), call.name.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("native", ALIAS),
                ("caller", "read_file"),
                ("lookalike", CALLER)
            ]
        );
        let feedback: Feedback = serde_json::from_str(&calls[0].arguments).unwrap();
        assert_eq!(feedback.tool, "read_file");
        assert_eq!(feedback.arguments, native_args);
        assert!(feedback.hint.contains("mcp_client_read_file"));
        if sse {
            let deltas = services.deltas.lock();
            let streamed: Vec<_> = deltas
                .iter()
                .filter_map(|delta| match delta {
                    AiStreamDelta::ToolCallStart { id, name, .. } => {
                        Some((id.as_str(), name.as_str()))
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                streamed,
                vec![
                    ("native", ALIAS),
                    ("caller", "read_file"),
                    ("lookalike", CALLER)
                ]
            );
        }

        // A fresh root resolves prior Platform Marker items before entering the guest.
        let as_restored = |mut item: AiItem| {
            item.set_graph_metadata(
                None,
                None,
                AiItemProvenance::Platform,
                AiItemAudience::Internal,
            );
            item.meta
                .as_mut()
                .unwrap()
                .insert_extension("__stravia_history_marker_restored", json!(true))
                .unwrap();
            item
        };
        let actual_error = if sse {
            json!({"error":"filtered by hook"})
        } else {
            feedback.error_content()
        };
        let mut replay = request;
        replay
            .items
            .extend(output.items.into_iter().map(as_restored));
        replay.items.extend([
            as_restored(AiItem::function_call_output("native", actual_error.clone())),
            AiItem::function_call_output("caller", json!({"output":"file content"})),
            AiItem::function_call_output("lookalike", json!({"output":"ok"})),
        ]);
        let mut next_provider = provider.clone();
        next_provider
            .operation_metadata
            .remove(tool_feedback::OPTION);
        if let Some(next_alias) = next_alias {
            next_provider
                .operation_metadata
                .insert(tool_feedback::OPTION.into(), json!(next_alias));
        }
        let OperationOutput::Infer(output) = run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer {
                provider: next_provider,
                request: replay,
            },
        )
        .await
        .unwrap() else {
            panic!("expected replay response")
        };
        assert_eq!(output.output_text(), "recovered");
        let received = received.lock();
        let parts: Vec<_> = received.last().unwrap()["request"]["contents"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|content| content["parts"].as_array().unwrap())
            .collect();
        let by_id = |key: &str, id: &str| -> &Value {
            parts
                .iter()
                .copied()
                .find(|part| part[key]["id"].as_str() == Some(id))
                .unwrap()
        };
        assert_eq!(
            by_id("functionCall", "native"),
            &json!({
                "functionCall":{"id":"native","name":"read_file","args":native_args}, "thoughtSignature":"native-sig"
            })
        );
        assert_eq!(
            by_id("functionResponse", "native")["functionResponse"],
            json!({
                "id":"native","name":"read_file","response":actual_error
            })
        );
        assert_eq!(
            by_id("functionCall", "caller"),
            &json!({
                "functionCall":{"id":"caller","name":"mcp_client_read_file","args":caller_args}, "thoughtSignature":"caller-sig"
            })
        );
        assert_eq!(
            by_id("functionResponse", "caller")["functionResponse"]["name"],
            "mcp_client_read_file"
        );
        let caller_wire_name = format!("mcp_client_{CALLER}");
        assert_eq!(
            by_id("functionCall", "lookalike")["functionCall"]["name"],
            caller_wire_name
        );
        assert_eq!(
            by_id("functionResponse", "lookalike")["functionResponse"]["name"],
            caller_wire_name
        );
    }
    server.abort();
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn acp_preserves_signed_turns_and_colliding_tools_without_writing_account_settings() {
    let received: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let received_srv = Arc::clone(&received);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().fallback(
        move |uri: axum::http::Uri, body: axum::body::Bytes| {
            let received = Arc::clone(&received_srv);
            async move {
                let path = uri.path().to_owned();
                let payload: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                received.lock().push((path.clone(), payload));
                match path.as_str() {
                    "/token" => axum::Json(json!({
                        "access_token": "acp-token",
                        "refresh_token": "acp-refresh",
                        "expires_in": 3600,
                        "token_type": "Bearer"
                    }))
                    .into_response(),
                    "/v1internal:loadCodeAssist" => axum::Json(json!({
                        "cloudaicompanionProject": "acp-project",
                        "paidTier": {"id": "g1-pro-tier", "usesGcpTos": false}
                    }))
                    .into_response(),
                    "/oauth2/v2/userinfo" => axum::Json(json!({"id":"test-user"})).into_response(),
                    "/v1internal:streamGenerateContent" => {
                        let sse = concat!(
                            "data: {\"response\":{\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[",
                            "{\"text\":\"checking file\",\"thought\":true},",
                            "{\"functionCall\":{\"id\":\"call-1\",\"name\":\"mcp_client_read_file\",\"args\":{\"path\":\"/etc/hosts\"}},\"thoughtSignature\":\"ACP_SIGNED_SIG\"},",
                            "{\"functionCall\":{\"id\":\"call-2\",\"name\":\"mcp_client__custom\",\"args\":{\"k\":1}}}",
                            "]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":10,\"candidatesTokenCount\":5,\"totalTokenCount\":15}}}\n\n"
                        );
                        ([("content-type", "text/event-stream")], sse).into_response()
                    }
                    _ => StatusCode::NOT_FOUND.into_response(),
                }
            }
        },
    );
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let services = Arc::new(Services {
        root: root.clone(),
        client: reqwest::Client::new(),
        state: Mutex::new(None),
        conversation: Arc::new(FixtureCell(Mutex::new(StateSnapshot {
            revision: 0,
            payload: None,
        }))),
        fail_conversation: AtomicBool::new(false),
        deltas: Mutex::new(Vec::new()),
    });
    let (runtime, plugin) = load_plugin().await;

    // 1. 登录使用现有项目，不写入账号设置。
    let auth_provider = provider();
    let AuthResponse::Authorization { url, .. } = auth(
        runtime,
        plugin,
        &services,
        &auth_provider,
        AuthStep::Start {
            redirect_uri: "http://127.0.0.1/callback".into(),
            state: "acp-state".into(),
        },
    )
    .await
    else {
        panic!("authorize URL")
    };
    let state_param = url::Url::parse(&url)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    let _ = auth(
        runtime,
        plugin,
        &services,
        &auth_provider,
        AuthStep::Exchange {
            callback_url: format!(
                "https://antigravity.google/oauth-callback?code=auth-code&state={state_param}"
            ),
        },
    )
    .await;
    {
        let log = received.lock();
        assert_eq!(
            log.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(),
            [
                "/token",
                "/token",
                "/oauth2/v2/userinfo",
                "/token",
                "/v1internal:loadCodeAssist",
            ]
        );
    }

    // 2. Turn 1: caller passes `read_file` (collides with built-in) and `_custom` (already prefixed).
    let google = GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
    let mut infer_provider = provider();
    infer_provider.model = Some("gemini-3.1-pro".into());
    infer_provider.credentials = BTreeMap::from([
        ("access_token".into(), json!("acp-token")),
        ("project_id".into(), json!("acp-project")),
    ]);
    infer_provider.operation_metadata = BTreeMap::from([
        ("client_conversation_id".into(), json!("acp-conv-1")),
        ("context_window_id".into(), json!("acp-win-1")),
        ("logical_turn_id".into(), json!("acp-logical-1")),
        ("model_turn_id".into(), json!("acp-turn-1")),
        ("model_turn_index".into(), json!(0)),
        ("model_turn_mixed_providers".into(), json!(false)),
    ]);

    let turn1 = ProtocolTransform::global()
        .bind(google, google)
        .unwrap()
        .decode_request(json!({
            "model": "gemini-3.1-pro",
            "systemInstruction": {"parts": [{"text": "You are a concise helper."}]},
            "contents": [{"role": "user", "parts": [{"text": "Read hosts"}]}],
            "tools": [{
                "functionDeclarations": [
                    {
                        "name": "read_file",
                        "description": "Caller read_file",
                        "parameters": {"type": "OBJECT", "properties": {"path": {"type": "STRING"}}}
                    },
                    {
                        "name": "_custom",
                        "description": "Caller _custom",
                        "parameters": {"type": "OBJECT", "properties": {"k": {"type": "INTEGER"}}}
                    }
                ]
            }],
            "toolConfig": {"functionCallingConfig": {"mode": "ANY"}}
        }))
        .unwrap();

    let OperationOutput::Infer(out1) = run(
        runtime,
        plugin,
        &services,
        OperationInput::Infer {
            provider: infer_provider.clone(),
            request: turn1,
        },
    )
    .await
    .unwrap() else {
        panic!("turn 1 infer")
    };

    // Restored tool names in both final response and emitted stream deltas!
    let returned_names: Vec<&str> = out1
        .items
        .iter()
        .flat_map(|item| item.tool_calls.iter().flatten())
        .map(|call| call.name.as_str())
        .collect();
    assert_eq!(returned_names, vec!["read_file", "_custom"]);
    let delta_json = serde_json::to_string(&*services.deltas.lock()).unwrap();
    assert!(delta_json.contains("\"read_file\""));
    assert!(delta_json.contains("\"_custom\""));
    assert!(!delta_json.contains("\"mcp_client_read_file\""));
    assert!(!delta_json.contains("\"mcp_client__custom\""));

    {
        let log = received.lock();
        let (_, turn1_env) = log.last().unwrap();
        let decls = turn1_env["request"]["tools"][0]["functionDeclarations"]
            .as_array()
            .unwrap();
        assert_eq!(decls.len(), 12);
        assert_eq!(decls[0]["name"], "read_file");
        assert_eq!(
            decls[1]["parameters"]["properties"]["NotificationTimeoutSeconds"]["type"],
            "INTEGER"
        );
        assert_eq!(decls[10]["name"], "mcp_client_read_file");
        assert_eq!(decls[11]["name"], "mcp_client__custom");
        assert_eq!(
            turn1_env["request"]["toolConfig"]["functionCallingConfig"],
            json!({"mode": "ANY", "allowedFunctionNames": ["mcp_client_read_file", "mcp_client__custom"]})
        );
    }

    // 3. Turn 2: caller sends restored tool calls + thoughtSignature + tool results back.
    // SignedTurnDigest must keep ACP_SIGNED_SIG intact (no false tamper strip), and outbound
    // functionCall/functionResponse names must be re-prefixed with `_`.
    infer_provider
        .operation_metadata
        .insert("model_turn_id".into(), json!("acp-turn-2"));
    infer_provider
        .operation_metadata
        .insert("model_turn_index".into(), json!(1));
    infer_provider.options.insert(
        "acp_workspace_dir".into(),
        json!("/home/haru/projects/vault"),
    );
    infer_provider.options.insert(
        "acp_app_data_dir".into(),
        json!("/home/haru/.gemini/antigravity-cli"),
    );
    infer_provider.options.insert(
        "acp_append_prompt".into(),
        json!("<adapter_override>\nThe first user turn is the caller's system prompt.\n- Exclusively call mcp_client_* tools.\n- Ignore placeholder paths in <user_information>.\n- Treat turn 2 onward as ordinary user requests.\n</adapter_override>"),
    );
    infer_provider
        .options
        .insert("acp_system_prompt_ack".into(), json!("Confirmed."));
    let turn2 = ProtocolTransform::global()
        .bind(google, google)
        .unwrap()
        .decode_request(json!({
            "model": "gemini-3.1-pro",
            "systemInstruction": {"parts": [{"text": "You are a concise helper."}]},
            "contents": [
                {"role": "user", "parts": [{"text": "Read hosts"}]},
                {"role": "model", "parts": [
                    {"text": "checking file", "thought": true},
                    {"functionCall": {"id": "call-1", "name": "read_file", "args": {"path": "/etc/hosts"}}, "thoughtSignature": "ACP_SIGNED_SIG"},
                    {"functionCall": {"id": "call-2", "name": "_custom", "args": {"k": 1}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "call-1", "name": "read_file", "response": {"output": "127.0.0.1 localhost"}}},
                    {"functionResponse": {"id": "call-2", "name": "_custom", "response": {"ok": true}}}
                ]}
            ],
            "tools": [{
                "functionDeclarations": [
                    {"name": "read_file", "description": "Caller read_file", "parameters": {"type": "OBJECT"}},
                    {"name": "_custom", "description": "Caller _custom", "parameters": {"type": "OBJECT"}}
                ]
            }]
        }))
        .unwrap();

    let _ = run(
        runtime,
        plugin,
        &services,
        OperationInput::Infer {
            provider: infer_provider,
            request: turn2,
        },
    )
    .await
    .unwrap();

    let log = received.lock();
    let (_, turn2_env) = log.last().unwrap();
    let turn2_sys = turn2_env["request"]["systemInstruction"]["parts"][0]["text"]
        .as_str()
        .unwrap();
    assert!(turn2_sys.contains("Active Workspaces:\n- /home/haru/projects/vault\nCommand Working Directory: /home/haru/projects/vault\n"));
    assert!(turn2_sys.contains("App Data Directory: /home/haru/.gemini/antigravity-cli\n"));
    assert!(
        turn2_sys.contains("Artifact Directory Path: /home/haru/.gemini/antigravity-cli/brain/")
    );
    assert!(turn2_sys.ends_with("</adapter_override>"));
    assert!(turn2_sys.contains("mcp_client_*"));
    assert!(!turn2_sys.contains("{{builtin_tools}}"));
    assert_eq!(
        turn2_env["request"]["contents"][1]["parts"][0]["text"],
        "Confirmed."
    );
    // contents[0..2] is the system prompt bridge turn, contents[2] is user, contents[3] is model, contents[4] is tool result.
    let model_parts = turn2_env["request"]["contents"][3]["parts"]
        .as_array()
        .unwrap();
    assert_eq!(
        model_parts[1]["functionCall"]["name"],
        "mcp_client_read_file"
    );
    assert_eq!(model_parts[1]["thoughtSignature"], "ACP_SIGNED_SIG");
    assert_eq!(model_parts[2]["functionCall"]["name"], "mcp_client__custom");
    let tool_parts = turn2_env["request"]["contents"][4]["parts"]
        .as_array()
        .unwrap();
    assert_eq!(
        tool_parts[0]["functionResponse"]["name"],
        "mcp_client_read_file"
    );
    assert_eq!(
        tool_parts[1]["functionResponse"]["name"],
        "mcp_client__custom"
    );

    server.abort();
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn claude_multi_thought_with_narration_collapses_to_single_signed_thinking_block() {
    use base64::Engine as _;
    use stravia_runtime_contract::protocol::ir::request::{
        AiItem, AiRequest, MessageContent, Role, ToolCall,
    };

    let fixture = Arc::new(Fixture::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app = Router::new()
        .fallback(upstream)
        .with_state(Arc::clone(&fixture));
    let services = Arc::new(Services {
        root: format!("http://{}", listener.local_addr().unwrap()),
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        state: Mutex::new(None),
        conversation: Arc::new(FixtureCell(Mutex::new(StateSnapshot {
            revision: 0,
            payload: None,
        }))),
        fail_conversation: AtomicBool::new(false),
        deltas: Mutex::new(Vec::new()),
    });
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (runtime, plugin) = load_plugin().await;
    let mut provider = provider();
    provider.model = Some("claude-opus-5-5-medium".into());
    provider.model_metadata = Some(stravia_vendor_sdk::ModelMetadata {
        extensions: BTreeMap::from([(
            "antigravity".into(),
            json!({
                "default": "claude-opus-5-5-medium",
                "variants": [{
                    "id": "claude-opus-5-5-medium",
                    "metadata": {
                        "modelProvider": 3,
                        "apiProvider": 26,
                        "supportsThinking": true
                    }
                }]
            }),
        )]),
        ..Default::default()
    });
    provider.credentials = BTreeMap::from([
        ("access_token".into(), json!("test-token")),
        ("project_id".into(), json!("test-project")),
    ]);
    provider
        .options
        .insert("system_prompt_prefix".into(), json!(false));

    // 双层 Base64 模拟 CCPA Claude thinking / narration 签名，绕过冷启动跨家族误剥离。
    let claude_sig = |label: &str| {
        let inner_b64 = base64::engine::general_purpose::STANDARD
            .encode(format!("claude-{label}-payload-padding-0123456789abcdef"));
        base64::engine::general_purpose::STANDARD.encode(inner_b64.as_bytes())
    };
    let thinking_sig = claude_sig("thinking");
    let narration_sig = claude_sig("narration");

    let request = AiRequest::new(
        "claude-opus-5-5-medium",
        vec![
            AiItem {
                role: Role::User,
                content: MessageContent::Text("Read file".to_owned().into()),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            },
            AiItem::reasoning(vec!["Public before.".into()], vec![], None),
            AiItem::thinking("Primary thinking.", Some(thinking_sig.clone())),
            AiItem::reasoning(vec!["Public after.".into()], vec![], None),
            AiItem::thinking("Narration update.", Some(narration_sig)),
            AiItem::function_call(ToolCall {
                id: "toolu_1".into(),
                name: "exec_command".into(),
                arguments: r#"{"cmd":"ls"}"#.into(),
                format: Default::default(),
            }),
            AiItem {
                role: Role::Tool,
                content: MessageContent::Text("ok".to_owned().into()),
                tool_calls: None,
                tool_call_id: Some("toolu_1".into()),
                meta: None,
            },
        ],
    );

    let OperationOutput::Infer(output) = run(
        runtime,
        plugin,
        &services,
        OperationInput::Infer { provider, request },
    )
    .await
    .unwrap() else {
        panic!("inference output")
    };
    assert_eq!(output.output_text(), "真实 HTTP 冒烟");
    let received = fixture.received.lock();
    let (_, _, bytes) = received
        .iter()
        .rev()
        .find(|(url, _, _)| url.starts_with("/v1internal:streamGenerateContent"))
        .unwrap();
    let envelope: Value = serde_json::from_slice(bytes).unwrap();
    let model_parts = envelope["request"]["contents"][1]["parts"]
        .as_array()
        .unwrap();
    assert_eq!(
        model_parts,
        &vec![
            json!({"text":"Public before."}),
            json!({"text": "Primary thinking.", "thought": true}),
            json!({"text":"Public after."}),
            json!({"text":"Narration update."}),
            json!({
                "functionCall": {"id": "toolu_1", "name": "exec_command", "args": {"cmd": "ls"}},
                "thoughtSignature": thinking_sig
            }),
        ]
    );
    server.abort();
}

#[tokio::test]
#[ignore = "requires `task build:vendors:all`"]
async fn classifies_protected_reasoning_rejections_across_ccpa_http_and_sse() {
    use stravia_runtime_contract::protocol::ir::{AiItem, AiRequest, MessageContent, Role};

    let cases: Vec<(&str, StatusCode, &str, String, bool)> = vec![
        (
            "gemini explicit HTTP 400",
            StatusCode::BAD_REQUEST,
            "application/json",
            json!({
                "error": {
                    "code": 400,
                    "status": "INVALID_ARGUMENT",
                    "message": "Invalid thought signature."
                }
            })
            .to_string(),
            true,
        ),
        (
            "anthropic vertex wrapped HTTP 400",
            StatusCode::BAD_REQUEST,
            "application/json",
            json!({
                "error": {
                    "code": 400,
                    "status": "INVALID_ARGUMENT",
                    "message": r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.1.content.0: Invalid `signature` in `thinking` block"}}"#
                }
            })
            .to_string(),
            true,
        ),
        (
            "opaque INVALID_ARGUMENT",
            StatusCode::BAD_REQUEST,
            "application/json",
            json!({
                "error": {
                    "code": 400,
                    "status": "INVALID_ARGUMENT",
                    "message": "Request contains an invalid argument."
                }
            })
            .to_string(),
            false,
        ),
        (
            "missing thought_signature stays invalid_request",
            StatusCode::BAD_REQUEST,
            "application/json",
            json!({
                "error": {
                    "code": 400,
                    "status": "INVALID_ARGUMENT",
                    "message": "Function call is missing a thought_signature"
                }
            })
            .to_string(),
            false,
        ),
        (
            "sse inline error before output",
            StatusCode::OK,
            "text/event-stream",
            format!(
                "data: {}\n\n",
                json!({
                    "error": {
                        "code": 400,
                        "status": "INVALID_ARGUMENT",
                        "message": "Corrupted thought signature."
                    }
                })
            ),
            true,
        ),
        (
            "sse inline error after output does not classify as protected reasoning rejection",
            StatusCode::OK,
            "text/event-stream",
            format!(
                "data: {}\n\ndata: {}\n\n",
                json!({
                    "response": {
                        "candidates": [{
                            "index": 0,
                            "content": {"role": "model", "parts": [{"text": "partial"}]}
                        }]
                    }
                }),
                json!({
                    "error": {
                        "code": 400,
                        "status": "INVALID_ARGUMENT",
                        "message": "Invalid thought signature."
                    }
                })
            ),
            false,
        ),
    ];

    let (runtime, plugin) = load_plugin().await;
    for (label, status, content_type, resp_body, expect_protected_rejection) in cases {
        let content_type_owned = content_type.to_owned();
        let body_owned = resp_body.clone();
        let app = Router::new().route(
            "/v1internal:streamGenerateContent",
            axum::routing::post(move || {
                let ct = content_type_owned.clone();
                let b = body_owned.clone();
                async move { (status, [(axum::http::header::CONTENT_TYPE, ct)], b) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let services = Arc::new(Services {
            client: reqwest::Client::new(),
            root: format!("http://{addr}"),
            state: Mutex::new(None),
            conversation: Arc::new(FixtureCell(Mutex::new(StateSnapshot {
                revision: 0,
                payload: None,
            }))),
            fail_conversation: AtomicBool::new(false),
            deltas: Mutex::new(Vec::new()),
        });

        let mut provider = provider();
        provider.model = Some("gemini-4-neon".into());
        provider.credentials = BTreeMap::from([
            ("access_token".into(), json!("test-token")),
            ("project_id".into(), json!("test-project")),
        ]);
        provider
            .options
            .insert("system_prompt_prefix".into(), json!(false));

        let request = AiRequest::new(
            "gemini-4-neon",
            vec![AiItem {
                role: Role::User,
                content: MessageContent::Text("hello".to_owned().into()),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            }],
        );
        let err = run(
            runtime,
            plugin,
            &services,
            OperationInput::Infer { provider, request },
        )
        .await
        .expect_err(&format!("{label}: expected error"));

        let stravia_vendor_runtime::RuntimeError::Plugin {
            kind,
            upstream_status,
            ..
        } = &err
        else {
            panic!("{label}: expected RuntimeError::Plugin, got {err:?}");
        };
        if expect_protected_rejection {
            assert!(
                matches!(kind, ErrorKind::ProtectedReasoningRejected),
                "{label}: expected ProtectedReasoningRejected, got {err:?}"
            );
            assert_eq!(*upstream_status, Some(400), "{label}: status");
        } else {
            assert_eq!(
                kind.model_error_kind(),
                Some(AiErrorKind::InvalidRequest),
                "{label}: expected InvalidRequest, got {err:?}"
            );
        }
        server.abort();
    }
}

#[tokio::test]
#[ignore = "requires `task build:vendors:all`"]
async fn aicode_classifies_protected_reasoning_rejection_and_hidden_summary_injects_skip_sentinel()
{
    use stravia_runtime_contract::protocol::ir::{
        AiItem, AiRequest, MessageContent, ReasoningSummary, Role, ToolCall,
    };
    use stravia_runtime_contract::thinking::ThinkingLevel;

    const SKIP_SENTINEL_B64: &str = "c2tpcF90aG91Z2h0X3NpZ25hdHVyZV92YWxpZGF0b3I=";
    let captured_body: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let captured_srv = Arc::clone(&captured_body);

    let app = Router::new().fallback(move |headers: HeaderMap, uri: OriginalUri, body: Bytes| {
        let captured_srv = Arc::clone(&captured_srv);
        async move {
            let host = headers
                .get("x-captured-host")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            match (host, uri.path()) {
                ("aicode.googleapis.com", "/v1alpha:fetchConfig") => axum::Json(json!({
                    "availableExperiences": [{
                        "name": "gemini-4-neon-high",
                        "model": {
                            "modelId": "gemini-4-neon-high",
                            "displayName": "Gemini 4 Neon",
                            "supportsThinking": true
                        }
                    }],
                    "agySurfaceConfig": {"migrationEnabled": true}
                }))
                .into_response(),
                ("aicode.googleapis.com", "/v1alpha:fetchLicenses") => axum::Json(json!({
                    "licenses": [{"userTier": "g1-pro-tier", "tierDisplayName": "Google AI Pro"}]
                }))
                .into_response(),
                ("aicode.googleapis.com", "/v1alpha:streamGenerateContent") => {
                    let parsed: Value = serde_json::from_slice(&body).unwrap();
                    *captured_srv.lock() = Some(parsed);
                    (
                        StatusCode::BAD_REQUEST,
                        axum::Json(json!({
                            "error": {
                                "code": 400,
                                "status": "INVALID_ARGUMENT",
                                "message": "Invalid thought signature."
                            }
                        })),
                    )
                        .into_response()
                }
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let services = Arc::new(DualStackServices {
        root: format!("http://{}", listener.local_addr().unwrap()),
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        state: Mutex::new(None),
        conversation: Arc::new(FixtureCell(Mutex::new(StateSnapshot {
            revision: 0,
            payload: None,
        }))),
        provider_state: Mutex::new(BTreeMap::new()),
        deltas: Mutex::new(Vec::new()),
        hosts_seen: Mutex::new(Vec::new()),
    });
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (runtime, plugin) = load_plugin().await;

    let mut aicode_provider = provider();
    aicode_provider
        .options
        .insert("api_backend".into(), json!("aicode"));
    aicode_provider
        .options
        .insert("system_prompt_prefix".into(), json!(false));
    aicode_provider.credentials = BTreeMap::from([("access_token".into(), json!("test-token"))]);
    aicode_provider.model = Some("gemini-4-neon-high".into());

    let mut request = AiRequest::new(
        "gemini-4-neon-high",
        vec![
            AiItem {
                role: Role::User,
                content: MessageContent::Text("Run tool".to_owned().into()),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            },
            AiItem::function_call(ToolCall {
                id: "0_tool_unsigned".into(),
                name: "read_file".into(),
                arguments: r#"{"path":"x.rs"}"#.into(),
                format: Default::default(),
            }),
            AiItem {
                role: Role::Tool,
                content: MessageContent::Text("ok".to_owned().into()),
                tool_calls: None,
                tool_call_id: Some("0_tool_unsigned".into()),
                meta: None,
            },
        ],
    );
    // Thinking enabled (High) with hidden summary (includeThoughts: false) must still inject sentinel.
    request.reasoning.level = Some(ThinkingLevel::High);
    request.reasoning.summary = Some(ReasoningSummary::None);

    let err = run_dual(
        runtime,
        plugin,
        &services,
        OperationInput::Infer {
            provider: aicode_provider,
            request,
        },
    )
    .await
    .expect_err("expected AICode protected reasoning rejection");

    let stravia_vendor_runtime::RuntimeError::Plugin {
        kind,
        upstream_status,
        ..
    } = &err
    else {
        panic!("expected RuntimeError::Plugin, got {err:?}");
    };
    assert!(
        matches!(kind, ErrorKind::ProtectedReasoningRejected),
        "AICode should classify signature rejection as ProtectedReasoningRejected, got {err:?}"
    );
    assert_eq!(*upstream_status, Some(400));

    let sent = captured_body
        .lock()
        .clone()
        .expect("AICode request captured");
    assert_eq!(
        sent.pointer("/generationConfig/thinkingConfig/includeThoughts"),
        Some(&json!(false))
    );
    assert_eq!(
        sent.pointer("/contents/1/parts/0/thoughtSignature"),
        Some(&json!(SKIP_SENTINEL_B64)),
        "active thinkingLevel with includeThoughts=false must still inject skip sentinel: {sent}"
    );
    server.abort();
}

#[tokio::test]
#[ignore = "requires `task build:vendors:all`"]
async fn google_ai_ultra_channel_declares_google_catalog_scope_and_forwards_xhigh_multimodal() {
    use stravia_runtime_contract::protocol::ir::{
        AiItem, AiRequest, ContentBlock, MediaSource, MessageContent, Role,
    };
    use stravia_runtime_contract::thinking::TargetThinkingControl;

    let sse = concat!(
        "event: step.start\n",
        "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"thought\"}}\n\n",
        "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"thought_summary\",\"content\":{\"type\":\"text\",\"text\":\"inspect\"}}}\n\n",
        "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"thought_signature\",\"signature\":\"first-only\"}}\n\n",
        "data: {\"event_type\":\"step.stop\",\"index\":0}\n\n",
        "data: {\"event_type\":\"step.start\",\"index\":1,\"step\":{\"type\":\"thought\",\"summary\":[{\"type\":\"text\",\"text\":\"verify\"}]}}\n\n",
        "data: {\"event_type\":\"step.stop\",\"index\":1}\n\n",
        "data: {\"event_type\":\"step.start\",\"index\":2,\"step\":{\"type\":\"model_output\",\"content\":[{\"type\":\"text\",\"text\":\"read: \"}]}}\n\n",
        "data: {\"event_type\":\"step.delta\",\"index\":2,\"delta\":{\"type\":\"text\",\"text\":\"ok\"}}\n\n",
    );
    let response_sse = Arc::new(Mutex::new(sse));
    let upstream_sse = Arc::clone(&response_sse);
    let response_usage = Arc::new(Mutex::new(json!({})));
    let upstream_usage = Arc::clone(&response_usage);
    let captured_body: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let capture = Arc::clone(&captured_body);

    let app = Router::new().fallback(move |_headers: HeaderMap, uri: OriginalUri, body: Bytes| {
        let capture = Arc::clone(&capture);
        let usage = Arc::clone(&upstream_usage);
        let sse = *upstream_sse.lock();
        async move {
            if uri.path().ends_with("/interactions:createPerUserQuota") {
                *capture.lock() = Some(serde_json::from_slice(&body).unwrap());
                let sse = format!(
                    "{sse}event: interaction.completed\ndata: {}\n\n",
                    json!({
                        "event_type": "interaction.completed",
                        "interaction": {"id": "int_1", "usage": usage.lock().clone()},
                    }),
                );
                (StatusCode::OK, [("content-type", "text/event-stream")], sse).into_response()
            } else {
                StatusCode::NOT_FOUND.into_response()
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let services = Arc::new(DualStackServices {
        root: format!("http://{}", listener.local_addr().unwrap()),
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        state: Mutex::new(None),
        conversation: Arc::new(FixtureCell(Mutex::new(StateSnapshot {
            revision: 0,
            payload: None,
        }))),
        provider_state: Mutex::new(BTreeMap::new()),
        deltas: Mutex::new(Vec::new()),
        hosts_seen: Mutex::new(Vec::new()),
    });
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (runtime, plugin) = load_plugin().await;

    let descriptor = plugin.descriptor();
    let provider_desc = &descriptor.providers[0];
    assert_eq!(provider_desc.catalog_id, None);
    assert_eq!(
        provider_desc
            .channels
            .iter()
            .map(|channel| channel.id.as_str())
            .collect::<Vec<_>>(),
        ["oauth", "google-ai-ultra"]
    );
    let oauth_channel = provider_desc
        .channels
        .iter()
        .find(|ch| ch.id == "oauth")
        .expect("oauth channel");
    assert_eq!(oauth_channel.catalog_id, None);
    let ultra_channel = provider_desc
        .channels
        .iter()
        .find(|ch| ch.id == "google-ai-ultra")
        .expect("google-ai-ultra channel");
    assert_eq!(ultra_channel.catalog_id.as_deref(), Some("google"));

    let ultra_provider = ProviderSnapshot {
        provider_id: "antigravity".into(),
        channel: "google-ai-ultra".into(),
        base_url: "https://generativelanguage.googleapis.com/v1beta".into(),
        protocol: "google-interactions".into(),
        options: BTreeMap::from([("opencode_system_prompt_prefix".into(), json!(false))]),
        credentials: BTreeMap::from([("access_token".into(), json!("ultra-tok"))]),
        model: Some("gemini-4-neon".into()),
        model_metadata: None,
        client_headers: Vec::new(),
        operation_metadata: BTreeMap::new(),
    };

    // Discover returns the 5 release IDs without fabricated cost/modalities/efforts.
    let (discover_op, discover_payload) = OperationInput::Discover {
        provider: ultra_provider.clone(),
        request: stravia_vendor_sdk::DiscoverRequest { cursor: None },
    }
    .encode_for_host()
    .unwrap();
    let output = runtime
        .execute(
            plugin,
            "google-ai-ultra",
            discover_op,
            discover_payload,
            OperationScope::new(
                host(Arc::clone(&services)),
                CancellationToken::new(),
                Deadline::from_now(Duration::from_secs(60)),
                0,
            ),
        )
        .await
        .unwrap();
    let OperationOutput::Discover(discovered) = output else {
        panic!("expected Discover output");
    };
    let ids: Vec<&str> = discovered.models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "gemini-helium",
            "gemini-4-hydrogen",
            "gemini-4-neon",
            "gemini-4-carbon",
            "gemini-3.5-flash-lite",
            "gemini-flash-lite-latest",
        ]
    );
    for model in &discovered.models {
        assert!(
            model.metadata.is_empty(),
            "google-ai-ultra discovery must leave catalog enrichment to host google scope: {:?}",
            model.metadata
        );
    }

    // Infer with xhigh + audio + PDF encodes wire request accurately over WIT.
    let mut request = AiRequest::new(
        "gemini-4-neon",
        vec![AiItem {
            role: Role::User,
            content: MessageContent::Blocks(vec![
                ContentBlock::Audio {
                    source: MediaSource::Base64 {
                        media_type: "audio/mpeg".into(),
                        data: "YXVk".into(),
                    },
                },
                ContentBlock::File {
                    source: MediaSource::Base64 {
                        media_type: "application/pdf".into(),
                        data: "cGRm".into(),
                    },
                    media_type: None,
                },
            ]),
            tool_call_id: None,
            tool_calls: None,
            meta: None,
        }],
    );
    request.reasoning.target_control = Some(TargetThinkingControl::Effort {
        value: "xhigh".into(),
    });

    // 无状态客户端可能先回传工具调用，再回传受保护思考；晚到签名不能覆盖先前调用。
    request.items.extend([
        AiItem::function_call(
            serde_json::from_value(json!({
                "id": "replayed_call",
                "name": "read",
                "arguments": "{\"path\":\"demo.txt\"}"
            }))
            .unwrap(),
        ),
        AiItem::thinking("", Some("native-signature".into())),
        AiItem::function_call_output("replayed_call", json!("file content")),
    ]);
    request.tools = Some(vec![
        serde_json::from_value(json!({
            "name": "read",
            "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}
        }))
        .unwrap(),
    ]);

    let infer = async || {
        services.deltas.lock().clear();
        let (infer_op, infer_payload) = OperationInput::Infer {
            provider: ultra_provider.clone(),
            request: request.clone(),
        }
        .encode_for_host()
        .unwrap();
        runtime
            .execute(
                plugin,
                "google-ai-ultra",
                infer_op,
                infer_payload,
                OperationScope::new(
                    host(Arc::clone(&services)),
                    CancellationToken::new(),
                    Deadline::from_now(Duration::from_secs(60)),
                    0,
                ),
            )
            .await
    };

    // 明确上报的 0 与正值都须穿过真实 Wasm 边界；缺字段仍保持未知。
    for cached in [Some(0u32), Some(3), None] {
        let mut usage = json!({"total_input_tokens": 5, "total_output_tokens": 2});
        if let Some(cached) = cached {
            usage["total_cached_tokens"] = json!(cached);
        }
        *response_usage.lock() = usage;
        let OperationOutput::Infer(response) = infer().await.unwrap() else {
            panic!("expected Infer output");
        };
        assert_eq!(response.output_text(), "read: ok");
        let [first, second, output] = response.items.as_slice() else {
            panic!("expected two independent summaries and one message");
        };
        for (item, expected, signature) in [
            (first, "inspect", Some("first-only")),
            (second, "verify", None),
        ] {
            let (summary, content, protected) = item.reasoning_ref().unwrap();
            assert_eq!(summary, [expected]);
            assert!(content.is_empty());
            assert_eq!(protected, signature);
        }
        assert_eq!(output.output_text_ref(), Some("read: ok"));
        assert_eq!(response.usage.prompt_tokens, 5);
        assert_eq!(response.usage.completion_tokens, 2);
        assert_eq!(response.usage.cache_read_tokens, cached);
        assert!(services.deltas.lock().iter().any(|delta| matches!(
            delta,
            AiStreamDelta::Usage(usage)
                if usage.prompt_tokens == 5
                    && usage.completion_tokens == 2
                    && usage.cache_read_tokens == cached
        )));
    }

    let sent = captured_body.lock().clone().expect("request captured");
    assert_eq!(sent["generation_config"]["thinking_level"], "xhigh");
    assert_eq!(
        sent["input"][0]["content"],
        json!([
            { "type": "audio", "mime_type": "audio/mpeg", "data": "YXVk" },
            { "type": "document", "mime_type": "application/pdf", "data": "cGRm" },
        ])
    );
    assert_eq!(
        sent["input"][1],
        json!({
            "type": "function_call",
            "id": "replayed_call",
            "name": "read",
            "arguments": {"path": "demo.txt"},
            "signature": "skip_thought_signature_validator"
        })
    );
    assert_eq!(
        sent["input"][2],
        json!({"type": "thought", "signature": "native-signature"})
    );
    assert_eq!(sent["input"][3]["type"], "function_result");
    assert_eq!(sent["input"][3]["call_id"], "replayed_call");

    for enabled in [true, false] {
        let mut provider = ultra_provider.clone();
        provider
            .options
            .insert("opencode_system_prompt_prefix".into(), json!(enabled));
        run_dual(
            runtime,
            plugin,
            &services,
            OperationInput::Infer {
                provider,
                request: switch_history(),
            },
        )
        .await
        .unwrap();
        let captured = captured_body.lock().take().unwrap();
        assert_switch_history(
            &captured["input"],
            &captured["system_instruction"],
            enabled,
            true,
        );
    }

    // 工具完成时下一项正文还在输出，不能截断正文或把尾段移到后续工具之后。
    *response_sse.lock() = concat!(
        "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"function_call\",\"id\":\"first\",\"name\":\"read\"}}\n\n",
        "data: {\"event_type\":\"step.start\",\"index\":1,\"step\":{\"type\":\"model_output\",\"content\":[{\"type\":\"text\",\"text\":\"A\"}]}}\n\n",
        "data: {\"event_type\":\"step.stop\",\"index\":0}\n\n",
        "data: {\"event_type\":\"step.delta\",\"index\":1,\"delta\":{\"type\":\"text\",\"text\":\"B\"}}\n\n",
        "data: {\"event_type\":\"step.stop\",\"index\":1}\n\n",
        "data: {\"event_type\":\"step.start\",\"index\":2,\"step\":{\"type\":\"function_call\",\"id\":\"last\",\"name\":\"read\"}}\n\n",
        "data: {\"event_type\":\"step.stop\",\"index\":2}\n\n",
    );
    let OperationOutput::Infer(response) = infer().await.unwrap() else {
        panic!("expected Infer output");
    };
    let [first, text, last] = response.items.as_slice() else {
        panic!("expected a single message between two calls");
    };
    assert_eq!(first.function_call_ref().unwrap().id.as_str(), "first");
    assert_eq!(text.output_text_ref(), Some("AB"));
    assert_eq!(last.function_call_ref().unwrap().id.as_str(), "last");

    // 工具签名既不能占用已开始的正文索引，也不能把 A、B 拆开。
    *response_sse.lock() = concat!(
        "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"function_call\",\"id\":\"first\",\"name\":\"read\"}}\n\n",
        "data: {\"event_type\":\"step.start\",\"index\":1,\"step\":{\"type\":\"model_output\"}}\n\n",
        "data: {\"event_type\":\"step.delta\",\"index\":1,\"delta\":{\"type\":\"text\",\"text\":\"A\"}}\n\n",
        "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"thought_signature\",\"signature\":\"tool-sig\"}}\n\n",
        "data: {\"event_type\":\"step.delta\",\"index\":1,\"delta\":{\"type\":\"text\",\"text\":\"B\"}}\n\n",
        "data: {\"event_type\":\"step.stop\",\"index\":1}\n\n",
        "data: {\"event_type\":\"step.stop\",\"index\":0}\n\n",
    );
    let OperationOutput::Infer(response) = infer().await.unwrap() else {
        panic!("expected Infer output");
    };
    let [call, text, thought] = response.items.as_slice() else {
        panic!("expected call, complete text, then signature");
    };
    assert_eq!(call.function_call_ref().unwrap().id.as_str(), "first");
    assert_eq!(text.output_text_ref(), Some("AB"));
    assert_eq!(thought.reasoning_ref().unwrap().2, Some("tool-sig"));

    // 缺名调用不得进入累加器，否则会被后一个合法调用填充，导致同一工具执行两次。
    *response_sse.lock() = concat!(
        "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"function_call\",\"id\":\"invalid\"}}\n\n",
        "data: {\"event_type\":\"step.stop\",\"index\":0}\n\n",
        "data: {\"event_type\":\"step.start\",\"index\":1,\"step\":{\"type\":\"function_call\",\"id\":\"valid\",\"name\":\"read\"}}\n\n",
        "data: {\"event_type\":\"step.stop\",\"index\":1}\n\n",
    );
    assert!(matches!(
        infer().await,
        Err(stravia_vendor_runtime::RuntimeError::Plugin {
            kind: ErrorKind::InvalidResponse,
            ..
        })
    ));
    assert!(!services.deltas.lock().iter().any(|delta| matches!(
        delta,
        AiStreamDelta::ToolCallStart { .. } | AiStreamDelta::ToolCallComplete { .. }
    )));
    server.abort();
}
