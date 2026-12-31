use super::*;
use crate::host::{HostHttpResponse, HostWebSocket};
use crate::runtime::{
    compilation_cache_tests::base_component, deadline_tests::state,
    profile_admission_tests::snapshot, *,
};
use stravia_protocol_contract::protocol::ir::{AiItem, Role, ToolCall};
use stravia_vendor_sdk::{ModelMetadata, net::Options};

#[tokio::test]
async fn handles_are_store_bound_typed_and_single_use() {
    let request = Arc::new(AiRequest::new("source", vec![AiItem::output_text("hello")]));
    let mut a = state(Deadline::from_now(Duration::from_secs(10)));
    let mut b = state(Deadline::from_now(Duration::from_secs(10)));
    assert!(http::Host::read(&mut a, 0).await.is_err());
    a.handles = Handles::new(request.clone());
    b.handles = Handles::new(request.clone());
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
    b.handles = Handles::new(request.clone());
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
    let prepared = prepare_request(Arc::new(source), "target".into(), Some(2048)).unwrap();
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
struct Capture(Mutex<Option<Request>>);

#[async_trait]
impl HostServices for Capture {
    fn http_start(
        &self,
        request: Request,
        _: Options,
    ) -> Result<Arc<dyn HostHttpResponse>, HostFailure> {
        assert!(self.0.lock().unwrap().replace(request).is_none());
        Err(HostFailure::new(ErrorKind::Trapped, "captured"))
    }
    async fn emit_event(&self, _: RuntimeEvent) -> Result<(), HostFailure> {
        Ok(())
    }
    async fn ws_connect(
        &self,
        _: ConnectRequest,
        _: Options,
    ) -> Result<Arc<dyn HostWebSocket>, HostFailure> {
        panic!("unexpected websocket")
    }
    async fn read_private_state(&self) -> Result<Option<Vec<u8>>, HostFailure> {
        panic!("unexpected state read")
    }
    async fn write_private_state(&self, _: Vec<u8>) -> Result<(), HostFailure> {
        panic!("unexpected state write")
    }
    fn log(&self, _: LogLevel, _: &str) {}
    fn generation_is_current(&self, _: u64) -> bool {
        true
    }
}

#[tokio::test]
#[ignore = "requires built base component and STRAVIA_WASM_PHASE_STATS=1; run in isolation"]
async fn compare_responses_wire_and_phases() {
    let runtime = VendorRuntime::new().unwrap();
    let current = runtime.load(&base_component()).await.unwrap();
    let baseline = match std::env::var_os("R9_HANDLE_BEFORE_WASM") {
        Some(path) => Some(runtime.load(&std::fs::read(path).unwrap()).await.unwrap()),
        None => None,
    };
    let stats = STATS.as_ref().unwrap();
    // 1000 轮 Responses，包含长历史和成对的调用、工具结果。
    let mut items = Vec::new();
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
    let request = Arc::new(request);
    for rewrite in [false, true] {
        let mut provider = snapshot("custom");
        provider.protocol = OPEN_RESPONSES_2026_04_24.to_string();
        provider.model = Some("target".into());
        if rewrite {
            provider.model_metadata = Some(ModelMetadata {
                extensions: BTreeMap::from([(
                    "compat".into(),
                    serde_json::json!({"supportsSamplingParams":false}),
                )]),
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
            let iterations = if baseline.is_some() && !rewrite {
                25
            } else {
                1
            };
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
                let input = if before && baseline.is_none() {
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
                let http = stats.http_start_body_bytes.load(Relaxed) - http0;
                assert_eq!(http, sent.body.len() as u64);
                assert_eq!(input < 2048, !before);
                assert_eq!(encode < 2048, !before && !rewrite);
                if total.len() == 1 {
                    eprintln!(
                        "before={before} rewrite={rewrite} execute_input_bytes={input} hostcall_encode_input_bytes={encode} http_start_body_bytes={http}"
                    );
                    let value: serde_json::Value = serde_json::from_slice(&sent.body).unwrap();
                    assert_eq!(value["model"], "target");
                    assert_eq!(value.get("temperature").is_none(), rewrite);
                }
                if let Some(original) = &expected {
                    assert_eq!(original.method, sent.method);
                    assert_eq!(original.url, sent.url);
                    assert_eq!(original.headers, sent.headers);
                    assert!(original.body == sent.body, "wire body differs");
                } else {
                    expected = Some(sent);
                }
            }
            total.sort_unstable();
            guest.sort_unstable();
            let p95 = (95_usize * iterations).div_ceil(100) - 1;
            eprintln!(
                "before={before} rewrite={rewrite} n={iterations} execute_us_p50/p95={}/{} execute_guest_excl_hostcall_us_p50/p95={}/{}",
                total[iterations / 2],
                total[p95],
                guest[iterations / 2],
                guest[p95]
            );
        }
    }
}
