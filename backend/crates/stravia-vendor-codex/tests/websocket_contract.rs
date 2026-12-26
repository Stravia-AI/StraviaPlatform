//! 显式 opt-in 的真实 Codex Component 与 Host WebSocket 合同回归。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use parking_lot::Mutex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use stravia_runtime_contract::protocol::ir::{
    AiErrorKind, AiItem, AiRequest, AiStreamDelta, CacheRetention, Continuation, MessageContent,
    ReasoningSummary, Role, ServiceTier,
};
use stravia_runtime_contract::{CancellationToken, Deadline};
use stravia_vendor_runtime::host::{
    HostJournalEntry, HostStateCell, JournalEntryData, JournalSnapshot, StateError, StateScope,
    StateSnapshot,
};
use stravia_vendor_runtime::{
    HostFailure, HostHttpResponse, HostServices, HostWebSocket, LoadedPlugin, LogLevel,
    OperationScope, RuntimeError, RuntimeEvent, VendorRuntime, WebSocketMessage,
};
use stravia_vendor_sdk::net::{self, ConnectRequest, Field, Options, Request};
use stravia_vendor_sdk::{
    AuthRequest, AuthResponse, AuthStep, DiscoverRequest, ErrorKind, OperationInput,
    OperationOutput, ProviderSnapshot,
};

/// 从显式开发 manifest 或默认全量产物索引定位组件，避免误用遗留构建。
fn codex_artifact() -> std::path::PathBuf {
    let manifest_path = std::env::var_os("STRAVIA_DEV_VENDOR_MANIFEST")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../..")
                .join("target/vendor-plugins-all/manifest.json")
        });
    let dir = manifest_path.parent().expect("vendor manifest directory");
    let bytes = std::fs::read(&manifest_path).unwrap_or_else(|error| {
        panic!(
            "cannot read {} ({error}); run task build:vendors:all",
            manifest_path.display()
        )
    });
    let manifest: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_else(|error| {
        panic!(
            "invalid {} ({error}); run task build:vendors:all",
            manifest_path.display()
        )
    });
    let codex = manifest
        .as_array()
        .and_then(|entries| {
            entries
                .iter()
                .find(|entry| entry["vendor_id"] == "openai-codex")
        })
        .expect("openai-codex missing from vendor manifest; run task build:vendors:all");
    let file = codex["file"]
        .as_str()
        .expect("openai-codex artifact path missing; run task build:vendors:all");
    dir.join(file)
}

fn http_failure(error: reqwest::Error) -> HostFailure {
    HostFailure::new(ErrorKind::upstream_unknown(), error.to_string())
}

struct LoopbackResponse {
    client: reqwest::Client,
    request: Mutex<Option<reqwest::Request>>,
    response: tokio::sync::OnceCell<tokio::sync::Mutex<reqwest::Response>>,
    coalesce_body: bool,
}

impl LoopbackResponse {
    async fn response(&self) -> Result<&tokio::sync::Mutex<reqwest::Response>, HostFailure> {
        self.response
            .get_or_try_init(|| async {
                let request = self.request.lock().take().expect("one upstream request");
                Ok(tokio::sync::Mutex::new(
                    self.client.execute(request).await.map_err(http_failure)?,
                ))
            })
            .await
    }
}

#[async_trait]
impl HostHttpResponse for LoopbackResponse {
    async fn status(&self) -> Result<u16, HostFailure> {
        Ok(self.response().await?.lock().await.status().as_u16())
    }
    async fn headers(&self) -> Result<Vec<Field>, HostFailure> {
        Ok(self
            .response()
            .await?
            .lock()
            .await
            .headers()
            .iter()
            .map(|(name, value)| Field {
                name: name.to_string(),
                bytes: value.as_bytes().to_vec(),
            })
            .collect())
    }
    async fn read_body(&self) -> Result<Option<Vec<u8>>, HostFailure> {
        let mut response = self.response().await?.lock().await;
        let Some(chunk) = response.chunk().await.map_err(http_failure)? else {
            return Ok(None);
        };
        let mut body = chunk.to_vec();
        if self.coalesce_body {
            // Keep the regression's text and failed frame in one codec push,
            // independent of how the loopback TCP connection splits the body.
            while let Some(chunk) = response.chunk().await.map_err(http_failure)? {
                body.extend_from_slice(&chunk);
            }
        }
        Ok(Some(body))
    }
}

struct TestCellState {
    snapshot: StateSnapshot,
    head: Option<Arc<dyn HostJournalEntry>>,
}

type TestState = Arc<Mutex<BTreeMap<String, TestCellState>>>;

struct TestEntry {
    text: String,
    previous: Option<Arc<dyn HostJournalEntry>>,
}

#[async_trait]
impl HostJournalEntry for TestEntry {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    async fn read(&self) -> Result<JournalEntryData, StateError> {
        Ok(JournalEntryData {
            text: self.text.clone(),
            previous: self.previous.clone(),
        })
    }
}

struct TestCell {
    cells: TestState,
    key: String,
}

#[async_trait]
impl HostStateCell for TestCell {
    async fn load(&self) -> Result<StateSnapshot, StateError> {
        Ok(self
            .cells
            .lock()
            .get(&self.key)
            .map(|entry| entry.snapshot.clone())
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
        self.journal_compare_exchange(revision, payload, None).await
    }
    async fn journal_load(&self) -> Result<JournalSnapshot, StateError> {
        let cells = self.cells.lock();
        let entry = cells.get(&self.key);
        Ok(JournalSnapshot {
            revision: entry.map_or(0, |entry| entry.snapshot.revision),
            payload: entry.and_then(|entry| entry.snapshot.payload.clone()),
            head: entry.and_then(|entry| entry.head.clone()),
        })
    }
    async fn journal_append(
        &self,
        text: String,
        previous: Option<Arc<dyn HostJournalEntry>>,
    ) -> Result<Arc<dyn HostJournalEntry>, StateError> {
        Ok(Arc::new(TestEntry { text, previous }))
    }
    async fn journal_compare_exchange(
        &self,
        revision: u64,
        payload: Option<Vec<u8>>,
        head: Option<Arc<dyn HostJournalEntry>>,
    ) -> Result<bool, StateError> {
        if payload
            .as_ref()
            .is_some_and(|bytes| bytes.len() > stravia_vendor_sdk::state::MAX_PAYLOAD_BYTES)
        {
            return Err(StateError::new(
                "resource-exhausted",
                "state payload too large",
            ));
        }
        let mut cells = self.cells.lock();
        let current = cells
            .get(&self.key)
            .map_or(0, |entry| entry.snapshot.revision);
        if current != revision {
            return Ok(false);
        }
        cells.insert(
            self.key.clone(),
            TestCellState {
                snapshot: StateSnapshot {
                    revision: current + 1,
                    payload,
                },
                head,
            },
        );
        Ok(true)
    }
}

fn test_cell(cells: &TestState, scope: &str, key: String) -> Arc<dyn HostStateCell> {
    Arc::new(TestCell {
        cells: Arc::clone(cells),
        key: format!("{scope}:{key}"),
    })
}

struct LoopbackServices {
    client: reqwest::Client,
    address: String,
    state: TestState,
    deltas: Mutex<Vec<AiStreamDelta>>,
    incremental: tokio::sync::Notify,
    coalesce_body: bool,
}

#[async_trait]
impl HostServices for LoopbackServices {
    fn validate_net_option(&self, key: &str, value: &str) -> Result<(), net::OptionError> {
        net::validate_host_option(key, value)
    }
    fn http_start(
        &self,
        request: Request,
        options: Options,
    ) -> Result<Arc<dyn HostHttpResponse>, HostFailure> {
        assert_eq!(
            options
                .iter()
                .find(|(k, _)| *k == net::keys::SHAPE)
                .map(|(_, v)| v),
            Some("plugin:codex-http")
        );
        let url = url::Url::parse(&request.url).unwrap();
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        assert_eq!(url.origin().ascii_serialization(), self.address);
        let mut builder = self
            .client
            .request(request.method.parse().unwrap(), request.url)
            .body(request.body);
        for field in request.headers.into_vec() {
            if field.bytes.is_empty()
                && (field.name.eq_ignore_ascii_case("host")
                    || field.name.eq_ignore_ascii_case("content-length")
                    || field.name.eq_ignore_ascii_case("cookie"))
            {
                continue;
            }
            builder = builder.header(field.name, field.bytes);
        }
        Ok(Arc::new(LoopbackResponse {
            client: self.client.clone(),
            request: Mutex::new(Some(builder.build().map_err(http_failure)?)),
            response: tokio::sync::OnceCell::new(),
            coalesce_body: self.coalesce_body,
        }))
    }
    async fn ws_connect(
        &self,
        _: ConnectRequest,
        _: Options,
    ) -> Result<Arc<dyn HostWebSocket>, HostFailure> {
        panic!("HTTP-only attempt opened WebSocket")
    }
    async fn read_private_state(&self) -> Result<Option<Vec<u8>>, HostFailure> {
        Ok(None)
    }
    async fn write_private_state(&self, _: Vec<u8>) -> Result<(), HostFailure> {
        Ok(())
    }
    async fn open_state(
        &self,
        scope: StateScope,
        key: String,
    ) -> Result<Arc<dyn HostStateCell>, StateError> {
        Ok(test_cell(
            &self.state,
            if scope == StateScope::Conversation {
                "conversation"
            } else {
                "provider"
            },
            key,
        ))
    }
    async fn open_volatile_state(&self, key: String) -> Result<Arc<dyn HostStateCell>, StateError> {
        Ok(test_cell(&self.state, "volatile", key))
    }
    async fn emit_event(&self, event: RuntimeEvent) -> Result<(), HostFailure> {
        if let RuntimeEvent::Delta(delta) = event {
            if matches!(&delta, AiStreamDelta::TextDelta(text) | AiStreamDelta::TextDeltaWithMetadata { text, .. } if text == "hello")
            {
                self.incremental.notify_one();
            }
            self.deltas.lock().push(delta);
        }
        Ok(())
    }
    fn log(&self, _: LogLevel, _: &str) {}
    fn generation_is_current(&self, _: u64) -> bool {
        true
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn http_sse_without_content_type_emits_before_eof() {
    http_case("missing").await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn http_sse_with_content_type_emits_before_eof() {
    http_case("present").await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn http_nonstream_client_uses_native_stream() {
    http_case("nonstream").await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn http_fast_mode_sends_priority_tier() {
    http_case("fast").await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn http_reasoning_ignores_unsupported_logprobs() {
    http_case("logprobs").await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn http_malformed_and_truncated_sse_fail() {
    http_case("malformed").await;
    http_case("truncated").await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn http_non_success_json_keeps_status() {
    http_case("error").await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn http_usage_limit_reports_suspension_facts() {
    for case in [
        "usage-limit",
        "inline-usage-limit",
        "inline-sse-usage-limit",
        "inline-finish-usage-limit",
        "compact-usage-limit",
        "compact-sse-usage-limit",
    ] {
        http_case(case).await;
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn http_sse_usage_limit_preserves_text_and_usage_before_error() {
    http_case("ordinary-sse-usage-limit").await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn http_sse_usage_limit_retains_retry_after_without_reset() {
    for case in [
        "ordinary-sse-retry-after-usage-limit",
        "inline-sse-retry-after-usage-limit",
        "compact-sse-retry-after-usage-limit",
    ] {
        http_case(case).await;
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn http_503_usage_limit_reports_suspension_facts() {
    for case in [
        "http-503-usage-limit",
        "inline-http-503-usage-limit",
        "compact-http-503-usage-limit",
    ] {
        http_case(case).await;
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn http_compaction_uses_the_trigger_stream_and_preserves_error() {
    http_case("compact").await;
    http_case("compact-progress").await;
    http_case("compact-explicit").await;
    http_case("compact-error").await;
    http_case("compact-duplicate").await;
    http_case("compact-truncated").await;
}

struct MockHttpResponse(Mutex<Option<Vec<u8>>>);

#[async_trait]
impl HostHttpResponse for MockHttpResponse {
    async fn status(&self) -> Result<u16, HostFailure> {
        Ok(200)
    }
    async fn headers(&self) -> Result<Vec<Field>, HostFailure> {
        Ok(Vec::new())
    }
    async fn read_body(&self) -> Result<Option<Vec<u8>>, HostFailure> {
        Ok(self.0.lock().take())
    }
}

struct ResetServices {
    requests: Mutex<Vec<(String, String, Vec<u8>)>>,
}

#[async_trait]
impl HostServices for ResetServices {
    fn validate_net_option(&self, key: &str, value: &str) -> Result<(), net::OptionError> {
        net::validate_host_option(key, value)
    }
    fn http_start(
        &self,
        request: Request,
        _: Options,
    ) -> Result<Arc<dyn HostHttpResponse>, HostFailure> {
        let body = match (request.method.as_str(), request.url.as_str()) {
            ("GET", "https://chatgpt.com/backend-api/wham/usage") => serde_json::json!({
                "plan_type":"plus",
                "rate_limit":{"allowed":true,"limit_reached":false,"secondary_window":{"limit_window_seconds":604800,"used_percent":29}},
                "credits":{"has_credits":true,"unlimited":false,"balance":"10"}
            }),
            ("GET", "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits") => {
                serde_json::json!({
                    "available_count":1,"credits":[{"id":"credit-1","status":"available","reset_type":"codex_rate_limits","expires_at":null}]
                })
            }
            ("POST", "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume") => {
                serde_json::json!({"code":"nothing_to_reset"})
            }
            _ => panic!("unexpected request {} {}", request.method, request.url),
        };
        self.requests
            .lock()
            .push((request.method, request.url, request.body));
        Ok(Arc::new(MockHttpResponse(Mutex::new(Some(
            serde_json::to_vec(&body).unwrap(),
        )))))
    }
    async fn ws_connect(
        &self,
        _: ConnectRequest,
        _: Options,
    ) -> Result<Arc<dyn HostWebSocket>, HostFailure> {
        panic!("unexpected WebSocket")
    }
    async fn read_private_state(&self) -> Result<Option<Vec<u8>>, HostFailure> {
        panic!("unexpected state read")
    }
    async fn write_private_state(&self, _: Vec<u8>) -> Result<(), HostFailure> {
        panic!("unexpected state write")
    }
    async fn open_state(
        &self,
        _: StateScope,
        _: String,
    ) -> Result<Arc<dyn HostStateCell>, StateError> {
        panic!("unexpected state access")
    }
    async fn open_volatile_state(&self, _: String) -> Result<Arc<dyn HostStateCell>, StateError> {
        panic!("unexpected state access")
    }
    async fn emit_event(&self, _: RuntimeEvent) -> Result<(), HostFailure> {
        panic!("unexpected event")
    }
    fn log(&self, _: LogLevel, _: &str) {}
    fn generation_is_current(&self, _: u64) -> bool {
        true
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn reset_credit_remains_usable_with_ordinary_usage_available() {
    use stravia_vendor_sdk::{AllowanceRequest, AllowanceResetOutcome, AllowanceResetRequest};
    let (runtime, plugin) = load_codex().await;
    let services = Arc::new(ResetServices {
        requests: Mutex::new(Vec::new()),
    });
    let provider = codex_provider();
    let scope = || {
        OperationScope::new(
            services.clone(),
            CancellationToken::new(),
            Deadline::from_now(Duration::from_secs(30)),
            0,
        )
    };
    let (operation, input) = OperationInput::Allowance {
        provider: provider.clone(),
        request: AllowanceRequest::default(),
    }
    .encode_for_host()
    .unwrap();
    let OperationOutput::Allowance(response) = runtime
        .execute(&plugin, "codex", operation, input, scope())
        .await
        .unwrap()
    else {
        panic!("expected allowance")
    };
    let resets = response.resets.unwrap();
    assert_eq!(resets.remaining, 1);
    assert!(resets.grants[0].usable);
    assert_eq!(resets.grants[0].unavailable_reason, None);
    let request_id = "123e4567-e89b-12d3-a456-426614174000";
    let (operation, input) = OperationInput::Allowance {
        provider,
        request: AllowanceRequest {
            model: None,
            reset: Some(AllowanceResetRequest {
                grant_id: resets.grants[0].id.clone(),
                request_id: request_id.into(),
            }),
        },
    }
    .encode_for_host()
    .unwrap();
    let OperationOutput::Allowance(response) = runtime
        .execute(&plugin, "codex", operation, input, scope())
        .await
        .unwrap()
    else {
        panic!("expected allowance")
    };
    assert_eq!(
        response.reset_result.unwrap().outcome,
        AllowanceResetOutcome::NotLimited
    );
    let requests = services.requests.lock();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        serde_json::from_slice::<Value>(&requests[2].2).unwrap(),
        serde_json::json!({"credit_id":"credit-1", "redeem_request_id":request_id})
    );
}

async fn read_http_request(socket: &mut tokio::net::TcpStream) -> (Vec<u8>, usize, String) {
    use tokio::io::AsyncReadExt;
    let mut request = Vec::new();
    let header_end = loop {
        let mut buffer = [0; 4096];
        let count = socket.read(&mut buffer).await.unwrap();
        assert_ne!(count, 0);
        request.extend_from_slice(&buffer[..count]);
        if let Some(index) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
            break index + 4;
        }
    };
    let headers = String::from_utf8(request[..header_end].to_vec()).unwrap();
    let length: usize = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().unwrap())
        })
        .expect("request content length");
    while request.len() < header_end + length {
        let mut buffer = [0; 4096];
        let count = socket.read(&mut buffer).await.unwrap();
        assert_ne!(count, 0);
        request.extend_from_slice(&buffer[..count]);
    }
    (request, header_end, headers)
}

async fn http_case(case: &'static str) {
    use tokio::io::AsyncWriteExt;
    let usage_limit = case.ends_with("usage-limit");
    let retry_after_only = case.contains("retry-after");
    let unavailable = retry_after_only || case.contains("503");
    let rejection = usage_limit.then(|| {
        let mut rejection = usage_limit_rejection();
        if unavailable {
            rejection["status_code"] = 503.into();
            rejection["error"]
                .as_object_mut()
                .unwrap()
                .remove("resets_at");
            if retry_after_only {
                rejection["error"]
                    .as_object_mut()
                    .unwrap()
                    .remove("resets_in_seconds");
                rejection["headers"] = serde_json::json!({"Retry-After": "900"});
            } else {
                rejection["error"]["code"] = "usage_limit_reached".into();
                rejection["error"]["resets_in_seconds"] = 3600.into();
            }
        }
        rejection
    });
    let expected_error_body = rejection
        .as_ref()
        .map(|rejection| serde_json::json!({"error": rejection["error"]}));
    let (runtime, plugin) = load_codex().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let services = Arc::new(LoopbackServices {
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        address: address.clone(),
        state: TestState::default(),
        deltas: Mutex::new(Vec::new()),
        incremental: tokio::sync::Notify::new(),
        coalesce_body: case == "ordinary-sse-usage-limit",
    });
    let observed = Arc::clone(&services);
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let (request, header_end, headers) = read_http_request(&mut socket).await;
        let body: serde_json::Value = serde_json::from_slice(&request[header_end..]).unwrap();
        // Routing fields lead the raw wire bytes in the official declaration
        // order; a sorted map would start with `client_metadata`.
        assert!(
            request[header_end..].starts_with(br#"{"model":"#),
            "{}",
            String::from_utf8_lossy(&request[header_end..])
        );
        let raw = String::from_utf8_lossy(&request[header_end..]);
        let at = |key: &str| raw.find(&format!(r#","{key}":"#)).unwrap();
        assert!(at("stream") < at("input") && at("input") < at("client_metadata"));
        let header = |expected: &str| {
            headers.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case(expected).then(|| value.trim())
            })
        };
        let thread = header("thread-id").expect("thread header");
        assert_eq!(thread, "5d42eca3-00ce-7fd9-879a-2f189010d915");
        assert_eq!(header("session-id"), Some(thread));
        assert_eq!(
            header("x-codex-window-id"),
            Some(format!("{thread}:0").as_str())
        );
        if case.starts_with("compact") {
            // 独立压缩是普通流式 /responses，触发器是最后一个 input item。
            assert!(headers.starts_with("POST /responses "), "{headers}");
            assert_eq!(
                body["input"].as_array().unwrap().last().unwrap(),
                &serde_json::json!({"type": "compaction_trigger"})
            );
            assert!(body.get("context_management").is_none());
            assert_eq!(body["store"], false);
            assert_eq!(
                body["tools"],
                serde_json::json!([{"type": "function", "name": "lookup",
                    "parameters": {"type": "object"}}])
            );
            assert_eq!(body["reasoning"]["effort"], "high");
            // 实时 base instructions 与推理一样投影为 developer 前缀，不留在顶层。
            assert!(body.get("instructions").is_none());
            let base_instructions = &body["input"][0];
            assert_eq!(base_instructions["role"], "developer");
            assert_eq!(
                base_instructions["internal_chat_message_metadata_passthrough"]["content_item_kinds"],
                serde_json::json!(["model.base_instructions"])
            );
            if case == "compact-explicit" {
                assert_eq!(
                    base_instructions["content"][0]["text"],
                    "explicit summary rules"
                );
            } else if case == "compact" {
                assert_eq!(
                    base_instructions["content"][0]["text"],
                    stravia_protocol_codec::codec::compaction::DEFAULT_COMPACTION_INSTRUCTIONS
                );
            }
        }
        assert_eq!(body["stream"], true);
        if case == "fast" {
            assert_eq!(body["service_tier"], "priority");
            assert!(at("service_tier") < at("input"));
        }
        assert_eq!(header("x-client-request-id"), Some(thread));
        assert_eq!(body["client_metadata"]["thread_id"], thread);
        let turn: Value = serde_json::from_str(
            body["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            uuid::Uuid::parse_str(turn["turn_id"].as_str().unwrap())
                .unwrap()
                .get_version_num(),
            7
        );
        assert_ne!(turn["turn_id"], "injected-turn");
        assert!(turn.get("parent_turn_id").is_none());
        // A root thread's turn is its own causal root; the injected client
        // label never reaches the native snapshot.
        assert_eq!(turn["root_turn_id"], turn["turn_id"]);
        assert_eq!(body["client_metadata"]["root_turn_id"], turn["turn_id"]);
        assert_eq!(
            header("x-codex-turn-metadata"),
            body["client_metadata"]["x-codex-turn-metadata"].as_str()
        );
        assert_eq!(header("version"), Some("0.180.0"));
        assert_eq!(body["client_metadata"]["originator"], "codex-tui");
        assert_eq!(header("originator"), Some("codex-tui"));
        assert_eq!(
            header("x-codex-beta-features"),
            Some("remote_compaction_v2")
        );
        assert_eq!(header("accept"), Some("text/event-stream"));
        assert_eq!(header("accept-encoding"), Some("zstd,gzip"));
        assert!(header("x-codex-installation-id").is_none());
        assert!(body.get("instructions").is_none());
        if case == "logprobs"
            && body["include"].as_array().is_some_and(|include| {
                include
                    .iter()
                    .any(|value| value == "message.output_text.logprobs")
            })
        {
            let payload = serde_json::json!({"error":{
                "type":"invalid_request_error",
                "message":"logprobs are not supported with reasoning models."
            }})
            .to_string();
            socket.write_all(format!("HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}", payload.len()).as_bytes()).await.unwrap();
            return;
        }
        if case == "logprobs" {
            assert_eq!(
                body["include"],
                serde_json::json!(["reasoning.encrypted_content"])
            );
            assert_eq!(body["reasoning"]["effort"], "high");
            assert!(body.get("top_logprobs").is_none());
        }
        if usage_limit {
            let rejection = rejection.expect("usage-limit fixture");
            let (status, headers, payload) = match case {
                "ordinary-sse-usage-limit" => {
                    // This request must exercise ordinary inference, not the inline collector.
                    assert!(body.get("context_management").is_none());
                    assert!(
                        !body["input"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|item| { item["type"] == "compaction_trigger" })
                    );
                    let mut created =
                        response_resource("in_progress", serde_json::json!([]), "resp_quota");
                    created["usage"] = Value::Null;
                    let mut failed =
                        response_resource("failed", serde_json::json!([]), "resp_quota");
                    failed["error"] = rejection["error"].clone();
                    let events = [
                        serde_json::json!({"type":"response.created","sequence_number":0,"response":created}),
                        serde_json::json!({"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"message","id":"msg_quota","status":"in_progress","role":"assistant","content":[]}}),
                        serde_json::json!({"type":"response.content_part.added","sequence_number":2,"output_index":0,"content_index":0,"item_id":"msg_quota","part":{"type":"output_text","text":"","annotations":[],"logprobs":[]}}),
                        serde_json::json!({"type":"response.output_text.delta","sequence_number":3,"output_index":0,"content_index":0,"item_id":"msg_quota","delta":"hello"}),
                        serde_json::json!({"type":"response.failed","sequence_number":4,"status_code":429,"response":failed}),
                    ];
                    // The failed frame yields Usage then StreamError in one decode batch;
                    // the same HTTP body also carries the earlier text delta.
                    let payload = events
                        .iter()
                        .map(|event| {
                            format!(
                                "event: {}\ndata: {event}\n\n",
                                event["type"].as_str().unwrap()
                            )
                        })
                        .collect::<String>();
                    ("200 OK", "Content-Type: text/event-stream\r\n", payload)
                }
                "inline-sse-usage-limit"
                | "compact-sse-usage-limit"
                | "ordinary-sse-retry-after-usage-limit"
                | "inline-sse-retry-after-usage-limit"
                | "compact-sse-retry-after-usage-limit" => (
                    "200 OK",
                    "Content-Type: text/event-stream\r\n",
                    format!("event: error\ndata: {rejection}\n\n"),
                ),
                "inline-finish-usage-limit" => {
                    let created = serde_json::json!({"type": "response.created",
                        "response": response_resource("in_progress", serde_json::json!([]), "resp_quota")});
                    let mut failed =
                        response_resource("failed", serde_json::json!([]), "resp_quota");
                    failed["error"] = rejection["error"].clone();
                    let failed = serde_json::json!({"type": "response.failed", "status_code": 429, "response": failed});
                    (
                        "200 OK",
                        "Content-Type: text/event-stream\r\n",
                        // 最后一帧没有分隔符，交给解码器的 finish 处理。
                        format!(
                            "event: response.created\ndata: {created}\n\nevent: response.failed\ndata: {failed}"
                        ),
                    )
                }
                _ => (
                    if unavailable {
                        "503 Service Unavailable"
                    } else {
                        "429 Too Many Requests"
                    },
                    "Content-Type: application/json\r\nRetry-After: 60\r\n",
                    serde_json::json!({"error": rejection["error"]}).to_string(),
                ),
            };
            socket.write_all(format!("HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{payload}", payload.len()).as_bytes()).await.unwrap();
            return;
        }
        if matches!(
            case,
            "error"
                | "malformed"
                | "truncated"
                | "compact"
                | "compact-progress"
                | "compact-explicit"
                | "compact-error"
                | "compact-duplicate"
                | "compact-truncated"
        ) {
            let payload = match case {
                "compact" | "compact-progress" | "compact-explicit" | "compact-duplicate" | "compact-truncated" => {
                    let state = serde_json::json!({"type":"compaction","id":"cmp_1","encrypted_content":"synthetic-state"});
                    let mut events = vec![
                        serde_json::json!({"type":"response.created","sequence_number":0,"response":response_resource("in_progress",serde_json::json!([]),"resp_cmp")}),
                        serde_json::json!({"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"compaction","id":"cmp_1"}}),
                        serde_json::json!({"type":"response.output_item.done","sequence_number":2,"output_index":0,"item":state.clone()}),
                    ];
                    if case == "compact-duplicate" {
                        events.push(serde_json::json!({"type":"response.output_item.added","sequence_number":3,"output_index":1,"item":{"type":"compaction","id":"cmp_2"}}));
                        events.push(serde_json::json!({"type":"response.output_item.done","sequence_number":4,"output_index":1,"item":serde_json::json!({"type":"compaction","id":"cmp_2","encrypted_content":"second-state"})}));
                    }
                    if case == "compact-progress" {
                        // 线上压缩流里的心跳与进度事件各占一个 sequence_number，但不携带状态。
                        let keepalive = serde_json::json!({"type":"keepalive"});
                        events.insert(1, keepalive.clone());
                        events.insert(2, keepalive.clone());
                        events.insert(4, serde_json::json!({"type":"response.compaction.compacting","item_id":"cmp_1","output_index":0}));
                        events.insert(5, keepalive);
                        for (sequence, event) in events.iter_mut().enumerate() {
                            event["sequence_number"] = serde_json::json!(sequence);
                        }
                    }
                    let terminal_sequence = events.len();
                    if case != "compact-truncated" {
                        events.push(serde_json::json!({"type":"response.completed","sequence_number":terminal_sequence,"response":response_resource("completed",serde_json::json!([]),"resp_cmp")}));
                    }
                    events.iter().map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap())).collect::<String>()
                }
                "error" | "compact-error" => serde_json::json!({"error":{"type":"invalid_request_error","message":"synthetic upstream rejection"}}).to_string(),
                "malformed" => "event: response.created\ndata: {not-json}\n\n".to_string(),
                "truncated" => format!("event: response.created\ndata: {}\n\n", serde_json::json!({"type":"response.created","sequence_number":0,"response":response_resource("in_progress",serde_json::json!([]),"resp_http")})),
                _ => unreachable!(),
            };
            let status = match case {
                "error" | "compact-error" => "400 Bad Request",
                _ => "200 OK",
            };
            socket.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}", payload.len()).as_bytes()).await.unwrap();
            return;
        }
        let content_type = if case == "present" {
            "Content-Type: text/event-stream\r\n"
        } else {
            ""
        };
        socket.write_all(format!("HTTP/1.1 200 OK\r\n{content_type}Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
        let events = [
            serde_json::json!({"type":"response.created","sequence_number":0,"response":response_resource("in_progress",serde_json::json!([]),"resp_http")}),
            serde_json::json!({"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"message","id":"msg_1","status":"in_progress","role":"assistant","content":[]}}),
            serde_json::json!({"type":"response.content_part.added","sequence_number":2,"output_index":0,"content_index":0,"item_id":"msg_1","part":{"type":"output_text","text":"","annotations":[],"logprobs":[]}}),
            serde_json::json!({"type":"response.output_text.delta","sequence_number":3,"output_index":0,"content_index":0,"item_id":"msg_1","delta":"hello"}),
        ];
        let first = events
            .iter()
            .map(|event| {
                format!(
                    "event: {}\ndata: {event}\n\n",
                    event["type"].as_str().unwrap()
                )
            })
            .collect::<String>();
        socket
            .write_all(format!("{:x}\r\n{first}\r\n", first.len()).as_bytes())
            .await
            .unwrap();
        // 服务端只有观察到真实 Component 增量后才发终态及 EOF。
        tokio::time::timeout(Duration::from_secs(10), observed.incremental.notified())
            .await
            .expect("Codex must emit text before upstream EOF");
        let message = serde_json::json!({"type":"message","id":"msg_1","status":"completed","role":"assistant","content":[{"type":"output_text","text":"hello","annotations":[],"logprobs":[]}]});
        let tool = serde_json::json!({"type":"function_call","id":"fc_1","call_id":"call_1","name":"read_file","arguments":"{\"path\":\"synthetic.txt\"}","status":"completed"});
        let events = [
            serde_json::json!({"type":"response.content_part.done","sequence_number":4,"output_index":0,"content_index":0,"item_id":"msg_1","part":{"type":"output_text","text":"hello","annotations":[],"logprobs":[]}}),
            serde_json::json!({"type":"response.output_item.done","sequence_number":5,"output_index":0,"item":message}),
            serde_json::json!({"type":"response.output_item.added","sequence_number":6,"output_index":1,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read_file","arguments":"","status":"in_progress"}}),
            serde_json::json!({"type":"response.function_call_arguments.delta","sequence_number":7,"output_index":1,"item_id":"fc_1","delta":"{\"path\":\"synthetic.txt\"}"}),
            serde_json::json!({"type":"response.function_call_arguments.done","sequence_number":8,"output_index":1,"item_id":"fc_1","arguments":"{\"path\":\"synthetic.txt\"}"}),
            serde_json::json!({"type":"response.output_item.done","sequence_number":9,"output_index":1,"item":tool}),
            serde_json::json!({"type":"response.completed","sequence_number":10,"response":response_resource("completed",serde_json::json!([message,tool]),"resp_http")}),
        ];
        let terminal = events
            .iter()
            .map(|event| {
                format!(
                    "event: {}\ndata: {event}\n\n",
                    event["type"].as_str().unwrap()
                )
            })
            .collect::<String>();
        socket
            .write_all(format!("{:x}\r\n{terminal}\r\n0\r\n\r\n", terminal.len()).as_bytes())
            .await
            .unwrap();
    });
    let mut provider = codex_provider();
    provider.base_url = address;
    provider
        .operation_metadata
        .insert("transport_preference".into(), "http-only".into());
    provider
        .operation_metadata
        .insert("transport_affinity".into(), " 空白\0\r\n会话😀 ".into());
    let scope = OperationScope::new(
        services.clone(),
        CancellationToken::new(),
        Deadline::from_now(Duration::from_secs(30)),
        0,
    );
    let mut inference = request();
    inference.stream.enabled = case != "nonstream";
    if case == "fast" {
        provider.options.insert("fast_mode".into(), true.into());
    }
    if case.starts_with("compact") {
        inference.tools = Some(vec![stravia_runtime_contract::protocol::ir::ToolSpec {
            name: "lookup".into(),
            description: None,
            parameters: serde_json::json!({"type": "object"}),
            strict: None,
            defer_loading: None,
        }]);
        inference.reasoning.level = Some(stravia_runtime_contract::thinking::ThinkingLevel::High);
    }
    if case == "compact-explicit" {
        inference.instructions = Some("explicit summary rules".into());
    }
    if case == "compact-explicit" || case.starts_with("inline-") {
        inference.parameters.compaction =
            Some(stravia_runtime_contract::protocol::ir::CompactionControl {
                threshold_tokens: Some(4096),
            });
    }
    if case == "logprobs" {
        inference = stravia_protocol_codec::codec::open_responses::decoder::ResponsesDecoder
            .decode_request(serde_json::json!({
                "model":"logical-model", "input":"hello", "stream":true,
                "reasoning":{"effort":"high"}, "top_logprobs":0
            }))
            .unwrap();
    }
    inference.parameters.session.id = Some("injected-session".into());
    inference.parameters.session.request_id = Some("injected-request\r\ninvalid".into());
    inference.parameters.session.turn_id = Some("injected-turn".into());
    inference.parameters.session.parent_turn_id = Some("injected-parent".into());
    inference.parameters.session.root_turn_id = Some("injected-root".into());
    let input = if case.starts_with("compact") {
        OperationInput::Compact {
            provider,
            request: inference,
        }
    } else {
        OperationInput::Infer {
            provider,
            request: inference,
        }
    };
    let (operation, encoded) = input.encode_for_host().expect("encode inference");
    drop(input);
    let result = runtime
        .execute(&plugin, "codex", operation, encoded, scope)
        .await;
    server.await.expect("loopback upstream");
    if usage_limit {
        // 订阅额度在窗口重置前不会恢复：宿主据此暂停该模型，而不是按普通 429 冷却后重试。
        let Err(error) = &result else {
            panic!("{result:?}")
        };
        assert_eq!(
            error.model_error_kind(),
            Some(AiErrorKind::QuotaExceeded),
            "{case}: {error:?}"
        );
        assert_eq!(
            error.upstream_status(),
            Some(if unavailable { 503 } else { 429 }),
            "{case}"
        );
        let retry_after = if retry_after_only {
            900
        } else if unavailable {
            3600
        } else {
            446985
        };
        assert_eq!(
            error.retry_after(),
            Some(Duration::from_secs(retry_after)),
            "{case}"
        );
        let projected = services.deltas.lock();
        let raw = projected.iter().find_map(|delta| match delta {
            AiStreamDelta::StreamError { error } => error.raw.as_ref(),
            _ => None,
        });
        let preserves_error = case.starts_with("inline-")
            || (case.starts_with("compact-") && !case.starts_with("compact-sse-"));
        let expected = preserves_error.then_some(expected_error_body.as_ref().unwrap());
        assert_eq!(raw, expected, "{case}");
        if case == "ordinary-sse-usage-limit" {
            let text_index = projected.iter().position(|delta| {
                matches!(delta, AiStreamDelta::TextDelta(text) | AiStreamDelta::TextDeltaWithMetadata { text, .. } if text == "hello")
            }).expect("ordinary inference emits text before the failed frame");
            let (usage_index, usage) = projected
                .iter()
                .enumerate()
                .find_map(|(index, delta)| match delta {
                    AiStreamDelta::Usage(usage) => Some((index, usage)),
                    _ => None,
                })
                .expect("ordinary inference emits usage from the failed frame");
            assert_eq!(usage.prompt_tokens, 10);
            assert_eq!(usage.completion_tokens, 20);
            assert_eq!(usage.total_tokens, 30);
            assert!(text_index < usage_index, "{projected:?}");
            assert!(
                !projected
                    .iter()
                    .any(|delta| matches!(delta, AiStreamDelta::Done { .. }))
            );
        }
        return;
    }
    if matches!(case, "error" | "compact-error") {
        assert!(
            matches!(
                result,
                Err(RuntimeError::Plugin {
                    upstream_status: Some(400),
                    ..
                })
            ),
            "{result:?}"
        );
        if case == "compact-error" {
            assert!(services.deltas.lock().iter().any(|delta| matches!(delta, AiStreamDelta::StreamError { error } if error.raw.as_ref() == Some(&serde_json::json!({"error":{"type":"invalid_request_error","message":"synthetic upstream rejection"}})))));
        }
        return;
    }
    if matches!(case, "compact" | "compact-progress" | "compact-explicit") {
        let OperationOutput::Compact(response) = result.expect("trigger compaction succeeds")
        else {
            panic!("expected compaction")
        };
        assert_eq!(response.wire["object"], "response");
        assert_eq!(response.wire["id"], "resp_cmp");
        assert_eq!(response.wire["created_at"], 1790129800);
        assert_eq!(
            stravia_runtime_contract::protocol::ir::canonical::native_compaction_item(
                &response.items[0]
            ),
            Some(
                serde_json::json!({"type":"compaction","id":"cmp_1","encrypted_content":"synthetic-state"})
            )
        );
        assert_eq!(response.items.len(), 1);
        assert!(response.items[0].is_compaction());
        assert_eq!(response.usage.unwrap().total_tokens, 30);
        assert!(!services.deltas.lock().iter().any(|delta| matches!(
            delta,
            AiStreamDelta::TextDelta(_) | AiStreamDelta::TextDeltaWithMetadata { .. }
        )));
        return;
    }
    if matches!(case, "compact-duplicate" | "compact-truncated") {
        assert!(
            matches!(result, Err(RuntimeError::Plugin { .. })),
            "{result:?}"
        );
        assert!(
            !services
                .deltas
                .lock()
                .iter()
                .any(|delta| matches!(delta, AiStreamDelta::Done { .. }))
        );
        return;
    }
    if matches!(case, "malformed" | "truncated") {
        assert!(
            matches!(result, Err(RuntimeError::Plugin { .. })),
            "{result:?}"
        );
        assert!(
            !services
                .deltas
                .lock()
                .iter()
                .any(|delta| matches!(delta, AiStreamDelta::Done { .. }))
        );
        return;
    }
    let OperationOutput::Infer(response) = result.expect("SSE inference succeeds") else {
        panic!("expected inference")
    };
    assert_eq!(response.output_text(), "hello");
    assert_eq!(response.usage.prompt_tokens, 10);
    assert_eq!(response.usage.completion_tokens, 20);
    assert_eq!(response.usage.total_tokens, 30);
    assert_eq!(response.usage.reasoning_tokens, Some(12));
    assert_eq!(response.usage.cache_read_tokens, Some(0));
    assert!(response.usage.required_components_known);
    let calls = response.tool_calls().collect::<Vec<_>>();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].id, "call_1");
    assert_eq!(calls[0].name, "read_file");
    assert_eq!(calls[0].arguments, "{\"path\":\"synthetic.txt\"}");
    assert!(services.deltas.lock().iter().any(|delta| {
        let matches_call = |call: &stravia_runtime_contract::protocol::ir::ToolCall| {
            call.id == "call_1"
                && call.name == "read_file"
                && call.arguments == "{\"path\":\"synthetic.txt\"}"
        };
        match delta {
            AiStreamDelta::ToolCallComplete { tool_call, .. } => matches_call(tool_call),
            AiStreamDelta::ItemDone { item, .. } => {
                item.tool_calls.iter().flatten().any(matches_call)
            }
            _ => false,
        }
    }));
    assert!(services.deltas.lock().iter().any(|delta| matches!(delta, AiStreamDelta::TextDelta(text) | AiStreamDelta::TextDeltaWithMetadata { text, .. } if text == "hello")));
    assert!(
        services
            .deltas
            .lock()
            .iter()
            .any(|delta| matches!(delta, AiStreamDelta::Done { .. }))
    );
}

enum LoginReply {
    Json(Value),
    Status(u16, Option<Value>),
    Disconnect,
}

impl Recording {
    fn siwc_json(&self, values: impl IntoIterator<Item = Value>) {
        self.siwc
            .lock()
            .extend(values.into_iter().map(LoginReply::Json));
    }
}

#[derive(Default)]
struct Recording {
    siwc_failure: Mutex<Option<(u16, String, Option<&'static str>)>>,
    siwc_ids: Mutex<Vec<(uuid::Uuid, uuid::Uuid)>>,
    siwc: Mutex<std::collections::VecDeque<LoginReply>>,
    refresh_grants: Mutex<Vec<Vec<u8>>>,
    siwc_address: Option<String>,
    logs: Mutex<Vec<String>>,
    connections: Mutex<Vec<ConnectionRecord>>,
    sent: Mutex<Vec<serde_json::Value>>,
    closed: Mutex<Vec<Option<String>>>,
    private_state: Mutex<Option<Vec<u8>>>,
    oauth_challenge: Mutex<Option<String>>,
    http_replay: Mutex<Option<Value>>,
    handshake_expectation: Option<(&'static str, bool)>,
    state: TestState,
    handshake_headers: Mutex<Vec<Field>>,
    /// Ordered "started" / "failed" / "completed" lifecycle events.
    events: Mutex<Vec<&'static str>>,
    /// Canonical deltas the plugin emitted to the host.
    deltas: Mutex<Vec<AiStreamDelta>>,
}

struct ConnectionRecord {
    headers: BTreeMap<String, String>,
    continuation_id: Option<String>,
    reuse_max_age_millis: Option<u64>,
    compression: Option<String>,
}

/// What one `ws_connect` does. The queue is consumed in connection order.
enum Connect {
    /// Local continuation socket miss: nothing is sent upstream.
    Miss,
    Frames(Vec<String>),
}

struct MockServices {
    connects: Mutex<std::collections::VecDeque<Connect>>,
    recorded: Arc<Recording>,
}

const ASTRA: &str = "gpt-6.3-astra";
const MOCK_ACCOUNT: &str = "contract-test-account";
const MOCK_REDIRECT: &str = "http://localhost:1455/auth/callback";

#[test]
fn siwc_capabilities_and_no_probe() {
    use stravia_vendor_sdk::{Capability, ConfigValidationRequest, GuestHost, Operation};
    let descriptor = stravia_vendor_codex::descriptor();
    let channels = &descriptor.providers[0].channels;
    assert_eq!(channels[0].id, "codex");
    assert_eq!(channels[1].id, "siwc");
    assert_eq!(
        channels[1].capabilities,
        std::collections::BTreeSet::from([
            Capability::Infer,
            Capability::ModelDiscovery,
            Capability::AuthOauth,
            Capability::ConfigValidation
        ])
    );
    let mut p = codex_provider();
    p.channel = "siwc".into();
    p.base_url = "https://api.openai.com/v1".into();
    let host = GuestHost::new();
    assert!(
        matches!(stravia_vendor_codex::check_connection(&host,"siwc",p.clone()),Err(e) if matches!(e.kind,ErrorKind::Unsupported))
    );
    let check = |p: &ProviderSnapshot| {
        stravia_vendor_codex::execute(
            &host,
            Operation::ConfigValidation,
            "siwc",
            OperationInput::ConfigValidation {
                provider: p.clone(),
                request: ConfigValidationRequest {
                    options: p.options.clone(),
                    mode: Default::default(),
                },
            },
        )
        .unwrap()
    };
    assert!(matches!(check(&p),OperationOutput::ConfigValidation(v) if v.issues.is_empty()));
    for (key, value) in [
        ("websocket_url", Value::from("")),
        ("fast_mode", Value::from(false)),
    ] {
        p.options.insert(key.into(), value);
        assert!(matches!(check(&p),OperationOutput::ConfigValidation(v) if !v.issues.is_empty()));
        p.options.clear();
    }
    p.base_url = "https://chatgpt.com/backend-api/codex".into();
    assert!(matches!(check(&p),OperationOutput::ConfigValidation(v) if !v.issues.is_empty()));
    for input in [
        OperationInput::Infer {
            provider: p.clone(),
            request: request(),
        },
        OperationInput::Auth {
            provider: p,
            request: AuthRequest {
                step: AuthStep::Refresh,
            },
        },
    ] {
        assert!(
            matches!(stravia_vendor_codex::execute(&host,input.operation(),"siwc",input),Err(e) if matches!(e.kind,ErrorKind::Invalid))
        );
    }
}

fn siwc_provider() -> ProviderSnapshot {
    let mut p = codex_provider();
    p.channel = "siwc".into();
    p.base_url = "https://api.openai.com/v1".into();
    p
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires selected Codex Wasm"]
async fn siwc_model_discovery() {
    use serde_json::json;
    let (runtime, plugin) = load_codex().await;
    let recorded = Arc::new(Recording::default());
    let discover = async |provider| {
        execute_mock_operation(
            &runtime,
            &plugin,
            OperationInput::Discover {
                provider,
                request: DiscoverRequest::default(),
            },
            [],
            &recorded,
        )
        .await
    };
    let mut p = siwc_provider();
    p.operation_metadata.insert(
        "models_source".into(),
        json!("https://invalid.example/models"),
    );
    p.operation_metadata
        .insert("static_models".into(), json!([" b ", "a", "b"]));
    let OperationOutput::Discover(explicit) = discover(p.clone()).await.unwrap() else {
        panic!()
    };
    assert_eq!(
        explicit
            .models
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
    assert!(explicit.models.iter().all(|m| m.capabilities == ["infer"]));
    assert!(
        explicit
            .models
            .iter()
            .all(|m| m.metadata["modalities"] == json!({"input":["text"],"output":["text"]}))
    );
    p.operation_metadata.remove("static_models");
    let listed = json!({"slug":"z","visibility":"list","supported_in_api":true});
    let body = json!({"models":[
        listed,
        {"slug":"z","visibility":"hide","supported_in_api":true},
        {"slug":"case","visibility":"LIST","supported_in_api":true},
        {"slug":"b","visibility":"list","supported_in_api":true,"context_window":1,"supported_reasoning_levels":[]},
        {"slug":"missing","visibility":"list"},
        {"slug":"disabled","visibility":"list","supported_in_api":false},
        {"slug":" a ","display_name":"Model A","visibility":"list","supported_in_api":true,
         "context_window":128000,"max_output_tokens":32000,"max_context_window":256000,"input_modalities":["text","audio","image","video"],"output_modalities":["image"],
         "supported_reasoning_levels":[{"effort":"low"},{"effort":" Default "},{"effort":"null"},{"effort":" "},{"effort":" high "}],"service_tiers":[{"id":"priority"}]}
    ]});
    *recorded.siwc_failure.lock() = Some((200, body.to_string(), None));
    let OperationOutput::Discover(result) = discover(p.clone()).await.unwrap() else {
        panic!()
    };
    assert!(result.next_cursor.is_none());
    let [a, b, z] = result.models.as_slice() else {
        panic!()
    };
    assert_eq!(a.id, "a");
    assert_eq!(a.display_name, "Model A");
    assert_eq!(a.capabilities, ["infer"]);
    assert_eq!(a.metadata["context_window"], 128000);
    assert_eq!(a.metadata["limit"]["output"], 32000);
    assert_eq!(
        a.metadata["modalities"],
        json!({"input":["text","image"],"output":["text"]})
    );
    assert_eq!(a.metadata["reasoning_efforts"], json!(["low", "high"]));
    assert_eq!(z.id, "z");
    assert_eq!(z.display_name, "z");
    assert_eq!(b.metadata["context_window"], 1);
    assert_eq!(b.metadata["reasoning_efforts"], json!([]));
    assert!(!z.metadata.contains_key("reasoning_efforts"));
    assert_eq!(
        z.metadata["modalities"],
        json!({"input":["text"],"output":["text"]})
    );
    for body in [
        "{".into(),
        r#"{"models":[],"models":[{"slug":"x","visibility":"list","supported_in_api":true}]}"#.into(),
        r#"{"models":[{"slug":"x","visibility":"list","supported_in_api":false,"supported_in_api":true}]}"#.into(),
        r#"{"models":[{"slug":"x","visibility":"list","supported_in_api":true,"supported_reasoning_levels":[{"effort":"low","effort":"high"}]}]}"#.into(),
        json!([[listed]]).to_string(),
        json!({"models":[["x","list",true,null,null,null,null]]}).to_string(),
        json!({"models":[listed,null]}).to_string(),
        json!({"models":[{"slug":"x","visibility":"list","supported_in_api":true,"supported_reasoning_levels":[["high"]]}]}).to_string(),
        json!({"models":[listed,{"slug":"  ","visibility":"list","supported_in_api":true}]}).to_string(),
        json!({"data":[listed]}).to_string(),
        json!({"models":[]}).to_string(),
        json!({"models":[{"slug":"a","visibility":"list"}]}).to_string(),
        json!({"models":[listed,listed]}).to_string(),
    ] {
        *recorded.siwc_failure.lock() = Some((200, body, None));
        assert_eq!(
            discover(p.clone()).await.unwrap_err().model_error_kind(),
            Some(AiErrorKind::ServerError)
        );
    }
    for (status, kind) in [
        (401, AiErrorKind::AuthenticationError),
        (403, AiErrorKind::AuthorizationError),
        (429, AiErrorKind::QuotaExceeded),
        (500, AiErrorKind::ServerError),
    ] {
        *recorded.siwc_failure.lock() = Some((
            status,
            json!({"error":{"code":"subscription_sharing_usage_limit_exceeded"}}).to_string(),
            Some("4"),
        ));
        let error = discover(p.clone()).await.unwrap_err();
        assert_eq!(error.upstream_status(), Some(status));
        assert_eq!(error.model_error_kind(), Some(kind));
        assert_eq!(error.retry_after(), Some(Duration::from_secs(4)));
    }
    let mut padded = body.to_string();
    padded.extend(std::iter::repeat_n(' ', 4 * 1024 * 1024 - padded.len()));
    *recorded.siwc_failure.lock() = Some((200, padded.clone(), None));
    assert!(
        matches!(discover(p.clone()).await, Ok(OperationOutput::Discover(result)) if result.models.len() == 3)
    );
    padded.push(' ');
    *recorded.siwc_failure.lock() = Some((200, padded, None));
    assert!(matches!(
        discover(p.clone()).await,
        Err(RuntimeError::Plugin {
            kind: ErrorKind::ResourceExhausted,
            ..
        })
    ));
    *recorded.siwc_failure.lock() = Some((302, body.to_string(), None));
    assert_eq!(discover(p).await.unwrap_err().upstream_status(), Some(302));
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires selected Codex Wasm"]
async fn siwc_account_hold_requires_structured_evidence() {
    let (runtime, plugin) = load_codex().await;
    let recorded = Arc::new(Recording::default());
    for (status, body, held) in [
        (401, r#"{"error":{"code":"account_deactivated"}}"#, true),
        (403, r#"{"error":{"code":"account_deactivated"}}"#, true),
        (403, "Forbidden", false),
    ] {
        for input in [
            OperationInput::Discover {
                provider: siwc_provider(),
                request: DiscoverRequest::default(),
            },
            OperationInput::Infer {
                provider: siwc_provider(),
                request: request(),
            },
        ] {
            *recorded.siwc_failure.lock() = Some((status, body.into(), None));
            let error = execute_mock_operation(&runtime, &plugin, input, [], &recorded)
                .await
                .unwrap_err();
            assert_eq!(error.upstream_status(), Some(status));
            assert_eq!(error.account_hold_signal().is_some(), held);
            if !held {
                assert_eq!(
                    error.model_error_kind(),
                    Some(AiErrorKind::AuthorizationError)
                );
            }
        }
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires selected Codex Wasm"]
async fn siwc_session_and_request_headers() {
    let (runtime, plugin) = load_codex().await;
    let recorded = Arc::new(Recording::default());
    for key in [
        "target-a/session-a",
        "target-a/session-a",
        "target-a/session-b",
        "target-b/session-a",
        "",
        "",
    ] {
        let mut provider = siwc_provider();
        if !key.is_empty() {
            provider
                .operation_metadata
                .insert("session_affinity".into(), key.into());
        }
        let mut request = request();
        request.parameters.session.request_id = Some("untrusted\r\nvalue".into());
        execute_mock_operation(
            &runtime,
            &plugin,
            OperationInput::Infer { provider, request },
            [],
            &recorded,
        )
        .await
        .unwrap();
    }
    let ids = recorded.siwc_ids.lock();
    for (index, (session, request)) in ids.iter().enumerate() {
        assert_eq!(session.get_version_num(), if index < 4 { 5 } else { 7 });
        assert_eq!(request.get_version_num(), 7);
    }
    assert_eq!(ids[0].0, ids[1].0);
    assert_eq!(
        ids.iter()
            .map(|v| v.0)
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        5
    );
    assert_eq!(
        ids.iter()
            .map(|v| v.1)
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        6
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires selected Codex Wasm"]
async fn siwc_authorization_rotation_and_inference() {
    use jsonwebtoken::{Algorithm, EncodingKey, Header};
    use rsa::{PrivateKey, pkcs1::EncodeRsaPrivateKey, traits::PublicKeyParts};
    use serde_json::json;
    let (runtime, plugin) = load_codex().await;
    let recorded = Arc::new(Recording::default());
    let mut p = codex_provider();
    p.channel = "siwc".into();
    p.base_url = "https://api.openai.com/v1".into();
    p.credentials.clear();
    let auth = async |p: &ProviderSnapshot, step| {
        execute_mock_operation(
            &runtime,
            &plugin,
            OperationInput::Auth {
                provider: p.clone(),
                request: AuthRequest { step },
            },
            [],
            &recorded,
        )
        .await
    };
    let redirect = "http://127.0.0.1:1457/auth/callback";
    let start = || AuthStep::Start {
        redirect_uri: redirect.into(),
        state: "test-state".into(),
    };
    assert!(
        auth(
            &p,
            AuthStep::Start {
                redirect_uri: MOCK_REDIRECT.into(),
                state: "s".into()
            }
        )
        .await
        .is_err()
    );
    let OperationOutput::Auth(AuthResponse::Authorization { url, .. }) =
        auth(&p, start()).await.unwrap()
    else {
        panic!()
    };
    let url = url::Url::parse(&url).unwrap();
    let q: BTreeMap<_, _> = url.query_pairs().collect();
    assert_eq!(q["agent_name_hint"], "Stravia");
    assert_eq!(q["redirect_uri"], redirect);
    assert_eq!(q["client_id"], "dynamic_agent_client");
    let first_device = q["ext_agent_host_id"].to_string();
    assert!(first_device.starts_with("urn:uuid:"));
    uuid::Uuid::parse_str(&first_device).unwrap();
    let key = PrivateKey::new(&mut rand::rng(), 2048).unwrap();
    let enc = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let jwks = json!({"keys":[{"kty":"RSA","kid":"new","use":"sig","alg":"RS256","n":enc.encode(key.n().to_be_bytes()),"e":"AQAB"}]});
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some("new".into());
    let mut claims = json!({"iss":"https://auth.openai.com","aud":"assigned","iat":chrono::Utc::now().timestamp(),"exp":chrono::Utc::now().timestamp()+600,"nonce":q["nonce"],"sub":"subject"});
    let encoding = EncodingKey::from_rsa_der(key.to_pkcs1_der().unwrap().as_bytes());
    let sign = |claims: &Value| jsonwebtoken::encode(&header, claims, &encoding).unwrap();
    let exchange = |params: &str| AuthStep::Exchange {
        callback_url: format!("{redirect}?code=example&{params}"),
    };
    for params in [
        "state=wrong&client_id=assigned",
        "state=test-state",
        "state=test-state&client_id=assigned&client_id=other",
        "state=test-state&client_id=assigned#x",
    ] {
        assert!(auth(&p, exchange(params)).await.is_err());
    }
    let grant = |jwt: &str| json!({"access_token":"synthetic","refresh_token":"initial","id_token":jwt,"expires_in":3600});
    // 匿名预取失败不能消费 code；同一回调在密钥服务恢复后仍可兑换。
    let mut stale = jwks.clone();
    stale["keys"][0]["kid"] = json!("old");
    let bad_key = |name: &str, value: Value| {
        let mut invalid = jwks.clone();
        invalid["keys"][0][name] = value;
        invalid
    };
    let mut even = key.n().to_be_bytes();
    *even.last_mut().unwrap() &= !1;
    let mut short = [0xff_u8; 256];
    short[0] = 0x7f;
    for malformed in [
        bad_key("e", json!("AA")),
        bad_key("e", json!("AQ")),
        bad_key("e", json!("BA")),
        bad_key("n", json!(enc.encode([0_u8; 256]))),
        bad_key("n", json!(enc.encode(even))),
        bad_key("n", json!(enc.encode(short))),
        json!({"error":"maintenance"}),
        json!({"keys":[]}),
        json!({"keys":[{"kty":"RSA","kid":"new"}]}),
    ] {
        recorded.siwc.lock().push_back(LoginReply::Json(malformed));
        let err = auth(&p, exchange("state=test-state&client_id=assigned"))
            .await
            .unwrap_err();
        assert!(err.is_upstream_failure());
        assert!(
            recorded
                .private_state
                .lock()
                .as_ref()
                .is_some_and(|v| v != b"null")
        );
    }
    for case in [
        "signature",
        "audience",
        "nonce",
        "issuer",
        "issuer_array",
        "expires_now",
        "extra_aud",
        "other_azp",
        "expired",
        "future",
        "scope",
        "jku",
        "kid",
    ] {
        let OperationOutput::Auth(AuthResponse::Authorization { url, .. }) =
            auth(&p, start()).await.unwrap()
        else {
            panic!()
        };
        let url = url::Url::parse(&url).unwrap();
        let query: BTreeMap<_, _> = url.query_pairs().collect();
        let mut invalid = claims.clone();
        invalid["nonce"] = json!(query["nonce"]);
        match case {
            "nonce" => invalid["nonce"] = json!("wrong"),
            "issuer" => invalid["iss"] = json!("https://example.invalid"),
            "issuer_array" => invalid["iss"] = json!(["https://auth.openai.com"]),
            "expires_now" => {
                let now = chrono::Utc::now().timestamp();
                invalid["iat"] = json!(now - 60);
                invalid["exp"] = json!(now);
            }
            "extra_aud" => {
                invalid["aud"] = json!(["other", "assigned"]);
                invalid["azp"] = json!("assigned");
            }
            "other_azp" => invalid["azp"] = json!("other"),
            "expired" => {
                invalid["exp"] = json!(2);
                invalid["iat"] = json!(1);
            }
            "future" => invalid["nbf"] = json!(chrono::Utc::now().timestamp() + 60),
            _ => {}
        }
        let mut jwt = sign(&invalid);
        if case == "signature" {
            let pos = jwt.rfind('.').unwrap() + 1;
            let replace = if jwt.as_bytes()[pos] == b'A' {
                "B"
            } else {
                "A"
            };
            jwt.replace_range(pos..=pos, replace);
        }
        if case == "jku" {
            let mut remote = header.clone();
            remote.jku = Some("https://example.invalid".into());
            jwt = jsonwebtoken::encode(&remote, &invalid, &encoding).unwrap();
        }
        let mut token = grant(&jwt);
        if case == "scope" {
            token["scope"] = json!("openid profile");
        }
        if case == "kid" {
            recorded.siwc_json([stale.clone(), token, stale.clone()]);
        } else {
            recorded.siwc_json([jwks.clone(), token]);
        }
        let params = if case == "audience" {
            "state=test-state&client_id=other"
        } else {
            "state=test-state&client_id=assigned"
        };
        assert!(auth(&p, exchange(params)).await.is_err(), "{case}");
        assert!(recorded.siwc.lock().is_empty());
        // 未追加任何网络响应，重复提交必须在出站前失败。
        assert!(auth(&p, exchange(params)).await.is_err());
    }
    // 新会话使用新 nonce，生成匹配的签名。
    let OperationOutput::Auth(AuthResponse::Authorization { url, .. }) =
        auth(&p, start()).await.unwrap()
    else {
        panic!()
    };
    let url = url::Url::parse(&url).unwrap();
    let q: BTreeMap<_, _> = url.query_pairs().collect();
    claims["nonce"] = json!(q["nonce"]);
    let jwt = sign(&claims);
    assert_eq!(q["code_challenge_method"], "S256");
    *recorded.oauth_challenge.lock() = Some(q["code_challenge"].to_string());
    for malformed in [json!({"keys":[{}]}), json!({"keys":false})] {
        recorded.siwc_json([malformed]);
        assert!(
            auth(&p, exchange("state=test-state&client_id=assigned"))
                .await
                .unwrap_err()
                .is_upstream_failure()
        );
    }
    recorded.siwc_json([stale.clone(), grant(&jwt), jwks.clone()]);
    let OperationOutput::Auth(AuthResponse::Credentials { values, .. }) =
        auth(&p, exchange("state=test-state&client_id=assigned"))
            .await
            .unwrap()
    else {
        panic!()
    };
    assert_eq!(values["subject_id"], "subject");
    assert_ne!(first_device, q["ext_agent_host_id"]);
    assert_eq!(values["ext_agent_host_id"], q["ext_agent_host_id"].as_ref());
    assert_eq!(values["client_id"], "assigned");
    assert!(!values.contains_key("id_token"));
    assert_eq!(
        values["nonce_sha256"],
        enc.encode(Sha256::digest(q["nonce"].as_bytes()))
    );
    assert!(!values.contains_key("nonce"));
    assert!(recorded.oauth_challenge.lock().is_none());
    p.operation_metadata.clear();
    p.credentials = values;
    for status in [401, 403] {
        recorded
            .siwc
            .lock()
            .push_back(LoginReply::Status(status, None));
        let error = auth(&p, AuthStep::Refresh).await.unwrap_err();
        assert!(error.is_upstream_failure());
        assert_ne!(error.upstream_status(), Some(401));
        assert_ne!(
            error.model_error_kind(),
            Some(AiErrorKind::AuthenticationError)
        );
    }
    assert!(recorded.refresh_grants.lock().is_empty());
    for (field, value) in [("sub", "another"), ("nonce", "wrong")] {
        let mut invalid = claims.clone();
        invalid[field] = json!(value);
        let mut bad = p.clone();
        bad.credentials.insert("refresh_token".into(), field.into());
        recorded.siwc_json([jwks.clone(), grant(&sign(&invalid))]);
        assert!(matches!(
            auth(&bad, AuthStep::Refresh).await,
            Err(RuntimeError::Plugin {
                kind: ErrorKind::Auth,
                ..
            })
        ));
    }
    for (status, code) in [
        (429, None),
        (400, Some("slow_down")),
        (503, Some("temporarily_unavailable")),
        (400, Some("rate_limit_exceeded")),
    ] {
        let attempts = recorded.refresh_grants.lock().len();
        recorded.siwc.lock().extend([
            LoginReply::Json(jwks.clone()),
            LoginReply::Status(status, code.map(|code| json!({"error":code}))),
        ]);
        let error = auth(&p, AuthStep::Refresh).await.unwrap_err();
        assert!(error.is_upstream_failure());
        assert_eq!(error.upstream_status(), Some(status));
        assert!(
            !error
                .diagnostic_message()
                .unwrap_or_default()
                .contains("Sign in again")
        );
        // 模拟退避后的下一次宿主刷新。未签发新 grant 时允许重新提交。
        recorded.siwc_json([
            jwks.clone(),
            json!({"access_token":"next","expires_in":3600}),
        ]);
        let OperationOutput::Auth(AuthResponse::Credentials { values, .. }) =
            auth(&p, AuthStep::Refresh).await.unwrap()
        else {
            panic!()
        };
        assert_eq!(values["refresh_token"], p.credentials["refresh_token"]);
        assert_eq!(recorded.refresh_grants.lock().len(), attempts + 2);
    }
    // 断流、网关超时、轮转后无法验签或响应畸形，都不能证明旧凭据可复用。
    let invalid_rotation = |value: Value| {
        vec![
            LoginReply::Json(jwks.clone()),
            LoginReply::Json(
                json!({"access_token":"next","expires_in":3600,"refresh_token":value}),
            ),
        ]
    };
    for (old, reply) in [
        ("object", invalid_rotation(json!({}))),
        ("number", invalid_rotation(json!(7))),
        ("array", invalid_rotation(json!([]))),
        ("boolean", invalid_rotation(json!(false))),
        ("whitespace", invalid_rotation(json!(" "))),
        (
            "bad-gateway",
            vec![
                LoginReply::Json(jwks.clone()),
                LoginReply::Status(502, None),
            ],
        ),
        (
            "timeout",
            vec![
                LoginReply::Json(jwks.clone()),
                LoginReply::Status(504, None),
            ],
        ),
        (
            "conflicting",
            vec![
                LoginReply::Json(jwks.clone()),
                LoginReply::Status(
                    503,
                    Some(json!({"error":"temporarily_unavailable","refresh_token":"unexpected"})),
                ),
            ],
        ),
        (
            "stream-lost",
            vec![LoginReply::Json(jwks.clone()), LoginReply::Disconnect],
        ),
        (
            "key-unavailable",
            vec![
                LoginReply::Json(stale.clone()),
                LoginReply::Json(grant(&jwt)),
                LoginReply::Status(503, None),
            ],
        ),
    ] {
        let mut uncertain = p.clone();
        uncertain
            .credentials
            .insert("refresh_token".into(), old.into());
        recorded.siwc.lock().extend(reply);
        let attempts = recorded.refresh_grants.lock().len();
        let error = auth(&uncertain, AuthStep::Refresh).await.unwrap_err();
        assert!(
            error
                .diagnostic_message()
                .is_some_and(|m| m.contains("Sign in again"))
        );
        assert!(recorded.siwc.lock().is_empty());
        assert!(
            recorded
                .state
                .lock()
                .iter()
                .any(|(name, cell)| name.starts_with("provider:")
                    && cell.snapshot.payload.as_deref()
                        == Some(Sha256::digest(old.as_bytes()).as_slice()))
        );
        assert!(matches!(
            auth(&uncertain, AuthStep::Refresh).await,
            Err(RuntimeError::Plugin {
                kind: ErrorKind::Auth,
                ..
            })
        ));
        assert_eq!(recorded.refresh_grants.lock().len(), attempts + 1);
    }
    // 新授权不会被旧指纹锁住；轮转后只能使用最新凭据。返回原令牌或不返回时允许下一次刷新。
    let mut no_nonce = claims.clone();
    no_nonce.as_object_mut().unwrap().remove("nonce");
    for (rotated, id) in [
        (Some("rotated"), Some(jwt.clone())),
        (None, Some(sign(&no_nonce))),
        (Some(""), None),
        (Some("rotated"), None),
        (None, None),
    ] {
        let mut next = json!({"access_token":"next","refresh_token":rotated,"expires_in":3600});
        if let Some(id) = id {
            next["id_token"] = id.into();
        }
        recorded.siwc_json([jwks.clone(), next]);
        let OperationOutput::Auth(AuthResponse::Credentials { values, .. }) =
            auth(&p, AuthStep::Refresh).await.unwrap()
        else {
            panic!()
        };
        assert_eq!(
            recorded.refresh_grants.lock().last(),
            Some(
                &Sha256::digest(p.credentials["refresh_token"].as_str().unwrap().as_bytes())
                    .to_vec()
            )
        );
        assert_eq!(values["refresh_token"], "rotated");
        assert_eq!(values["nonce_sha256"], p.credentials["nonce_sha256"]);
        assert_eq!(values["ext_agent_host_id"], q["ext_agent_host_id"].as_ref());
        if p.credentials["refresh_token"] != values["refresh_token"] {
            // 模拟新凭据未能落库。旧快照不得重发上一轮 grant。
            assert!(matches!(
                auth(&p, AuthStep::Refresh).await,
                Err(RuntimeError::Plugin {
                    kind: ErrorKind::Auth,
                    ..
                })
            ));
        }
        p.credentials = values;
    }
    // 即使从相同的连接草稿复制，新建授权也不沿用原设备。
    let OperationOutput::Auth(AuthResponse::Authorization { url, .. }) =
        auth(&p.clone(), start()).await.unwrap()
    else {
        panic!()
    };
    let cloned = url::Url::parse(&url).unwrap();
    let clone_query: BTreeMap<_, _> = cloned.query_pairs().collect();
    assert_ne!(clone_query["ext_agent_host_id"], q["ext_agent_host_id"]);
    for enabled in [false, true] {
        let mut r = request();
        r.stream.enabled = enabled;
        execute_mock_operation(
            &runtime,
            &plugin,
            OperationInput::Infer {
                provider: p.clone(),
                request: r,
            },
            [],
            &recorded,
        )
        .await
        .unwrap_or_else(|e| panic!("SIWC stream={enabled}: {:?}", e.diagnostic_message()));
        assert!(
            recorded
                .deltas
                .lock()
                .drain(..)
                .any(|d| matches!(d, AiStreamDelta::Done { .. }))
        );
    }
    assert!(matches!(
        auth(&p, AuthStep::Revoke).await,
        Err(RuntimeError::Plugin {
            kind: ErrorKind::Unsupported,
            ..
        })
    ));
    assert!(recorded.siwc.lock().is_empty());
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires selected Codex Wasm"]
async fn siwc_usage_limit_http_and_sse() {
    use serde_json::json;
    let (runtime, plugin) = load_codex().await;
    for code in [
        "subscription_sharing_usage_limit_exceeded",
        "subscription_sharing_workplace_individual_usage_limit_exceeded",
    ] {
        let error = json!({"code":code,"message":"usage limit"});
        let mut failed = response_resource("failed", json!([]), "resp_siwc_limit");
        failed["error"] = error.clone();
        let created = json!({"type":"response.created","response":response_resource("in_progress",json!([]),"resp_siwc_limit")});
        let event = json!({"type":"response.failed","status_code":429,"response":failed});
        let stream_error =
            json!({"type":"error","status_code":429,"code":code,"message":"usage limit"});
        for (status, body) in [
            (429, json!({"error":error}).to_string()),
            (
                200,
                format!(
                    "event: response.created\ndata: {created}\n\nevent: response.failed\ndata: {event}\n\n"
                ),
            ),
            (200, format!("event: error\ndata: {stream_error}\n\n")),
        ] {
            let recorded = Arc::new(Recording::default());
            *recorded.siwc_failure.lock() = Some((status, body, Some("4")));
            let mut p = codex_provider();
            p.channel = "siwc".into();
            p.base_url = "https://api.openai.com/v1".into();
            let failure = execute_mock_operation(
                &runtime,
                &plugin,
                OperationInput::Infer {
                    provider: p,
                    request: request(),
                },
                [],
                &recorded,
            )
            .await
            .unwrap_err();
            assert_eq!(failure.model_error_kind(), Some(AiErrorKind::QuotaExceeded));
            assert_eq!(failure.upstream_status(), Some(429));
            assert_eq!(failure.retry_after(), Some(Duration::from_secs(4)));
            assert!(!failure.is_vendor_invalid_request());
        }
    }
}

struct ScriptedHttpResponse {
    status: u16,
    retry_after: Option<&'static str>,
    body: Mutex<Result<Option<Vec<u8>>, HostFailure>>,
}
#[async_trait]
impl HostHttpResponse for ScriptedHttpResponse {
    async fn status(&self) -> Result<u16, HostFailure> {
        Ok(self.status)
    }
    async fn headers(&self) -> Result<Vec<Field>, HostFailure> {
        Ok(self
            .retry_after
            .into_iter()
            .map(|v| Field {
                name: "retry-after".into(),
                bytes: v.as_bytes().to_vec(),
            })
            .collect())
    }
    async fn read_body(&self) -> Result<Option<Vec<u8>>, HostFailure> {
        std::mem::replace(&mut *self.body.lock(), Ok(None))
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires selected Codex Wasm"]
async fn siwc_plain_rate_limit_keeps_frame_retry_after() {
    let (runtime, plugin) = load_codex().await;
    for outer in [None, Some("11")] {
        let recorded = Arc::new(Recording::default());
        let frame = serde_json::json!({"type":"error","status_code":429,"error":{"type":"rate_limit_error","message":"try later"},"headers":{"Retry-After":"7"}});
        *recorded.siwc_failure.lock() =
            Some((200, format!("event: error\ndata: {frame}\n\n"), outer));
        let mut provider = codex_provider();
        provider.channel = "siwc".into();
        provider.base_url = "https://api.openai.com/v1".into();
        let failure = execute_mock_operation(
            &runtime,
            &plugin,
            OperationInput::Infer {
                provider,
                request: request(),
            },
            [],
            &recorded,
        )
        .await
        .unwrap_err();
        assert_eq!(
            failure.model_error_kind(),
            Some(AiErrorKind::RateLimitError)
        );
        assert_eq!(failure.upstream_status(), Some(429));
        assert_eq!(failure.retry_after(), Some(Duration::from_secs(7)));
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires selected Codex Wasm"]
async fn siwc_mixed_tools_over_zstd_http() {
    use serde_json::json;
    use stravia_protocol_codec::codec::open_responses::decoder::ResponsesDecoder;
    use tokio::io::AsyncWriteExt;
    let (runtime, plugin) = load_codex().await;
    let mut provider = codex_provider();
    provider.channel = "siwc".into();
    provider.base_url = "https://api.openai.com/v1".into();
    let schema = json!({"type":"object","properties":{"metadata":{"type":"string"},"temperature":{"type":"number"}}});
    let input = |choice: Value| {
        OperationInput::Infer{provider:provider.clone(),request:ResponsesDecoder.decode_request(json!({
        "model":"fixture","input":"hello","tool_choice":choice,
        "tools":[{"type":"function","name":"lookup","parameters":schema},{"type":"web_search"},{"type":"custom","name":"edit","description":"edit text"}]
    })).unwrap()}
    };
    let blocked = Arc::new(Recording::default());
    let error = execute_mock_operation(
        &runtime,
        &plugin,
        input(json!({"type":"web_search"})),
        [],
        &blocked,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        RuntimeError::Plugin {
            kind: ErrorKind::Unsupported,
            ..
        }
    ));
    assert!(!blocked.events.lock().contains(&"started"));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let recorded = Arc::new(Recording {
        siwc_address: Some(format!("http://{}", listener.local_addr().unwrap())),
        ..Default::default()
    });
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let (request, end, headers) = read_http_request(&mut socket).await;
        assert!(headers.starts_with("POST /v1/responses HTTP/1.1"));
        assert!(
            headers
                .lines()
                .any(|line| line.eq_ignore_ascii_case("content-encoding: zstd"))
        );
        assert!(
            headers
                .lines()
                .any(|line| line.eq_ignore_ascii_case("accept-encoding: zstd,gzip"))
        );
        let decoded = zstd::stream::decode_all(&request[end..]).unwrap();
        let response = zstd::stream::encode_all(astra_sse("resp_zstd").as_bytes(), 1).unwrap();
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Encoding: zstd\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            response.len()
        );
        socket.write_all(header.as_bytes()).await.unwrap();
        socket.write_all(&response).await.unwrap();
        serde_json::from_slice::<Value>(&decoded).unwrap()
    });
    execute_mock_operation(&runtime, &plugin, input(json!("auto")), [], &recorded)
        .await
        .unwrap();
    let body = server.await.unwrap();
    assert_eq!(body["tool_choice"], "auto");
    let tools = body["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert!(tools.iter().any(|tool| tool["type"] == "function"
        && tool["name"] == "lookup"
        && tool["parameters"] == schema));
    assert!(
        tools
            .iter()
            .any(|tool| tool["type"] == "custom" && tool["name"] == "edit")
    );
    assert!(
        recorded
            .deltas
            .lock()
            .iter()
            .any(|d| matches!(d, AiStreamDelta::Done { .. }))
    );
}

fn mock_access_token() -> String {
    let claims = serde_json::json!({
        "https://api.openai.com/auth": {"chatgpt_account_id": MOCK_ACCOUNT}
    });
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
    format!("e30.{claims}.synthetic")
}

struct MockSocket {
    frames: Mutex<std::vec::IntoIter<WebSocketMessage>>,
    recorded: Arc<Recording>,
    fresh: bool,
}

#[async_trait]
impl HostWebSocket for MockSocket {
    fn handshake_status(&self) -> u16 {
        101
    }
    fn handshake_headers(&self) -> Vec<Field> {
        self.recorded.handshake_headers.lock().clone()
    }
    fn is_fresh_handshake(&self) -> bool {
        self.fresh
    }
    async fn send(&self, message: WebSocketMessage) -> Result<(), HostFailure> {
        if let WebSocketMessage::Text(text) = &message {
            // Field order is wire behavior; only parse after checking the raw text.
            assert!(
                text.starts_with(r#"{"type":"response.create","model":"#),
                "{text}"
            );
            self.recorded
                .sent
                .lock()
                .push(serde_json::from_str(text).expect("Codex sent valid JSON"));
        }
        Ok(())
    }

    async fn next(&self) -> Result<Option<WebSocketMessage>, HostFailure> {
        Ok(self.frames.lock().next())
    }

    async fn close(&self, continuation_id: Option<String>) -> Result<(), HostFailure> {
        self.recorded.closed.lock().push(continuation_id);
        Ok(())
    }
}

#[async_trait]
impl HostServices for MockServices {
    fn validate_net_option(&self, key: &str, value: &str) -> Result<(), net::OptionError> {
        net::validate_host_option(key, value)
    }
    fn http_start(
        &self,
        request: Request,
        _options: Options,
    ) -> Result<Arc<dyn HostHttpResponse>, HostFailure> {
        let body = match (request.method.as_str(), request.url.as_str()) {
            ("GET", "https://auth.openai.com/.well-known/jwks.json")
            | ("POST", "https://auth.openai.com/api/accounts/oauth/token") => {
                assert!(_options.iter().any(|x| x == ("http.redirect", "manual")));
                if request.method == "POST" {
                    let form: BTreeMap<_, _> = url::form_urlencoded::parse(&request.body).collect();
                    assert!(!form.contains_key("scope"));
                    if form["grant_type"] == "authorization_code" {
                        assert_eq!(form["redirect_uri"], "http://127.0.0.1:1457/auth/callback");
                        if let Some(challenge) = self.recorded.oauth_challenge.lock().take() {
                            let verifier = &form["code_verifier"];
                            assert!((43..=128).contains(&verifier.len()));
                            assert_eq!(
                                base64::engine::general_purpose::URL_SAFE_NO_PAD
                                    .encode(Sha256::digest(verifier.as_bytes())),
                                challenge
                            );
                        }
                    } else {
                        assert_eq!(form["grant_type"], "refresh_token");
                        assert_eq!(form["client_id"], "assigned");
                        self.recorded
                            .refresh_grants
                            .lock()
                            .push(Sha256::digest(form["refresh_token"].as_bytes()).to_vec());
                    }
                }
                match self
                    .recorded
                    .siwc
                    .lock()
                    .pop_front()
                    .expect("unexpected authorization request")
                {
                    LoginReply::Json(body) => body,
                    LoginReply::Status(status, body) => {
                        return Ok(Arc::new(ScriptedHttpResponse {
                            status,
                            retry_after: None,
                            body: Mutex::new(Ok(Some(
                                body.map(|v| serde_json::to_vec(&v).unwrap())
                                    .unwrap_or_default(),
                            ))),
                        }));
                    }
                    LoginReply::Disconnect => {
                        return Ok(Arc::new(ScriptedHttpResponse {
                            status: 200,
                            retry_after: None,
                            body: Mutex::new(Err(HostFailure::new(
                                ErrorKind::upstream_unknown(),
                                "stream interrupted",
                            ))),
                        }));
                    }
                }
            }
            ("GET", "https://api.openai.com/v1/models") => {
                assert!(_options.iter().any(|x| x == ("http.redirect", "manual")));
                assert!(request.body.is_empty());
                assert_eq!(request.headers.iter().count(), 1);
                let p = siwc_provider();
                let expected =
                    format!("Bearer {}", p.credentials["access_token"].as_str().unwrap());
                assert!(request.headers.get("authorization") == Some(expected.as_bytes()));
                let (status, body, retry_after) = self
                    .recorded
                    .siwc_failure
                    .lock()
                    .take()
                    .expect("unexpected model request");
                return Ok(Arc::new(ScriptedHttpResponse {
                    status,
                    retry_after,
                    body: Mutex::new(Ok(Some(body.into_bytes()))),
                }));
            }
            ("POST", "https://api.openai.com/v1/responses") => {
                assert!(
                    _options
                        .iter()
                        .any(|x| x == ("http.request-encoding", "zstd"))
                );
                assert!(_options.iter().any(|x| x == ("http.redirect", "manual")));
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                assert_eq!(body["store"], false);
                assert_eq!(body["stream"], true);
                assert!(request.headers.get("chatgpt-account-id").is_none());
                for name in ["originator", "agent_name_hint", "user-agent", "cookie"] {
                    assert!(request.headers.get(name).is_none());
                }
                let id = |name| {
                    let bytes = request.headers.get(name).unwrap();
                    let uuid = uuid::Uuid::try_parse_ascii(bytes).unwrap();
                    assert_eq!(bytes, uuid.hyphenated().to_string().as_bytes());
                    uuid
                };
                let session = id("session-id");
                assert_eq!(session, id("thread-id"));
                let request_id = id("x-client-request-id");
                assert_ne!(session, request_id);
                self.recorded.siwc_ids.lock().push((session, request_id));
                assert!(
                    _options
                        .iter()
                        .any(|x| x == ("http.response-decoding", "zstd,gzip"))
                );
                if let Some((status, body, retry_after)) = self.recorded.siwc_failure.lock().take()
                {
                    return Ok(Arc::new(ScriptedHttpResponse {
                        status,
                        retry_after,
                        body: Mutex::new(Ok(Some(body.into_bytes()))),
                    }));
                }
                if let Some(address) = &self.recorded.siwc_address {
                    // 模拟 Net 宿主在 WIT 之外按插件指定编码压缩；真实 HTTP 只走测试监听器。
                    let client = reqwest::Client::builder()
                        .no_proxy()
                        .redirect(reqwest::redirect::Policy::none())
                        .zstd(true)
                        .build()
                        .unwrap();
                    let mut out = client.post(format!("{address}/v1/responses"));
                    for field in request.headers.into_vec() {
                        out = out.header(field.name, field.bytes);
                    }
                    let wire = zstd::stream::encode_all(request.body.as_slice(), 1).unwrap();
                    return Ok(Arc::new(LoopbackResponse {
                        client,
                        request: Mutex::new(Some(out.body(wire).build().unwrap())),
                        response: tokio::sync::OnceCell::new(),
                        coalesce_body: false,
                    }));
                }
                let sse = astra_sse("resp_siwc");
                return Ok(Arc::new(MockHttpResponse(Mutex::new(Some(
                    sse.into_bytes(),
                )))));
            }
            ("POST", "https://auth.openai.com/oauth/token") => {
                let challenge = self
                    .recorded
                    .oauth_challenge
                    .lock()
                    .take()
                    .expect("mock login");
                let form: BTreeMap<_, _> = url::form_urlencoded::parse(&request.body).collect();
                assert_eq!(form["grant_type"], "authorization_code");
                assert_eq!(form["redirect_uri"], MOCK_REDIRECT);
                assert_eq!(form["code"], "contract-test-code");
                let supplied = base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .encode(Sha256::digest(form["code_verifier"].as_bytes()));
                assert_eq!(supplied, challenge);
                serde_json::json!({"access_token":mock_access_token(), "expires_in":3600})
            }
            ("GET", "https://chatgpt.com/backend-api/codex/models?client_version=0.180.0") => {
                assert_eq!(request.headers.get("version"), Some(&b"0.180.0"[..]));
                assert_eq!(
                    request.headers.get("chatgpt-account-id"),
                    Some(MOCK_ACCOUNT.as_bytes())
                );
                assert_eq!(
                    request.headers.get("authorization"),
                    Some(format!("Bearer {}", mock_access_token()).as_bytes())
                );
                serde_json::json!({"models":[{
                    "slug":ASTRA, "visibility":"list", "context_window":272000,
                    "max_context_window":872000,
                    "minimal_client_version":"0.177.0", "use_responses_lite":true,
                    "prefer_websockets":true, "default_reasoning_level":"low",
                    "supports_reasoning_summary_parameter":true,
                    "support_verbosity":true, "default_verbosity":"low"
                }]})
            }
            ("POST", "https://chatgpt.com/backend-api/codex/responses") => {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                assert_eq!(body["model"], ASTRA);
                assert_eq!(
                    request
                        .headers
                        .get("x-openai-internal-codex-responses-lite"),
                    None
                );
                let sse = astra_sse("resp_lite_replay");
                assert!(self.recorded.http_replay.lock().replace(body).is_none());
                return Ok(Arc::new(MockHttpResponse(Mutex::new(Some(
                    sse.into_bytes(),
                )))));
            }
            _ => return Err(HostFailure::new(ErrorKind::Trapped, "unexpected HTTP path")),
        };
        Ok(Arc::new(MockHttpResponse(Mutex::new(Some(
            body.to_string().into_bytes(),
        )))))
    }

    async fn ws_connect(
        &self,
        request: ConnectRequest,
        options: Options,
    ) -> Result<Arc<dyn HostWebSocket>, HostFailure> {
        if let Some((url, official)) = self.recorded.handshake_expectation {
            assert_eq!(request.url, url);
            let position = |name| {
                request
                    .headers
                    .iter()
                    .position(|header| header.name == name)
            };
            let installation = position("x-codex-installation-id");
            let beta = position("openai-beta").unwrap();
            let originator = position("originator").unwrap();
            let routing = position("x-codex-routing-hint").unwrap();
            if official {
                assert_eq!(installation, Some(originator + 1));
                assert_eq!(beta, routing + 1);
            } else {
                assert!(installation.is_none());
                assert_eq!(beta, originator + 1);
            }
        }
        let get = |key: &str| {
            options
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.to_owned())
        };
        assert_eq!(get(net::keys::SHAPE).as_deref(), Some("plugin:codex-ws"));
        let continuation_id = get(net::keys::CONTINUATION);
        let continuation_requested = continuation_id.is_some();
        self.recorded.connections.lock().push(ConnectionRecord {
            headers: request
                .headers
                .into_vec()
                .into_iter()
                .map(|f| (f.name, String::from_utf8(f.bytes).unwrap()))
                .collect(),
            continuation_id,
            reuse_max_age_millis: get(net::keys::REUSE_MAX_AGE).map(|v| v.parse().unwrap()),
            compression: get(net::keys::WS_COMPRESSION),
        });
        let connect = self
            .connects
            .lock()
            .pop_front()
            .expect("unexpected extra WebSocket connection");
        let frames = match connect {
            Connect::Miss => {
                assert!(continuation_requested, "only a continuation can miss");
                return Err(HostFailure::new(
                    ErrorKind::ContinuationUnavailable,
                    "requested WebSocket continuation is not available locally",
                ));
            }
            Connect::Frames(frames) => frames,
        };
        Ok(Arc::new(MockSocket {
            frames: Mutex::new(
                frames
                    .into_iter()
                    .map(WebSocketMessage::Text)
                    .collect::<Vec<_>>()
                    .into_iter(),
            ),
            recorded: Arc::clone(&self.recorded),
            fresh: !continuation_requested,
        }))
    }

    async fn read_private_state(&self) -> Result<Option<Vec<u8>>, HostFailure> {
        Ok(self.recorded.private_state.lock().clone())
    }

    async fn write_private_state(&self, bytes: Vec<u8>) -> Result<(), HostFailure> {
        *self.recorded.private_state.lock() = Some(bytes);
        Ok(())
    }

    async fn open_state(
        &self,
        scope: StateScope,
        key: String,
    ) -> Result<Arc<dyn HostStateCell>, StateError> {
        Ok(test_cell(
            &self.recorded.state,
            if scope == StateScope::Conversation {
                "conversation"
            } else {
                "provider"
            },
            key,
        ))
    }

    async fn open_volatile_state(&self, key: String) -> Result<Arc<dyn HostStateCell>, StateError> {
        Ok(test_cell(&self.recorded.state, "volatile", key))
    }

    async fn emit_event(&self, event: RuntimeEvent) -> Result<(), HostFailure> {
        let label = match event {
            RuntimeEvent::UpstreamStarted => Some("started"),
            RuntimeEvent::Delta(delta) => {
                self.recorded.deltas.lock().push(delta);
                None
            }
            RuntimeEvent::Failed { .. } => Some("failed"),
            RuntimeEvent::Completed => Some("completed"),
            _ => None,
        };
        if let Some(label) = label {
            self.recorded.events.lock().push(label);
        }
        Ok(())
    }

    fn log(&self, level: LogLevel, message: &str) {
        let level = match level {
            LogLevel::Debug => "debug",
            LogLevel::Info => "info",
            LogLevel::Warn => "warn",
            LogLevel::Error => "error",
        };
        self.recorded
            .logs
            .lock()
            .push(format!("{level}: {message}"));
    }

    fn generation_is_current(&self, _generation: u64) -> bool {
        true
    }
}

fn codex_provider() -> ProviderSnapshot {
    ProviderSnapshot {
        provider_id: "openai-codex".into(),
        channel: "codex".into(),
        base_url: "https://chatgpt.com/backend-api/codex".into(),
        protocol: "open-responses".into(),
        options: BTreeMap::new(),
        credentials: BTreeMap::from([
            (
                "access_token".into(),
                serde_json::Value::String("test-token".into()),
            ),
            (
                "account_id".into(),
                serde_json::Value::String("acct-test".into()),
            ),
        ]),
        model: Some("gpt-6-astra".into()),
        model_metadata: None,
        client_headers: Vec::new(),
        operation_metadata: BTreeMap::from([
            (
                "client_installation_id".into(),
                serde_json::json!("00000000-0000-4000-8000-000000000001"),
            ),
            (
                "logical_turn_id".into(),
                serde_json::json!("00000000-0000-7000-8000-000000000002"),
            ),
            (
                "logical_turn_started_at_ms".into(),
                serde_json::json!(1790129800000_i64),
            ),
            (
                "context_window_id".into(),
                serde_json::json!("00000000-0000-7000-8000-000000000003"),
            ),
            ("context_window_index".into(), serde_json::json!(0)),
        ]),
    }
}

fn set_history_boundaries(
    provider: &mut ProviderSnapshot,
    current: &str,
    entries: &[(&str, usize)],
) {
    let boundaries: Vec<Value> = entries
        .iter()
        .map(|(id, item_index)| serde_json::json!({"id":id, "item_index":item_index}))
        .collect();
    let window = provider.operation_metadata["context_window_id"].clone();
    provider.operation_metadata.insert(
        "history_boundaries".into(),
        serde_json::json!({
            "version":1, "window_id":window,
            "coverage":"complete", "boundaries":boundaries, "current_boundary_id":current
        }),
    );
}

fn response_resource(status: &str, output: serde_json::Value, id: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id, "object": "response", "created_at": 1790129800, "completed_at": 1790129810,
        "status": status, "incomplete_details": null, "model": "gpt-6-astra",
        "previous_response_id": null, "instructions": null, "output": output, "error": null,
        "tools": [], "tool_choice": "auto", "truncation": "disabled", "parallel_tool_calls": true,
        "text": {"format": {"type": "text"}}, "top_p": null, "presence_penalty": null,
        "frequency_penalty": null, "top_logprobs": null, "temperature": null,
        "reasoning": {"effort": "high", "summary": "auto"},
        "usage": {
            "input_tokens": 10, "output_tokens": 20, "total_tokens": 30,
            "input_tokens_details": {"cached_tokens": 0},
            "output_tokens_details": {"reasoning_tokens": 12}
        },
        "max_output_tokens": null, "max_tool_calls": null, "store": false, "background": false,
        "service_tier": "default", "metadata": {}, "safety_identifier": null, "prompt_cache_key": null
    })
}

fn codex_frames(encrypted_len: usize, response_id: &str) -> Vec<String> {
    let encrypted = "gAAAAA".to_string() + &"x".repeat(encrypted_len);
    let reasoning = serde_json::json!({
        "type": "reasoning",
        "id": "rs_1",
        "summary": [{"type": "summary_text", "text": "thinking"}],
        "content": [],
        "encrypted_content": encrypted,
    });
    let message = serde_json::json!({
        "type": "message",
        "id": "msg_1",
        "status": "completed",
        "role": "assistant",
        "content": [{"type": "output_text", "text": "你好，我是 ChatGPT。"}],
    });
    vec![
        serde_json::json!({
            "type": "response.created", "sequence_number": 0,
            "response": response_resource("in_progress", serde_json::json!([]), response_id)
        })
        .to_string(),
        serde_json::json!({
            "type": "response.output_item.added", "sequence_number": 1, "output_index": 0,
            "item": {"type": "reasoning", "id": "rs_1", "summary": [], "content": []}
        })
        .to_string(),
        serde_json::json!({
            "type": "response.output_item.done", "sequence_number": 2, "output_index": 0,
            "item": reasoning
        })
        .to_string(),
        serde_json::json!({
            "type": "response.output_item.added", "sequence_number": 3, "output_index": 1,
            "item": {"type": "message", "id": "msg_1", "status": "in_progress", "role": "assistant", "content": []}
        })
        .to_string(),
        serde_json::json!({
            "type": "response.content_part.added", "sequence_number": 4,
            "output_index": 1, "content_index": 0, "item_id": "msg_1",
            "part": {"type": "output_text", "text": ""}
        })
        .to_string(),
        serde_json::json!({
            "type": "response.output_text.delta", "sequence_number": 5,
            "output_index": 1, "content_index": 0, "item_id": "msg_1",
            "delta": "你好，我是 ChatGPT。"
        })
        .to_string(),
        serde_json::json!({
            "type": "response.output_text.done", "sequence_number": 6,
            "output_index": 1, "content_index": 0, "item_id": "msg_1",
            "text": "你好，我是 ChatGPT。"
        })
        .to_string(),
        serde_json::json!({
            "type": "response.content_part.done", "sequence_number": 7,
            "output_index": 1, "content_index": 0, "item_id": "msg_1",
            "part": {"type": "output_text", "text": "你好，我是 ChatGPT。"}
        })
        .to_string(),
        serde_json::json!({
            "type": "response.output_item.done", "sequence_number": 8, "output_index": 1,
            "item": message
        })
        .to_string(),
        serde_json::json!({
            "type": "response.completed", "sequence_number": 9,
            "response": response_resource("completed", serde_json::json!([reasoning, message]), response_id)
        })
        .to_string(),
    ]
}

fn request() -> AiRequest {
    AiRequest::new(
        "gpt-6-astra",
        vec![AiItem {
            role: Role::User,
            content: MessageContent::Text("你好".to_owned().into()),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }],
    )
}

fn astra_sse(id: &str) -> String {
    astra_frames(id)
        .iter()
        .map(|frame| {
            let event: Value = serde_json::from_str(frame).unwrap();
            format!(
                "event: {}\ndata: {frame}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}

fn astra_frames(response_id: &str) -> Vec<String> {
    codex_frames(0, response_id)
        .into_iter()
        .map(|frame| {
            let mut event: Value = serde_json::from_str(&frame).unwrap();
            let kind = event["type"].as_str().unwrap();
            if kind.ends_with(".delta") {
                event.as_object_mut().unwrap().remove("sequence_number");
            } else if kind == "response.output_item.added" && event["item"]["type"] == "reasoning" {
                event["item"]
                    .as_object_mut()
                    .unwrap()
                    .remove("encrypted_content");
            } else if let Some(response) = event.get_mut("response") {
                response["model"] = ASTRA.into();
            }
            event.to_string()
        })
        .collect()
}

async fn load_codex() -> (VendorRuntime, LoadedPlugin) {
    let path = codex_artifact();
    let bytes = std::fs::read(&path).unwrap_or_else(|error| {
        panic!(
            "cannot read {} ({error}); run task build:vendors:all",
            path.display()
        )
    });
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
    let runtime = VendorRuntime::with_cache(&dir)
        .or_else(|_| {
            VendorRuntime::with_cache(std::env::temp_dir().join("stravia-test-wasmtime-images"))
        })
        .unwrap_or_else(|_| VendorRuntime::new().expect("runtime"));
    let plugin = runtime.load(&bytes).await.expect("Codex component loads");
    (runtime, plugin)
}

async fn execute_once(
    runtime: &VendorRuntime,
    plugin: &LoadedPlugin,
    provider: ProviderSnapshot,
    request: AiRequest,
    frames: Vec<String>,
    recorded: &Arc<Recording>,
) -> Result<OperationOutput, RuntimeError> {
    execute_scripted(
        runtime,
        plugin,
        provider,
        request,
        [Connect::Frames(frames)],
        recorded,
    )
    .await
}

async fn execute_scripted(
    runtime: &VendorRuntime,
    plugin: &LoadedPlugin,
    provider: ProviderSnapshot,
    request: AiRequest,
    connects: impl IntoIterator<Item = Connect>,
    recorded: &Arc<Recording>,
) -> Result<OperationOutput, RuntimeError> {
    execute_mock_operation(
        runtime,
        plugin,
        OperationInput::Infer { provider, request },
        connects,
        recorded,
    )
    .await
}

async fn execute_mock_operation(
    runtime: &VendorRuntime,
    plugin: &LoadedPlugin,
    input: OperationInput,
    connects: impl IntoIterator<Item = Connect>,
    recorded: &Arc<Recording>,
) -> Result<OperationOutput, RuntimeError> {
    let services = Arc::new(MockServices {
        connects: Mutex::new(connects.into_iter().collect()),
        recorded: Arc::clone(recorded),
    });
    let scope = OperationScope::new(
        services,
        CancellationToken::new(),
        Deadline::from_now(Duration::from_secs(300)),
        0,
    );
    let channel = input.provider().channel.clone();
    let (operation, input) = input
        .encode_for_host()
        .map_err(|_| RuntimeError::InvalidOutput)?;
    runtime
        .execute(plugin, &channel, operation, input, scope)
        .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn websocket_preserves_flat_input_audio_sources() {
    use serde_json::json;
    use stravia_protocol_codec::codec::open_responses::decoder::ResponsesDecoder;

    let content = json!([
        {"type":"input_text", "text":"audio sample"},
        {"type":"input_audio", "audio_url":"data:audio/wav;base64,UklGRiYAAABXQVZFZm10IBAAAAABAAEAQB8AAEAfAAABAAgAZGF0YQIAAACAgA=="},
        {"type":"input_audio", "file_id":"file-synthetic"}
    ]);
    let request = ResponsesDecoder
        .decode_request(json!({
            "model":ASTRA,
            "input":[{"type":"message", "role":"user", "content":content}]
        }))
        .expect("decode Responses audio input");
    let (runtime, plugin) = load_codex().await;
    let recorded = Arc::new(Recording::default());
    let mut provider = codex_provider();
    provider.model = Some(ASTRA.into());
    provider.model_metadata = Some(stravia_vendor_sdk::ModelMetadata {
        extensions: BTreeMap::from([
            ("use_responses_lite".into(), json!(true)),
            ("input_modalities".into(), json!(["text", "image", "audio"])),
        ]),
        ..Default::default()
    });
    set_history_boundaries(&mut provider, "audio-first", &[("audio-first", 0)]);
    execute_once(
        &runtime,
        &plugin,
        provider,
        request,
        astra_frames("resp_audio"),
        &recorded,
    )
    .await
    .expect("Codex WebSocket inference");

    let sent = recorded.sent.lock();
    assert_eq!(sent[0]["model"], ASTRA);
    let user = sent[0]["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["role"] == "user")
        .expect("upstream user message");
    assert_eq!(user["content"], content);
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn websocket_ignores_chat_logprobs_without_disabling_reasoning() {
    use stravia_protocol_codec::transform::ProtocolAdapter;
    let (runtime, plugin) = load_codex().await;
    let recorded = Arc::new(Recording::default());
    let inference = stravia_protocol_codec::codec::openai::compatible::chat_completions::OpenAIChatCompletionsV1
        .decode_request(serde_json::json!({
            "model":"logical-model", "messages":[{"role":"user","content":"hello"}],
            "reasoning_effort":"high", "logprobs":true, "top_logprobs":2
        }))
        .unwrap();
    let result = execute_once(
        &runtime,
        &plugin,
        codex_provider(),
        inference,
        codex_frames(0, "resp_without_logprobs"),
        &recorded,
    )
    .await
    .expect("Codex WebSocket inference");
    let OperationOutput::Infer(response) = result else {
        panic!("expected inference");
    };
    assert_eq!(response.output_text(), "你好，我是 ChatGPT。");
    assert_eq!(response.usage.reasoning_tokens, Some(12));
    let sent = recorded.sent.lock();
    assert_eq!(
        sent[0]["include"],
        serde_json::json!(["reasoning.encrypted_content"])
    );
    assert_eq!(sent[0]["reasoning"]["effort"], "high");
    assert!(sent[0].get("top_logprobs").is_none());
}

/// Regression: reasoning signatures of realistic size must complete now that
/// the guest resource budgets (fuel and per-event bytes) are gone — previously
/// `fuel_per_operation = 50_000_000` trapped `OutOfFuel` while decoding a
/// ~256 KiB `encrypted_content` blob, and `max_event_bytes` rejected single
/// canonical events over 2 MiB.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn websocket_fast_mode_overrides_tier_only_when_enabled() {
    let (runtime, plugin) = load_codex().await;
    for (fast_mode, requested_tier, expected_tier) in [
        (None, ServiceTier::Default, "default"),
        (Some(false), ServiceTier::Flex, "flex"),
        (Some(true), ServiceTier::Flex, "priority"),
    ] {
        let mut provider = codex_provider();
        if let Some(enabled) = fast_mode {
            provider.options.insert("fast_mode".into(), enabled.into());
        }
        let mut request = request();
        request.parameters.service_tier = Some(requested_tier);
        let recorded = Arc::new(Recording::default());
        execute_once(
            &runtime,
            &plugin,
            provider,
            request,
            codex_frames(0, "resp_fast_mode"),
            &recorded,
        )
        .await
        .expect("Codex WebSocket inference");
        assert_eq!(recorded.sent.lock()[0]["service_tier"], expected_tier);
        let hint = if expected_tier == "default" {
            "model=gpt-6-astra".to_owned()
        } else {
            format!("model=gpt-6-astra;tier={expected_tier}")
        };
        assert_eq!(
            recorded.connections.lock()[0].headers["x-codex-routing-hint"],
            hint
        );
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn large_reasoning_signature_completes() {
    let (runtime, plugin) = load_codex().await;
    for len in [64 * 1024usize, 256 * 1024, 1024 * 1024, 3 * 1024 * 1024] {
        let recorded = Arc::new(Recording::default());
        let result = execute_once(
            &runtime,
            &plugin,
            codex_provider(),
            request(),
            codex_frames(len, "resp_1"),
            &recorded,
        )
        .await
        .unwrap_or_else(|error| {
            panic!(
                "encrypted_len={len}: {error}; logs={:?}",
                *recorded.logs.lock()
            )
        });
        let OperationOutput::Infer(response) = result else {
            panic!("Codex inference returned a different operation");
        };
        assert_eq!(response.output_text(), "你好，我是 ChatGPT。");
        assert_eq!(
            response
                .protected_reasoning_signatures()
                .flatten()
                .map(str::len)
                .collect::<Vec<_>>(),
            vec![len + "gAAAAA".len()],
            "encrypted_len={len}"
        );
        assert_eq!(*recorded.closed.lock(), vec![Some("resp_1".into())]);
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn affinity_and_account_headers_follow_actual_codex_frames() {
    let (runtime, plugin) = load_codex().await;
    let recorded = Arc::new(Recording::default());
    let mut provider = codex_provider();
    provider
        .operation_metadata
        .insert("transport_affinity".into(), "window-key".into());
    let first_id = "resp_first_complete_id_without_truncation_0123456789";
    let cases = [
        (None, None, None, first_id),
        (
            Some("default"),
            Some(first_id),
            None,
            "resp_second_complete_id_abcdef",
        ),
        (Some("priority"), None, None, "resp_priority"),
        (
            None,
            None,
            Some(("acct-other", "test-token")),
            "resp_account",
        ),
        (None, None, Some(("acct-test", "other-token")), "resp_token"),
    ];
    for (tier, previous_id, credentials, response_id) in cases {
        let mut turn_provider = provider.clone();
        turn_provider.operation_metadata.insert(
            "logical_turn_id".into(),
            uuid::Uuid::now_v7().to_string().into(),
        );
        if let Some((account_id, access_token)) = credentials {
            turn_provider
                .credentials
                .insert("account_id".into(), account_id.into());
            turn_provider
                .credentials
                .insert("access_token".into(), access_token.into());
        }
        let mut turn_request = request();
        turn_request.parameters.metadata = Some(BTreeMap::from([(
            "verification".into(),
            "canonical-final".into(),
        )]));
        turn_request.parameters.cache.key = Some("canonical-final-smoke".into());
        turn_request.parameters.cache.retention = Some(CacheRetention::Extended);
        turn_request.parallel_tool_calls = Some(false);
        turn_request.parameters.service_tier = tier.map(|tier| match tier {
            "priority" => ServiceTier::Priority,
            "flex" => ServiceTier::Flex,
            "auto" => ServiceTier::Auto,
            _ => ServiceTier::Default,
        });
        turn_request.parameters.continuation =
            previous_id.map(|id| Continuation::PreviousResponse(id.into()));
        let result = execute_once(
            &runtime,
            &plugin,
            turn_provider,
            turn_request,
            codex_frames(0, response_id),
            &recorded,
        )
        .await
        .expect("Codex WebSocket inference");
        let OperationOutput::Infer(response) = result else {
            panic!("Codex inference returned a different operation");
        };
        assert_eq!(response.id, response_id);
        assert_eq!(response.output_text(), "你好，我是 ChatGPT。");
    }

    let connections = recorded.connections.lock();
    let sent = recorded.sent.lock();
    let closed = recorded.closed.lock();
    assert_eq!(connections.len(), cases.len());
    assert_eq!(sent.len(), cases.len());
    assert_eq!(closed.len(), cases.len());
    for (index, (_, previous_id, _, response_id)) in cases.iter().enumerate() {
        assert_eq!(connections[index].compression.as_deref(), Some("preferred"));
        assert_eq!(
            connections[index].headers["sec-websocket-extensions"],
            "permessage-deflate; client_max_window_bits"
        );
        assert_eq!(connections[index].continuation_id.as_deref(), *previous_id);
        assert_eq!(connections[index].reuse_max_age_millis, Some(3_300_000));
        assert_eq!(sent[index]["previous_response_id"].as_str(), *previous_id);
        assert_eq!(sent[index]["type"], "response.create");
        assert!(sent[index].get("metadata").is_none());
        assert!(sent[index].get("prompt_cache_retention").is_none());
        assert_eq!(sent[index]["prompt_cache_key"], "canonical-final-smoke");
        assert_eq!(sent[index]["parallel_tool_calls"], false);
        assert_eq!(closed[index].as_deref(), Some(*response_id));
        let thread = &connections[index].headers["thread-id"];
        assert_eq!(uuid::Uuid::parse_str(thread).unwrap().get_version_num(), 7);
        assert_eq!(connections[index].headers["session-id"], *thread);
        assert_eq!(connections[index].headers["x-client-request-id"], *thread);
        assert_eq!(
            connections[index].headers["x-codex-window-id"],
            format!("{thread}:0")
        );
        for (header, metadata) in [
            ("session-id", "session_id"),
            ("thread-id", "thread_id"),
            ("x-codex-window-id", "x-codex-window-id"),
        ] {
            let value = connections[index]
                .headers
                .get(header)
                .expect("identity header");
            assert_eq!(
                sent[index]["client_metadata"][metadata].as_str(),
                Some(value.as_str())
            );
            assert_eq!(connections[0].headers.get(header), Some(value));
        }
    }
    assert!(
        sent[0]["client_metadata"]["turn_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );
    assert_ne!(
        sent[0]["client_metadata"]["turn_id"],
        sent[1]["client_metadata"]["turn_id"]
    );
    for (frame, (tier, _, _, _)) in sent.iter().zip(cases.iter()) {
        assert_eq!(frame.get("service_tier").and_then(Value::as_str), *tier);
    }
    assert_eq!(
        connections[0].headers.get("x-codex-routing-hint"),
        connections[1].headers.get("x-codex-routing-hint")
    );
    assert_eq!(
        connections[0]
            .headers
            .get("x-codex-routing-hint")
            .map(String::as_str),
        Some("model=gpt-6-astra")
    );
    assert_eq!(
        connections[2]
            .headers
            .get("x-codex-routing-hint")
            .map(String::as_str),
        Some("model=gpt-6-astra;tier=priority")
    );
    assert_eq!(
        connections[0]
            .headers
            .get("chatgpt-account-id")
            .map(String::as_str),
        Some("acct-test")
    );
    assert_eq!(
        connections[3]
            .headers
            .get("chatgpt-account-id")
            .map(String::as_str),
        Some("acct-other")
    );
    assert_eq!(
        connections[0].headers.get("authorization"),
        connections[3].headers.get("authorization")
    );
    assert_eq!(
        connections[0].headers.get("chatgpt-account-id"),
        connections[4].headers.get("chatgpt-account-id")
    );
    assert_eq!(
        connections[0]
            .headers
            .get("authorization")
            .map(String::as_str),
        Some("Bearer test-token")
    );
    assert_eq!(
        connections[4]
            .headers
            .get("authorization")
            .map(String::as_str),
        Some("Bearer other-token")
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn handshake_turn_state_is_sticky_only_for_the_same_turn_and_auth_owner() {
    let (runtime, plugin) = load_codex().await;
    let recorded = Arc::new(Recording::default());
    recorded.handshake_headers.lock().push(Field {
        name: "x-codex-turn-state".into(),
        bytes: b"local-routing-token".to_vec(),
    });
    let mut provider = codex_provider();
    provider
        .operation_metadata
        .insert("transport_affinity".into(), "sticky-window".into());
    for (previous, response_id, new_turn, rotate_auth) in [
        (None, "resp_sticky_1", false, false),
        (Some("resp_sticky_1"), "resp_sticky_2", false, false),
        (Some("resp_sticky_2"), "resp_sticky_3", true, false),
        (None, "resp_sticky_4", false, true),
    ] {
        if new_turn {
            provider.operation_metadata.insert(
                "logical_turn_id".into(),
                uuid::Uuid::now_v7().to_string().into(),
            );
        }
        if rotate_auth {
            provider
                .credentials
                .insert("access_token".into(), "other-token".into());
            recorded.handshake_headers.lock().clear();
        }
        let mut request = request();
        request.parameters.continuation =
            previous.map(|id| Continuation::PreviousResponse(id.into()));
        execute_once(
            &runtime,
            &plugin,
            provider.clone(),
            request,
            codex_frames(0, response_id),
            &recorded,
        )
        .await
        .expect("Codex WebSocket inference");
    }
    let frames = recorded.sent.lock();
    assert_eq!(
        frames[0]["client_metadata"]["x-codex-turn-state"],
        "local-routing-token"
    );
    assert_eq!(
        frames[1]["client_metadata"]["x-codex-turn-state"],
        "local-routing-token"
    );
    assert!(
        frames[2]["client_metadata"]
            .get("x-codex-turn-state")
            .is_none()
    );
    assert!(
        frames[3]["client_metadata"]
            .get("x-codex-turn-state")
            .is_none()
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn websocket_metadata_observer_preserves_sequence_and_sticky_state() {
    let (runtime, plugin) = load_codex().await;
    let recorded = Arc::new(Recording::default());
    let mut provider = codex_provider();
    provider
        .operation_metadata
        .insert("transport_affinity".into(), "metadata-window".into());
    let mut first = codex_frames(0, "resp_metadata_1");
    first.insert(1, serde_json::json!({"type":"response.metadata", "sequence_number":1, "headers":{"x-codex-turn-state":"metadata-token"}}).to_string());
    for (sequence, frame) in first.iter_mut().enumerate().skip(2) {
        let mut event: Value = serde_json::from_str(frame).unwrap();
        event["sequence_number"] = sequence.into();
        *frame = event.to_string();
    }
    execute_once(
        &runtime,
        &plugin,
        provider.clone(),
        request(),
        first,
        &recorded,
    )
    .await
    .expect("metadata remains in the normal response sequence");
    let mut next = request();
    next.parameters.continuation = Some(Continuation::PreviousResponse("resp_metadata_1".into()));
    execute_once(
        &runtime,
        &plugin,
        provider,
        next,
        codex_frames(0, "resp_metadata_2"),
        &recorded,
    )
    .await
    .expect("continued turn");
    assert_eq!(
        recorded.sent.lock()[1]["client_metadata"]["x-codex-turn-state"],
        "metadata-token"
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn websocket_metadata_observer_failure_does_not_complete_or_reuse() {
    let (runtime, plugin) = load_codex().await;
    let recorded = Arc::new(Recording::default());
    let mut frames = codex_frames(0, "resp_unreachable");
    frames.insert(1, serde_json::json!({"type":"response.metadata", "headers":{"x-codex-turn-state":"x".repeat(stravia_vendor_sdk::state::MAX_PAYLOAD_BYTES + 1)}}).to_string());
    assert!(
        execute_once(
            &runtime,
            &plugin,
            codex_provider(),
            request(),
            frames,
            &recorded
        )
        .await
        .is_err()
    );
    assert!(!recorded.events.lock().contains(&"completed"));
    assert!(recorded.closed.lock().is_empty());
}

/// Lite frames carry the HTTP-only Lite header
/// and the dispatch time as reserved client_metadata keys; a continuation
/// frame sends only the appended items, never the prompt prefix again.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn mock_oauth_discovery_and_multi_turn_lite_requests_follow_the_official_capture() {
    let (runtime, plugin) = load_codex().await;
    let recorded = Arc::new(Recording::default());
    let mut provider = codex_provider();
    provider.credentials.clear();
    let auth = async |provider: &ProviderSnapshot, step| {
        execute_mock_operation(
            &runtime,
            &plugin,
            OperationInput::Auth {
                provider: provider.clone(),
                request: AuthRequest { step },
            },
            [],
            &recorded,
        )
        .await
    };
    let OperationOutput::Auth(AuthResponse::Authorization { url, .. }) = auth(
        &provider,
        AuthStep::Start {
            redirect_uri: MOCK_REDIRECT.into(),
            state: "contract-test-state".into(),
        },
    )
    .await
    .unwrap() else {
        panic!("expected authorization redirect")
    };
    let url = url::Url::parse(&url).unwrap();
    assert_eq!(url.host_str(), Some("auth.openai.com"));
    let query: BTreeMap<_, _> = url.query_pairs().collect();
    assert_eq!(query["code_challenge_method"], "S256");
    let mut callback = url::Url::parse(&query["redirect_uri"]).unwrap();
    callback
        .query_pairs_mut()
        .append_pair("state", &query["state"])
        .append_pair("code", "contract-test-code");
    *recorded.oauth_challenge.lock() = Some(query["code_challenge"].to_string());
    let OperationOutput::Auth(AuthResponse::Credentials { values, .. }) = auth(
        &provider,
        AuthStep::Exchange {
            callback_url: callback.into(),
        },
    )
    .await
    .unwrap() else {
        panic!("expected exchanged OAuth credentials")
    };
    provider.base_url = values["resource_url"].as_str().unwrap().into();
    provider.credentials = values;

    let OperationOutput::Discover(catalog) = execute_mock_operation(
        &runtime,
        &plugin,
        OperationInput::Discover {
            provider: provider.clone(),
            request: DiscoverRequest::default(),
        },
        [],
        &recorded,
    )
    .await
    .unwrap() else {
        panic!("expected model directory")
    };
    let model = catalog
        .models
        .into_iter()
        .find(|model| model.id == ASTRA)
        .expect("Astra is listed");
    assert_eq!(model.metadata["context_window"], 872000);
    provider.model = Some(model.id);
    provider
        .operation_metadata
        .insert("transport_affinity".into(), "lite-window".into());
    provider.model_metadata = Some(stravia_vendor_sdk::ModelMetadata {
        extensions: model.metadata,
        ..Default::default()
    });
    let mut history = Vec::new();
    let mut previous_id = None;
    let mut full_history_gaps = Vec::new();
    for (boundary, new_input, response_id) in [
        ("lite-first", "first question", "resp_lite_first"),
        ("lite-next", "follow-up question", "resp_lite_next"),
    ] {
        full_history_gaps.push((boundary, history.len()));
        let mut turn_provider = provider.clone();
        set_history_boundaries(&mut turn_provider, boundary, &[(boundary, 0)]);
        turn_provider.operation_metadata.insert(
            "logical_turn_id".into(),
            uuid::Uuid::now_v7().to_string().into(),
        );
        let user = user_item(new_input);
        let mut turn_request = AiRequest::new(ASTRA, vec![user.clone()]);
        history.push(user);
        turn_request.instructions = Some("base instructions".into());
        turn_request.parallel_tool_calls = Some(true);
        turn_request.reasoning.summary = Some(ReasoningSummary::Auto);
        turn_request.parameters.continuation = previous_id.map(Continuation::PreviousResponse);
        let OperationOutput::Infer(reply) = execute_once(
            &runtime,
            &plugin,
            turn_provider,
            turn_request,
            astra_frames(response_id),
            &recorded,
        )
        .await
        .expect("Codex Lite WebSocket inference") else {
            panic!("expected canonical inference output")
        };
        assert_eq!(reply.id, response_id);
        previous_id = Some(reply.id);
        history.extend(reply.items);
    }

    // The host can replay the full canonical history over HTTP after a WS miss.
    // Prior native instructions must be restored once at their recorded gap.
    provider
        .operation_metadata
        .insert("transport_preference".into(), "http-only".into());
    provider.operation_metadata.insert(
        "logical_turn_id".into(),
        uuid::Uuid::now_v7().to_string().into(),
    );
    full_history_gaps.push(("lite-http", history.len()));
    set_history_boundaries(&mut provider, "lite-http", &full_history_gaps);
    history.push(user_item("http follow-up"));
    let mut replay = AiRequest::new(ASTRA, history);
    replay.instructions = Some("base instructions".into());
    replay.parallel_tool_calls = Some(true);
    replay.reasoning.summary = Some(ReasoningSummary::Auto);
    execute_scripted(&runtime, &plugin, provider, replay, [], &recorded)
        .await
        .expect("Codex Lite HTTP history replay");

    let connections = recorded.connections.lock();
    let sent = recorded.sent.lock();
    let sequential = serde_json::json!({"reasoning_summary_delivery":"sequential_cutoff"});
    assert_eq!(
        connections[0].headers["x-codex-turn-metadata"],
        connections[1].headers["x-codex-turn-metadata"]
    );
    assert_ne!(
        sent[0]["client_metadata"]["x-codex-turn-metadata"],
        sent[1]["client_metadata"]["x-codex-turn-metadata"]
    );
    for (connection, frame) in connections.iter().zip(sent.iter()) {
        assert!(
            !connection
                .headers
                .contains_key("x-openai-internal-codex-responses-lite")
        );
        assert_eq!(
            connection.headers["x-codex-beta-features"],
            "remote_compaction_v2"
        );
        assert_eq!(connection.headers["originator"], "codex-tui");
        assert_eq!(connection.headers["chatgpt-account-id"], MOCK_ACCOUNT);
        assert_eq!(
            connection.headers["authorization"],
            format!("Bearer {}", mock_access_token())
        );
        assert_eq!(frame["model"], ASTRA);
        let metadata = &frame["client_metadata"];
        assert_eq!(
            connection.headers["x-codex-installation-id"],
            metadata["x-codex-installation-id"].as_str().unwrap()
        );
        assert!(metadata.get("mcp_attribution").is_none());
        assert!(
            metadata
                .get("ws_request_header_x_openai_internal_codex_responses_lite")
                .is_none()
        );
        assert!(
            metadata["x-codex-ws-stream-request-start-ms"]
                .as_str()
                .unwrap()
                .parse::<u64>()
                .is_ok()
        );
        assert!(frame.get("instructions").is_none());
        assert_eq!(frame["tools"], serde_json::json!([]));
        assert_eq!(frame["parallel_tool_calls"], true);
        assert!(frame["reasoning"].get("context").is_none());
        assert_eq!(frame["reasoning"]["summary"], "auto");
        assert_eq!(frame["stream_options"], sequential);
        assert_eq!(frame["text"]["verbosity"], "low");
        assert!(frame.get("access_programs").is_none());
    }
    let roles = |frame: &serde_json::Value| {
        frame["input"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                item["role"]
                    .as_str()
                    .or_else(|| item["type"].as_str())
                    .unwrap()
                    .to_owned()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(roles(&sent[0]), ["developer", "user"]);
    assert_eq!(
        sent[0]["input"][0]["content"][0]["text"],
        "base instructions"
    );
    assert_eq!(sent[1]["previous_response_id"], "resp_lite_first");
    assert_eq!(roles(&sent[1]), ["user"]);
    assert_eq!(sent[0]["input"][1]["content"][0]["text"], "first question");
    assert_eq!(
        sent[1]["input"][0]["content"][0]["text"],
        "follow-up question"
    );
    let replay = recorded
        .http_replay
        .lock()
        .take()
        .expect("mock received HTTP fallback");
    assert!(replay.get("previous_response_id").is_none());
    assert_eq!(replay["parallel_tool_calls"], true);
    assert_eq!(replay["stream_options"], sequential);
    assert_eq!(
        roles(&replay),
        [
            "developer",
            "user",
            "reasoning",
            "assistant",
            "user",
            "reasoning",
            "assistant",
            "user"
        ]
    );
    for (reasoning, message) in [(2, 3), (5, 6)] {
        assert_eq!(replay["input"][reasoning]["encrypted_content"], "gAAAAA");
        assert_eq!(
            replay["input"][message]["content"][0]["text"],
            "你好，我是 ChatGPT。"
        );
    }
    assert_eq!(
        replay["input"][0]["content"][0]["text"],
        "base instructions"
    );
    assert_eq!(replay["input"][7]["content"][0]["text"], "http follow-up");
    assert_eq!(replay["prompt_cache_key"], sent[0]["prompt_cache_key"]);
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn websocket_installation_header_follows_actual_destination() {
    let (runtime, plugin) = load_codex().await;
    for (base_url, websocket_url, official) in [
        (
            "https://chatgpt.com/backend-api/codex",
            "wss://example.invalid/responses",
            false,
        ),
        (
            "https://example.invalid",
            "wss://chatgpt.com/backend-api/codex/responses",
            true,
        ),
    ] {
        let mut provider = codex_provider();
        provider.base_url = base_url.into();
        provider
            .options
            .insert("websocket_url".into(), websocket_url.into());
        let recorded = Arc::new(Recording {
            handshake_expectation: Some((websocket_url, official)),
            ..Default::default()
        });
        execute_once(
            &runtime,
            &plugin,
            provider,
            request(),
            codex_frames(0, "resp_1"),
            &recorded,
        )
        .await
        .expect("mock completed the handshake and inference");
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn lite_history_preserves_first_records_updates_and_window_reset() {
    let (runtime, plugin) = load_codex().await;
    let recorded = Arc::new(Recording::default());
    let mut provider = codex_provider();
    provider
        .operation_metadata
        .insert("transport_affinity".into(), "history-window".into());
    provider.model_metadata = Some(stravia_vendor_sdk::ModelMetadata {
        extensions: BTreeMap::from([("use_responses_lite".into(), serde_json::json!(true))]),
        ..Default::default()
    });
    set_history_boundaries(&mut provider, "boundary-one", &[("boundary-one", 0)]);
    let mut first = AiRequest::new("gpt-6-astra", vec![user_item("same")]);
    first.instructions = Some("original".into());
    execute_once(
        &runtime,
        &plugin,
        provider.clone(),
        first,
        codex_frames(0, "resp_history_1"),
        &recorded,
    )
    .await
    .unwrap();
    set_history_boundaries(
        &mut provider,
        "boundary-two",
        &[("boundary-one", 0), ("boundary-two", 1)],
    );
    let mut second = AiRequest::new("gpt-6-astra", vec![user_item("same"), user_item("same")]);
    second.instructions = Some("replacement".into());
    execute_once(
        &runtime,
        &plugin,
        provider.clone(),
        second,
        codex_frames(0, "resp_history_2"),
        &recorded,
    )
    .await
    .unwrap();
    set_history_boundaries(
        &mut provider,
        "boundary-three",
        &[
            ("boundary-one", 0),
            ("boundary-two", 1),
            ("boundary-three", 1),
        ],
    );
    let mut third = AiRequest::new("gpt-6-astra", vec![user_item("same"), user_item("same")]);
    third.instructions = Some("another replacement".into());
    execute_once(
        &runtime,
        &plugin,
        provider.clone(),
        third,
        codex_frames(0, "resp_history_2b"),
        &recorded,
    )
    .await
    .unwrap();
    provider.operation_metadata.insert(
        "context_window_id".into(),
        serde_json::json!("00000000-0000-7000-8000-000000000005"),
    );
    provider
        .operation_metadata
        .insert("context_window_index".into(), serde_json::json!(1));
    set_history_boundaries(&mut provider, "boundary-reset", &[("boundary-reset", 0)]);
    let mut reset = AiRequest::new("gpt-6-astra", vec![user_item("two")]);
    reset.instructions = Some("replacement".into());
    execute_once(
        &runtime,
        &plugin,
        provider,
        reset,
        codex_frames(0, "resp_history_3"),
        &recorded,
    )
    .await
    .unwrap();
    let sent = recorded.sent.lock();
    assert_eq!(sent[0]["input"][0]["content"][0]["text"], "original");
    assert_eq!(sent[1]["input"][0]["content"][0]["text"], "replacement");
    assert_eq!(
        sent[2]["input"][0]["content"][0]["text"],
        "another replacement"
    );
    assert_eq!(sent[3]["input"][0]["content"][0]["text"], "replacement");
    for frame in sent.iter() {
        assert!(
            frame["client_metadata"]
                .get("ws_request_header_x_openai_internal_codex_responses_lite")
                .is_none()
        );
        assert_eq!(
            frame["input"][0]["internal_chat_message_metadata_passthrough"]["content_item_kinds"]
                [0],
            "model.base_instructions"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn continuation_rejection_is_classified_only_for_a_requested_unstarted_attempt() {
    let (runtime, plugin) = load_codex().await;
    let rejection = serde_json::json!({
        "type": "error", "status": 400,
        "error": {"type": "invalid_request_error", "message": "Invalid `previous_response_id`."}
    })
    .to_string();
    let created = serde_json::json!({
        "type": "response.created", "sequence_number": 0,
        "response": response_resource("in_progress", serde_json::json!([]), "resp_started")
    })
    .to_string();
    for (previous_id, saw_created, continuation_lost) in [
        (None, false, false),
        (Some("resp_missing"), true, false),
        (Some("resp_missing"), false, true),
    ] {
        let mut turn_request = request();
        turn_request.parameters.continuation =
            previous_id.map(|id| Continuation::PreviousResponse(id.into()));
        let mut frames = Vec::new();
        if saw_created {
            frames.push(created.clone());
        }
        frames.push(rejection.clone());
        let recorded = Arc::new(Recording::default());
        let mut provider = codex_provider();
        provider
            .operation_metadata
            .insert("transport_affinity".into(), "rejection-window".into());
        if previous_id.is_some() {
            execute_once(
                &runtime,
                &plugin,
                provider.clone(),
                request(),
                codex_frames(0, "resp_missing"),
                &recorded,
            )
            .await
            .unwrap();
            recorded.connections.lock().clear();
            recorded.sent.lock().clear();
            recorded.events.lock().clear();
        }
        let result = execute_scripted(
            &runtime,
            &plugin,
            provider,
            turn_request,
            [Connect::Frames(frames)],
            &recorded,
        )
        .await;
        // 插件只发送一次并把精确事实交给宿主，不自行重连或重发。
        assert_eq!(recorded.connections.lock().len(), 1);
        assert_eq!(
            recorded.connections.lock()[0].continuation_id.as_deref(),
            previous_id
        );
        assert_eq!(
            recorded.sent.lock()[0]["previous_response_id"].as_str(),
            previous_id
        );
        if continuation_lost {
            assert!(
                matches!(
                    result,
                    Err(RuntimeError::Plugin {
                        kind: ErrorKind::ContinuationNotFound,
                        upstream_status: Some(400),
                        ..
                    })
                ),
                "unexpected classification for previous_id={previous_id:?}, saw_created={saw_created}: {result:?}"
            );
        } else {
            assert!(
                matches!(
                    result,
                    Err(RuntimeError::Plugin {
                        kind: ErrorKind::Upstream(_),
                        ..
                    })
                ),
                "unexpected classification for previous_id={previous_id:?}, saw_created={saw_created}: {result:?}"
            );
        }
    }
}

fn user_item(text: &str) -> AiItem {
    AiItem {
        role: Role::User,
        content: MessageContent::Text(text.to_owned().into()),
        tool_calls: None,
        tool_call_id: None,
        meta: None,
    }
}

/// Request settings that must reach the single model dispatch unchanged.
fn with_continuation_settings(mut request: AiRequest) -> AiRequest {
    request.parallel_tool_calls = Some(false);
    request.parameters.cache.key = Some("replay-cache-key".into());
    request.parameters.service_tier = Some(ServiceTier::Priority);
    request.parameters.continuation = Some(Continuation::PreviousResponse("resp_missing".into()));
    request
}

fn continuation_rejection() -> String {
    serde_json::json!({
        "type": "error", "status": 400,
        "error": {"type": "invalid_request_error", "message": "Invalid `previous_response_id`."}
    })
    .to_string()
}

/// 线上真实帧：HTTP 状态码与包装响应头在顶层，重置时间在错误体内。
fn usage_limit_rejection() -> Value {
    serde_json::json!({
        "type": "error",
        "status_code": 429,
        "error": {
            "type": "usage_limit_reached",
            "message": "The usage limit has been reached",
            "plan_type": "prolite",
            "resets_at": 1797493573,
            "limit_window_minutes": 10080,
            "resets_in_seconds": 446985
        },
        "headers": {"X-Codex-Primary-Reset-After-Seconds": "446986"}
    })
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn websocket_usage_limit_preserves_usage_before_error() {
    let (runtime, plugin) = load_codex().await;
    let recorded = Arc::new(Recording::default());
    let rejection = usage_limit_rejection();
    let mut created = response_resource("in_progress", serde_json::json!([]), "resp_quota");
    created["usage"] = Value::Null;
    let mut failed = response_resource("failed", serde_json::json!([]), "resp_quota");
    failed["error"] = rejection["error"].clone();
    let result = execute_once(
        &runtime,
        &plugin,
        codex_provider(),
        request(),
        vec![
            serde_json::json!({
                "type": "response.created", "sequence_number": 0, "response": created
            })
            .to_string(),
            serde_json::json!({
                "type": "response.failed", "sequence_number": 1,
                "status_code": 429, "response": failed
            })
            .to_string(),
        ],
        &recorded,
    )
    .await;
    let Err(error) = &result else {
        panic!("{result:?}")
    };
    assert_eq!(
        error.model_error_kind(),
        Some(AiErrorKind::QuotaExceeded),
        "{error:?}"
    );
    assert_eq!(error.upstream_status(), Some(429), "{error:?}");
    assert_eq!(
        error.retry_after(),
        Some(Duration::from_secs(446985)),
        "{error:?}"
    );
    assert_eq!(recorded.connections.lock().len(), 1);
    assert_eq!(recorded.sent.lock().len(), 1);
    let deltas = recorded.deltas.lock();
    let usage = deltas
        .iter()
        .find_map(|delta| match delta {
            AiStreamDelta::Usage(usage) => Some(usage),
            _ => None,
        })
        .expect("ordinary WebSocket inference emits usage from the failed frame");
    assert_eq!(usage.prompt_tokens, 10);
    assert_eq!(usage.completion_tokens, 20);
    assert_eq!(usage.total_tokens, 30);
    // Ordinary inference returns the classified terminal error without exposing its raw body.
    assert!(!deltas.iter().any(|delta| matches!(
        delta,
        AiStreamDelta::StreamError { .. } | AiStreamDelta::Done { .. }
    )));
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn websocket_usage_limit_reports_suspension_facts() {
    let (runtime, plugin) = load_codex().await;
    // inline 触发器让插件保留上游错误体。
    let mut compacting = AiRequest::new("gpt-6-astra", vec![user_item("history")]);
    compacting.items.push(AiItem {
        role: Role::User,
        content: MessageContent::Blocks(vec![
            stravia_runtime_contract::protocol::ir::ContentBlock::CompactionTrigger {},
        ]),
        tool_calls: None,
        tool_call_id: None,
        meta: None,
    });
    let rejection = usage_limit_rejection();
    let expected_body = serde_json::json!({"error": rejection["error"]});
    for (request, preserves_upstream_error) in [(request(), false), (compacting, true)] {
        let recorded = Arc::new(Recording::default());
        let result = execute_once(
            &runtime,
            &plugin,
            codex_provider(),
            request,
            vec![rejection.to_string()],
            &recorded,
        )
        .await;
        // 订阅额度在窗口重置前不会恢复：宿主据此暂停该模型，而不是按普通 429 冷却后重试。
        let Err(error) = &result else {
            panic!("{result:?}")
        };
        assert_eq!(
            error.model_error_kind(),
            Some(AiErrorKind::QuotaExceeded),
            "preserves_upstream_error={preserves_upstream_error}: {error:?}"
        );
        assert_eq!(error.upstream_status(), Some(429), "{error:?}");
        assert_eq!(
            error.retry_after(),
            Some(Duration::from_secs(446985)),
            "preserves_upstream_error={preserves_upstream_error}: {error:?}"
        );
        // 插件只发送一次并把精确事实交给宿主，不自行重连或重发。
        assert_eq!(recorded.connections.lock().len(), 1);
        assert_eq!(recorded.sent.lock().len(), 1);
        // 保留模式下错误体不变，包装响应头不进入客户端错误体。
        let deltas = recorded.deltas.lock();
        let stream_error = deltas.iter().find_map(|delta| match delta {
            AiStreamDelta::StreamError { error } => Some(error),
            _ => None,
        });
        if preserves_upstream_error {
            assert_eq!(
                stream_error.expect("preserved stream error").raw.as_ref(),
                Some(&expected_body)
            );
        } else {
            assert!(stream_error.is_none(), "{deltas:?}");
        }
    }
}

fn input_texts(frame: &serde_json::Value) -> Vec<String> {
    frame["input"]
        .as_array()
        .expect("full-history input array")
        .iter()
        .map(|item| item.to_string())
        .collect()
}

async fn seeded_continuation_provider(
    runtime: &VendorRuntime,
    plugin: &LoadedPlugin,
    recorded: &Arc<Recording>,
) -> ProviderSnapshot {
    let mut provider = codex_provider();
    provider
        .operation_metadata
        .insert("transport_affinity".into(), "replay-window".into());
    // 远端拒绝必须经过已建立的握手快照，不能被本地续接准入提前拦截。
    execute_once(
        runtime,
        plugin,
        provider.clone(),
        request(),
        codex_frames(0, "resp_missing"),
        recorded,
    )
    .await
    .unwrap();
    recorded.connections.lock().clear();
    recorded.sent.lock().clear();
    recorded.events.lock().clear();
    provider
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn missing_handshake_snapshot_never_opens_a_stale_continuation() {
    let (runtime, plugin) = load_codex().await;
    let recorded = Arc::new(Recording::default());
    let result = execute_scripted(
        &runtime,
        &plugin,
        codex_provider(),
        with_continuation_settings(request()),
        [Connect::Miss],
        &recorded,
    )
    .await;
    assert!(matches!(
        result,
        Err(RuntimeError::Plugin {
            kind: ErrorKind::ContinuationUnavailable,
            ..
        })
    ));
    assert!(recorded.connections.lock().is_empty());
    assert!(recorded.sent.lock().is_empty());
    assert!(recorded.events.lock().is_empty());
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn local_socket_miss_reports_continuation_unavailable_before_starting() {
    let (runtime, plugin) = load_codex().await;
    let recorded = Arc::new(Recording::default());
    let mut provider = codex_provider();
    provider
        .operation_metadata
        .insert("transport_affinity".into(), "replay-window".into());
    execute_once(
        &runtime,
        &plugin,
        provider.clone(),
        request(),
        codex_frames(0, "resp_missing"),
        &recorded,
    )
    .await
    .unwrap();
    recorded.connections.lock().clear();
    recorded.sent.lock().clear();
    recorded.events.lock().clear();
    let delta = with_continuation_settings(AiRequest::new("gpt-6-astra", vec![user_item("delta")]));
    let result = execute_scripted(
        &runtime,
        &plugin,
        provider,
        delta,
        [Connect::Miss],
        &recorded,
    )
    .await;
    assert!(
        matches!(
            result,
            Err(RuntimeError::Plugin {
                kind: ErrorKind::ContinuationUnavailable,
                upstream_status: None,
                ..
            })
        ),
        "{result:?}"
    );
    // The local miss sent no frame and never declared the model boundary; Core
    // may now authorize one full-history dispatch on a fresh plugin operation.
    assert!(recorded.events.lock().is_empty());
    assert!(recorded.sent.lock().is_empty());
    let connections = recorded.connections.lock();
    assert_eq!(connections.len(), 1);
    assert_eq!(
        connections[0].continuation_id.as_deref(),
        Some("resp_missing")
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn exact_remote_rejection_propagates_continuation_not_found_without_failed_event() {
    let (runtime, plugin) = load_codex().await;
    let recorded = Arc::new(Recording::default());
    let provider = seeded_continuation_provider(&runtime, &plugin, &recorded).await;
    let full = with_continuation_settings(AiRequest::new(
        "gpt-6-astra",
        vec![user_item("history"), user_item("delta")],
    ));
    let result = execute_scripted(
        &runtime,
        &plugin,
        provider,
        full,
        [Connect::Frames(vec![continuation_rejection()])],
        &recorded,
    )
    .await;
    assert!(
        matches!(
            result,
            Err(RuntimeError::Plugin {
                kind: ErrorKind::ContinuationNotFound,
                upstream_status: Some(400),
                ..
            })
        ),
        "{result:?}"
    );
    // The exact unstarted rejection is a pre-execution fact, not a failed model
    // event; the plugin makes no second connection or frame.
    assert_eq!(*recorded.events.lock(), vec!["started"]);
    assert_eq!(recorded.connections.lock().len(), 1);
    let sent = recorded.sent.lock();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["previous_response_id"], "resp_missing");
    assert_eq!(input_texts(&sent[0]).len(), 2);
    assert_eq!(sent[0]["parallel_tool_calls"], false);
    assert_eq!(sent[0]["prompt_cache_key"], "replay-cache-key");
    assert_eq!(sent[0]["service_tier"], "priority");
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn inline_compaction_keeps_exact_stale_id_error_and_other_errors() {
    let (runtime, plugin) = load_codex().await;
    // An inline trigger makes the plugin preserve upstream errors.
    let compacting = || {
        let mut request = with_continuation_settings(AiRequest::new(
            "gpt-6-astra",
            vec![user_item("history"), user_item("delta")],
        ));
        request.items.push(AiItem {
            role: Role::User,
            content: MessageContent::Blocks(vec![
                stravia_runtime_contract::protocol::ir::ContentBlock::CompactionTrigger {},
            ]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        });
        request
    };

    let recorded = Arc::new(Recording::default());
    let provider = seeded_continuation_provider(&runtime, &plugin, &recorded).await;
    let result = execute_scripted(
        &runtime,
        &plugin,
        provider,
        compacting(),
        [Connect::Frames(vec![continuation_rejection()])],
        &recorded,
    )
    .await;
    assert!(
        matches!(
            result,
            Err(RuntimeError::Plugin {
                kind: ErrorKind::ContinuationNotFound,
                upstream_status: Some(400),
                ..
            })
        ),
        "{result:?}"
    );
    assert_eq!(recorded.connections.lock().len(), 1);
    {
        let sent = recorded.sent.lock();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].get("previous_response_id").is_some());
        assert!(
            input_texts(&sent[0])
                .iter()
                .any(|item| item.contains("compaction_trigger"))
        );
    }

    // Any other upstream rejection is still delivered, never reclassified.
    let other = serde_json::json!({
        "type": "error", "status": 400,
        "error": {"type": "invalid_request_error", "message": "Invalid `input`: unsupported content"}
    })
    .to_string();
    let recorded = Arc::new(Recording::default());
    let provider = seeded_continuation_provider(&runtime, &plugin, &recorded).await;
    let result = execute_scripted(
        &runtime,
        &plugin,
        provider,
        compacting(),
        [Connect::Frames(vec![other])],
        &recorded,
    )
    .await;
    assert!(
        matches!(
            result,
            Err(RuntimeError::Plugin {
                kind: ErrorKind::Upstream(_),
                ..
            })
        ),
        "{result:?}"
    );
    assert_eq!(recorded.connections.lock().len(), 1);
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn http_only_continuation_delta_is_rejected_before_started_or_send() {
    let (runtime, plugin) = load_codex().await;
    let recorded = Arc::new(Recording::default());
    let mut provider = codex_provider();
    provider
        .operation_metadata
        .insert("transport_preference".into(), "http-only".into());
    provider
        .operation_metadata
        .insert("transport_affinity".into(), "http-window".into());
    // The host may have retained full history; the plugin must not silently
    // drop the reference and send the remaining history as a truncated delta.
    let delta = with_continuation_settings(AiRequest::new(
        "gpt-6-astra",
        vec![user_item("history"), user_item("delta")],
    ));
    let result = execute_scripted(
        &runtime,
        &plugin,
        provider,
        delta,
        Vec::<Connect>::new(),
        &recorded,
    )
    .await;
    assert!(
        matches!(
            result,
            Err(RuntimeError::Plugin {
                kind: ErrorKind::ContinuationUnavailable,
                upstream_status: None,
                ..
            })
        ),
        "{result:?}"
    );
    assert!(recorded.events.lock().is_empty());
    assert!(recorded.connections.lock().is_empty());
    assert!(recorded.sent.lock().is_empty());
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn websocket_lineage_tip_survives_shared_cache_eviction() {
    let (runtime, plugin) = load_codex().await;
    let recorded = Arc::new(Recording::default());
    let mut provider = codex_provider();
    provider
        .operation_metadata
        .insert("transport_affinity".into(), "eviction-window".into());
    execute_once(
        &runtime,
        &plugin,
        provider.clone(),
        request(),
        codex_frames(0, "resp_before_eviction"),
        &recorded,
    )
    .await
    .expect("initial response");
    // 模拟共享缓存被容量淘汰；会话 checkpoint 仍由宿主保留。
    recorded.state.lock().remove("volatile:codex-ws-handshakes");
    provider.operation_metadata.insert(
        "logical_turn_id".into(),
        uuid::Uuid::now_v7().to_string().into(),
    );
    let mut next = request();
    next.parameters.continuation = Some(Continuation::PreviousResponse(
        "resp_before_eviction".into(),
    ));
    let response = execute_once(
        &runtime,
        &plugin,
        provider,
        next,
        codex_frames(0, "resp_after_eviction"),
        &recorded,
    )
    .await
    .expect("eviction must not prevent native continuation");
    let OperationOutput::Infer(response) = response else {
        panic!("expected inference response");
    };
    assert_eq!(response.id, "resp_after_eviction");
    let connections = recorded.connections.lock();
    assert_eq!(
        connections[1].continuation_id.as_deref(),
        Some("resp_before_eviction")
    );
    assert_eq!(
        connections[0].headers["x-codex-turn-metadata"],
        connections[1].headers["x-codex-turn-metadata"]
    );
    assert_eq!(
        recorded.sent.lock()[1]["previous_response_id"],
        "resp_before_eviction"
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn websocket_hot_update_keeps_existing_handshake_identity() {
    let (runtime, plugin) = load_codex().await;
    let recorded = Arc::new(Recording::default());
    let mut provider = codex_provider();
    provider
        .operation_metadata
        .insert("transport_affinity".into(), "hot-update-window".into());
    execute_once(
        &runtime,
        &plugin,
        provider.clone(),
        request(),
        codex_frames(0, "resp_before_update"),
        &recorded,
    )
    .await
    .expect("initial response");
    {
        let mut state = recorded.state.lock();
        state.remove("conversation:codex-ws-handshake-tip");
        let cache = state.get_mut("volatile:codex-ws-handshakes").unwrap();
        let mut previous: BTreeMap<String, Value> =
            serde_json::from_slice(cache.snapshot.payload.as_ref().unwrap()).unwrap();
        for value in previous.values_mut() {
            value.as_object_mut().unwrap().remove("last_used_at_ms");
        }
        cache.snapshot.payload = Some(serde_json::to_vec(&previous).unwrap());
    }
    let mut next = request();
    next.parameters.continuation =
        Some(Continuation::PreviousResponse("resp_before_update".into()));
    execute_once(
        &runtime,
        &plugin,
        provider,
        next,
        codex_frames(0, "resp_after_update"),
        &recorded,
    )
    .await
    .expect("hot update must preserve a live connection's original handshake");
    let connections = recorded.connections.lock();
    assert_eq!(
        connections[1].continuation_id.as_deref(),
        Some("resp_before_update")
    );
    assert_eq!(
        connections[0].headers["x-codex-turn-metadata"],
        connections[1].headers["x-codex-turn-metadata"]
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn websocket_full_cache_evicts_cold_entries_without_losing_continuation() {
    let (runtime, plugin) = load_codex().await;
    let recorded = Arc::new(Recording::default());
    let mut provider = codex_provider();
    provider
        .operation_metadata
        .insert("transport_affinity".into(), "full-cache-window".into());
    execute_once(
        &runtime,
        &plugin,
        provider.clone(),
        request(),
        codex_frames(0, "resp_cold"),
        &recorded,
    )
    .await
    .expect("initial response");
    let (pin, cold_key) = {
        let mut state = recorded.state.lock();
        let pin = state["conversation:codex-ws-handshake-tip"]
            .snapshot
            .clone();
        let cached = state.get_mut("volatile:codex-ws-handshakes").unwrap();
        let original: BTreeMap<String, Value> =
            serde_json::from_slice(cached.snapshot.payload.as_ref().unwrap()).unwrap();
        let (cold_key, mut template) = original.into_iter().next().unwrap();
        template["last_used_at_ms"] = 1.into();
        // UUID key 的 JSON 引号、冒号和分隔逗号合计 4 字节。
        let entry_bytes = 36 + 4 + serde_json::to_vec(&template).unwrap().len();
        let count = (stravia_vendor_sdk::state::MAX_PAYLOAD_BYTES - 2) / entry_bytes;
        let mut full = BTreeMap::new();
        for i in 0..count - 1 {
            full.insert(format!("00000000-0000-4000-8000-{i:012}"), template.clone());
        }
        template["last_used_at_ms"] = 0.into();
        full.insert(cold_key.clone(), template);
        let payload = serde_json::to_vec(&full).unwrap();
        assert!(payload.len() <= stravia_vendor_sdk::state::MAX_PAYLOAD_BYTES);
        cached.snapshot.payload = Some(payload);
        (pin, cold_key)
    };
    execute_once(
        &runtime,
        &plugin,
        provider.clone(),
        request(),
        codex_frames(0, "resp_new_window"),
        &recorded,
    )
    .await
    .expect("a full shared cache must not fail a completed response");
    {
        let mut state = recorded.state.lock();
        let cached = state["volatile:codex-ws-handshakes"]
            .snapshot
            .payload
            .as_ref()
            .unwrap();
        assert!(cached.len() <= stravia_vendor_sdk::state::MAX_PAYLOAD_BYTES);
        let remaining: BTreeMap<String, Value> = serde_json::from_slice(cached).unwrap();
        assert!(
            !remaining.contains_key(&cold_key),
            "least recently used entry"
        );
        // 恢复原会话的 checkpoint，而非让其他会话覆盖其 native state。
        state
            .get_mut("conversation:codex-ws-handshake-tip")
            .unwrap()
            .snapshot = pin;
    }
    let mut next = request();
    next.parameters.continuation = Some(Continuation::PreviousResponse("resp_cold".into()));
    execute_once(
        &runtime,
        &plugin,
        provider,
        next,
        codex_frames(0, "resp_cold_resumed"),
        &recorded,
    )
    .await
    .expect("the evicted session still resumes its original socket");
    let connections = recorded.connections.lock();
    assert_eq!(connections[2].continuation_id.as_deref(), Some("resp_cold"));
    assert_eq!(
        connections[0].headers["x-codex-turn-metadata"],
        connections[2].headers["x-codex-turn-metadata"]
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn websocket_continuation_retires_previous_tips_without_renewing_handshake() {
    let (runtime, plugin) = load_codex().await;
    let recorded = Arc::new(Recording::default());
    let mut provider = codex_provider();
    provider
        .operation_metadata
        .insert("transport_affinity".into(), "long-chain-window".into());
    let mut previous = None;
    for i in 0..128 {
        let id = format!("resp_chain_{i}");
        let mut next = request();
        next.parameters.continuation = previous.map(Continuation::PreviousResponse);
        execute_once(
            &runtime,
            &plugin,
            provider.clone(),
            next,
            codex_frames(0, &id),
            &recorded,
        )
        .await
        .expect("long native continuation chain");
        previous = Some(id);
        let state = recorded.state.lock();
        let cache: BTreeMap<String, Value> = serde_json::from_slice(
            state["volatile:codex-ws-handshakes"]
                .snapshot
                .payload
                .as_ref()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(cache.len(), 1, "consumed response tips must not accumulate");
    }
    let connections = recorded.connections.lock();
    assert_eq!(
        connections.last().unwrap().continuation_id.as_deref(),
        Some("resp_chain_126")
    );
    assert!(
        connections
            .iter()
            .all(|connection| connection.headers["x-codex-turn-metadata"]
                == connections[0].headers["x-codex-turn-metadata"])
    );
}
