use super::*;
use crate::{
    hook::DynamicPlatformToolLoader,
    tool_composition::{ChildProgress, ChildToolCall, ChildToolResult, current},
};
use serde_json::{Value, json};
use stravia_runtime_contract::{
    Principal,
    hook::{PlatformTool, PlatformToolError, PlatformToolOutput, ToolExecutionContext, ToolId},
};

#[derive(Default)]
struct Progress(parking_lot::Mutex<Vec<Vec<(String, bool)>>>);

#[async_trait]
impl ChildProgress for Progress {
    async fn complete(&self, results: &[ChildToolResult]) -> Result<(), PlatformToolError> {
        self.0
            .lock()
            .push(results.iter().map(|r| (r.id.clone(), r.is_error)).collect());
        Ok(())
    }
}

#[derive(Clone)]
struct Compose {
    count: usize,
    executions: Arc<AtomicUsize>,
    progress: Arc<Progress>,
}

#[async_trait]
impl DynamicPlatformToolLoader for Compose {
    fn composite_name(&self) -> Option<&str> {
        Some("compose")
    }
    async fn load(&self, _: &Principal, _: &str) -> Vec<Arc<dyn PlatformTool>> {
        vec![Arc::new(self.clone())]
    }
}

#[async_trait]
impl PlatformTool for Compose {
    fn id(&self) -> ToolId {
        ToolId::new("compose")
    }
    fn external_name(&self) -> &str {
        "compose"
    }
    fn preserve_external_name(&self) -> bool {
        true
    }
    fn is_composite(&self) -> bool {
        true
    }
    fn composed_only(&self, child: &ToolId) -> bool {
        child.as_str() == "ordered-tool"
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{}})
    }
    async fn execute(
        &self,
        input: Value,
        context: ToolExecutionContext,
    ) -> Result<PlatformToolOutput, PlatformToolError> {
        self.executions.fetch_add(1, Ordering::SeqCst);
        if input["cancel"] == true {
            crate::tool_composition::cancel_principal(&context.principal);
            context.cancellation.cancelled().await;
            return Err(PlatformToolError::new("cancelled"));
        }
        let host = current().expect("host");
        let tools = host.tools();
        assert_eq!(host.request_id(), context.request_id);
        assert!(!host.admission_id().is_empty() && !host.conversation_id().is_empty());
        assert!(!tools.contains_key("compose"));
        let call = |id: &str, name: &str, identity: &str, index: usize| ChildToolCall {
            id: id.into(),
            name: name.into(),
            identity: identity.into(),
            arguments: json!({"index":index}),
        };
        let denied = host
            .call(vec![
                call("recursive", "compose", "platform:compose", 0),
                call("stale", "stravia__ordered_tool", "platform:other", 0),
            ])
            .await?;
        assert!(denied.iter().all(|result| result.is_error));
        let mut calls = vec![call(
            "read",
            "stravia__ordered_tool",
            &tools["stravia__ordered_tool"],
            7,
        )];
        for index in 0..self.count {
            calls.push(call(
                &index.to_string(),
                "local-two",
                &tools["local-two"],
                index,
            ));
        }
        let results = host.call_observed(calls, self.progress.clone()).await?;
        if input["cancel_after"] == true {
            crate::tool_composition::cancel_principal(&context.principal);
            context.cancellation.cancelled().await;
            return Err(PlatformToolError::new("cancelled"));
        }
        assert_eq!(results[0].value, json!({"index":7}));
        assert_eq!(results.len(), self.count + 1);
        let visible = results
            .iter()
            .skip(1)
            .map(|r| (r.id.clone(), r.is_error, r.value.to_string().len()))
            .collect::<Vec<_>>();
        let mut output = PlatformToolOutput::ok(json!({"parent_summary":visible}));
        if input["direct"] == true {
            output.direct_delivery = Some("final answer".into());
        }
        Ok(output)
    }
}

fn parent() -> Value {
    json!({"id":"chatcmpl-composition","object":"chat.completion","created":1,"model":"provider-model",
        "choices":[{"index":0,"message":{"role":"assistant","content":null,"tool_calls":[{"id":"parent-call","type":"function","function":{"name":"compose","arguments":"{}"}}]},"finish_reason":"tool_calls"}],
        "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}})
}

struct Fixture {
    gateway: Gateway,
    dir: tempfile::TempDir,
    auth: HeaderValue,
    executions: Arc<AtomicUsize>,
    progress: Arc<Progress>,
    writes: Arc<parking_lot::Mutex<Vec<u64>>>,
    requests: Arc<parking_lot::Mutex<Vec<String>>>,
}
impl Fixture {
    async fn new(count: usize) -> Self {
        Self::with_response(count, parent()).await
    }
    async fn with_response(count: usize, initial: Value) -> Self {
        Self::configured(count, initial, Default::default()).await
    }
    async fn configured(
        count: usize,
        initial: Value,
        mut config: crate::config::GatewayConfig,
    ) -> Self {
        let (url, _, requests) = serve_openai_sequence_with_requests(vec![
            initial,
            openai_response("delivered"),
            openai_response("replayed"),
        ])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let executions = Arc::new(AtomicUsize::new(0));
        let progress = Arc::new(Progress::default());
        let writes = Arc::new(parking_lot::Mutex::new(Vec::new()));
        config.data_dir = dir.path().to_path_buf();
        let gateway = Gateway::builder(config)
            .hook(Arc::new(ExposeOrderedToolHook::counting().0))
            .platform_tool(Arc::new(OrderedTool {
                calls: writes.clone(),
            }))
            .dynamic_tool_loader(Arc::new(Compose {
                count,
                executions: executions.clone(),
                progress: progress.clone(),
            }))
            .build()
            .await
            .unwrap();
        configure_route(&gateway, "composition", &[url]).await;
        let auth = authorized_headers(&gateway).await[header::AUTHORIZATION].clone();
        Self {
            gateway,
            dir,
            auth,
            executions,
            progress,
            writes,
            requests,
        }
    }
    async fn post(&self, path: &str, body: &Value) -> (StatusCode, String) {
        let request = Request::post(path)
            .header(header::CONTENT_TYPE, "application/json")
            .header("anthropic-version", "2023-06-01")
            .header(header::AUTHORIZATION, self.auth.clone())
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = crate::proxy::server::create_router(self.gateway.clone())
            .oneshot(request)
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }
    async fn ok(&self, path: &str, body: &Value) -> String {
        let (status, body) = self.post(path, body).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }
    async fn close(self) {
        assert_eq!(self.executions.load(Ordering::SeqCst), 1);
        assert_eq!(*self.writes.lock(), [7]);
        for request in self.requests.lock().iter().skip(1) {
            let model: Value =
                serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
            let messages = model["messages"].to_string();
            assert!(
                !messages.contains("private-child") && !messages.contains("ct_"),
                "{messages}"
            );
            assert_eq!(messages.matches("parent_summary").count(), 1, "{messages}");
        }
        close_test_gateway(self.gateway, self.dir).await;
    }
}

const CHAT: &str = "/v1/chat/completions";
fn initial(protocol: usize, stream: bool) -> (&'static str, Value) {
    let tool = |name: &str| json!({"name":name,"parameters":{"type":"object","properties":{"index":{"type":"integer"}}}});
    let names = ["compose", "local-two"];
    match protocol {
        0 => (
            CHAT,
            json!({"model":"composition","stream":stream,"messages":[{"role":"user","content":"go"}],"tools":names.map(|name|json!({"type":"function","function":tool(name)}))}),
        ),
        1 => (
            "/v1/messages",
            json!({"model":"composition","max_tokens":128,"stream":stream,"messages":[{"role":"user","content":"go"}],"tools":names.map(|name|json!({"name":name,"input_schema":tool(name)["parameters"]}))}),
        ),
        2 => (
            "/v1/responses",
            json!({"model":"composition","stream":stream,"input":[{"role":"user","content":"go"}],"tools":names.map(|name|json!({"type":"function","name":name,"parameters":tool(name)["parameters"]}))}),
        ),
        _ => (
            if stream {
                "/v1beta/models/composition:streamGenerateContent?alt=sse"
            } else {
                "/v1beta/models/composition:generateContent"
            },
            json!({"contents":[{"role":"user","parts":[{"text":"go"}]}],"tools":[{"functionDeclarations":names.map(tool)}]}),
        ),
    }
}
fn ids(body: &str) -> Vec<String> {
    let mut ids = Vec::new();
    for m in regex::Regex::new("ct_[a-zA-Z]+_[a-f0-9]{16}")
        .unwrap()
        .find_iter(body)
    {
        if !ids.iter().any(|id| id == m.as_str()) {
            ids.push(m.as_str().to_owned());
        }
    }
    ids
}
fn append_chat(body: &mut Value, ids: &[String], start: usize) {
    body["messages"].as_array_mut().unwrap().push(json!({"role":"assistant","content":null,"tool_calls": ids.iter().enumerate().map(|(n,id)|json!({"id":id,"type":"function","function":{"name":"local-two","arguments":json!({"index":start+n}).to_string()}})).collect::<Vec<_>>() }));
}
fn receipt(id: &str) -> Value {
    json!({"role":"tool","tool_call_id":id,"content":"private-child"})
}

// oneshot 在同一测试线程嵌套轮询整条协议栈，与 continuation 测试使用相同的调试栈。
fn with_test_stack<F: std::future::Future<Output = ()>>(work: impl FnOnce() -> F + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(work())
        })
        .unwrap()
        .join()
        .unwrap();
}

fn protocol_roundtrip(protocol: usize, stream: bool) {
    with_test_stack(move || roundtrip(protocol, stream));
}

async fn roundtrip(protocol: usize, stream: bool) {
    let fx = Fixture::new(1).await;
    let (path, mut body) = initial(protocol, stream);
    let first = fx.ok(path, &body).await;
    assert!(
        first.contains("local-two") && !first.contains("parent-call"),
        "{first}"
    );
    let ids = ids(&first);
    assert_eq!(ids.len(), 1, "{first}");
    let id = &ids[0];
    match protocol {
        0 => {append_chat(&mut body,&ids,0);body["messages"].as_array_mut().unwrap().push(receipt(id));}
        1 => body["messages"].as_array_mut().unwrap().extend([json!({"role":"assistant","content":[{"type":"tool_use","name":"local-two","id":id,"input":{"index":0}}]}),json!({"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":"private-child","is_error":true}]})]),
        2 => body["input"].as_array_mut().unwrap().extend([json!({"type":"function_call","call_id":id,"name":"local-two","arguments":"{\"index\":0}"}),json!({"type":"function_call_output","call_id":id,"output":"private-child"})]),
        _ => body["contents"].as_array_mut().unwrap().extend([json!({"role":"model","parts":[{"functionCall":{"id":id,"name":"local-two","args":{"index":0}}}]}),json!({"role":"user","parts":[{"functionResponse":{"id":id,"name":"local-two","response":{"error":"private-child"}}}]})]),
    }
    let answer = fx.ok(path, &body).await;
    assert!(answer.contains("delivered"), "{answer}");
    let observed = fx.requests.lock()[1].clone();
    let model: Value = serde_json::from_str(observed.split_once("\r\n\r\n").unwrap().1).unwrap();
    let output = model["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["role"] == "tool")
        .unwrap();
    let summary: Value = serde_json::from_str(output["content"].as_str().unwrap()).unwrap();
    assert_eq!(summary["parent_summary"][0][1], matches!(protocol, 1 | 3));
    assert_eq!(fx.requests.lock().len(), 2);
    match protocol {
        0 | 1 => body["messages"].as_array_mut().unwrap().extend([
            json!({"role":"assistant","content":"delivered"}),
            json!({"role":"user","content":"more"}),
        ]),
        2 => body["input"].as_array_mut().unwrap().extend([
            json!({"role":"assistant","content":"delivered"}),
            json!({"role":"user","content":"more"}),
        ]),
        _ => body["contents"].as_array_mut().unwrap().extend([
            json!({"role":"model","parts":[{"text":"delivered"}]}),
            json!({"role":"user","parts":[{"text":"more"}]}),
        ]),
    }
    let replay = fx.ok(path, &body).await;
    assert!(replay.contains("replayed"), "{replay}");
    fx.close().await;
}

#[test]
fn composition_http_private_child_and_direct_delivery() {
    with_test_stack(|| async {
        for (direct, stream, structured) in [
            (false, false, false),
            (true, false, false),
            (true, true, false),
            (true, false, true),
        ] {
            let mut first = parent();
            first["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"] =
                json!(json!({"direct":direct}).to_string());
            let fx = Fixture::with_response(0, first).await;
            let (path, mut body) = initial(0, stream);
            if structured {
                body["response_format"] = json!({"type":"json_object"});
            }
            let answer = fx.ok(path, &body).await;
            let delivered = direct && !structured;
            assert!(
                answer.contains(if delivered {
                    "final answer"
                } else {
                    "delivered"
                }),
                "{answer}"
            );
            if stream {
                assert!(answer.contains("[DONE]"), "{answer}");
            } else if delivered {
                let reply: Value = serde_json::from_str(&answer).unwrap();
                assert_eq!(reply["choices"][0]["message"]["content"], "final answer");
                assert_eq!(reply["usage"]["total_tokens"], 2);
            }
            {
                let requests = fx.requests.lock();
                assert_eq!(requests.len(), if delivered { 1 } else { 2 });
                for request in requests.iter() {
                    let model: Value =
                        serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
                    let tools = model["tools"].to_string();
                    assert!(tools.contains("compose") && tools.contains("local-two"));
                    assert!(!tools.contains("stravia__ordered_tool"));
                }
            }
            fx.close().await;
        }
    });
}

#[test]
fn composition_http_chat() {
    protocol_roundtrip(0, false);
}
#[test]
fn composition_http_chat_stream() {
    protocol_roundtrip(0, true);
}
#[test]
fn composition_http_messages() {
    protocol_roundtrip(1, false);
}
#[test]
fn composition_http_messages_stream() {
    protocol_roundtrip(1, true);
}
#[test]
fn composition_http_responses() {
    protocol_roundtrip(2, false);
}
#[test]
fn composition_http_responses_stream() {
    protocol_roundtrip(2, true);
}
#[test]
fn composition_http_gemini() {
    protocol_roundtrip(3, false);
}
#[test]
fn composition_http_gemini_stream() {
    protocol_roundtrip(3, true);
}

#[tokio::test]
async fn composition_http_cancel_is_not_a_storage_failure() {
    let mut response = parent();
    response["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"] =
        json!("{\"cancel\":true}");
    let fx = Fixture::with_response(1, response).await;
    let (path, body) = initial(0, false);
    let (status, body) = fx.post(path, &body).await;
    assert_eq!(status.as_u16(), 499, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["error"]["code"],
        "cancelled"
    );
    assert!(fx.writes.lock().is_empty());
    assert_eq!(fx.requests.lock().len(), 1);
    close_test_gateway(fx.gateway, fx.dir).await;
}

#[tokio::test]
async fn composition_http_cancel_in_resumed_request() {
    let mut response = parent();
    response["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"] =
        json!("{\"cancel_after\":true}");
    let fx = Fixture::with_response(1, response).await;
    let (path, mut body) = initial(0, true);
    let batch = ids(&fx.ok(path, &body).await);
    append_chat(&mut body, &batch, 0);
    body["messages"]
        .as_array_mut()
        .unwrap()
        .push(receipt(&batch[0]));
    let (status, body) = fx.post(path, &body).await;
    assert_eq!(status.as_u16(), 499, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["error"]["code"],
        "cancelled"
    );
    assert_eq!(fx.requests.lock().len(), 1);
    fx.close().await;
}

#[tokio::test]
async fn composition_http_atomic_batch() {
    let fx = Fixture::new(2).await;
    let (path, mut body) = initial(0, false);
    let first = fx.ok(path, &body).await;
    let ids = ids(&first);
    assert_eq!(ids.len(), 2, "{first}");
    append_chat(&mut body, &ids, 0);
    body["messages"]
        .as_array_mut()
        .unwrap()
        .push(receipt(&ids[1]));
    assert!(fx.post(path, &body).await.0.is_client_error());
    let mut conflict = body.clone();
    conflict["messages"].as_array_mut().unwrap().extend([
        receipt(&ids[0]),
        json!({"role":"tool","tool_call_id":ids[1],"content":"conflict"}),
    ]);
    assert!(fx.post(path, &conflict).await.0.is_client_error());
    body["messages"]
        .as_array_mut()
        .unwrap()
        .extend([receipt(&ids[0]), receipt(&ids[1])]);
    let (a, b) = tokio::join!(fx.post(path, &body), fx.post(path, &body));
    assert_eq!(
        usize::from(a.0.is_success()) + usize::from(b.0.is_success()),
        1,
        "{a:?} {b:?}"
    );
    assert_eq!(fx.requests.lock().len(), 2);
    fx.close().await;
}

#[tokio::test]
async fn composition_http_serial_batches() {
    let fx = Fixture::new(2).await;
    let (path, mut body) = initial(0, false);
    body["parallel_tool_calls"] = json!(false);
    for index in 0..2 {
        let batch = fx.ok(path, &body).await;
        let ids = ids(&batch);
        assert_eq!(ids.len(), 1, "{batch}");
        let mut expected = vec![vec![("read".to_owned(), false)]];
        if index == 1 {
            expected.push(vec![("0".to_owned(), false)]);
        }
        assert_eq!(*fx.progress.0.lock(), expected);
        append_chat(&mut body, &ids, index);
        body["messages"]
            .as_array_mut()
            .unwrap()
            .push(receipt(&ids[0]));
        assert_eq!(fx.requests.lock().len(), 1);
    }
    assert!(fx.ok(path, &body).await.contains("delivered"));
    fx.close().await;
}

#[tokio::test]
async fn composition_http_two_parents_suspend_before_next_admission() {
    let mut both = parent();
    let calls = both["choices"][0]["message"]["tool_calls"]
        .as_array_mut()
        .unwrap();
    let mut second = calls[0].clone();
    second["id"] = json!("parent-other");
    calls.push(second);
    let fx = Fixture::with_response(1, both).await;
    let (path, mut body) = initial(0, false);
    for expected in 1..=2 {
        let batch = fx.ok(path, &body).await;
        let ids = ids(&batch);
        assert_eq!(ids.len(), 1, "{batch}");
        assert_eq!(fx.executions.load(Ordering::SeqCst), expected);
        append_chat(&mut body, &ids, 0);
        body["messages"]
            .as_array_mut()
            .unwrap()
            .push(receipt(&ids[0]));
    }
    assert!(fx.ok(path, &body).await.contains("delivered"));
    assert_eq!(fx.requests.lock()[1].matches("parent_summary").count(), 2);
    assert_eq!(*fx.writes.lock(), [7, 7]);
    close_test_gateway(fx.gateway, fx.dir).await;
}

#[tokio::test]
async fn composition_http_wrong_key_branch_and_cancel() {
    let mut fx = Fixture::new(1).await;
    let (path, mut body) = initial(0, false);
    let batch = fx.ok(path, &body).await;
    let ids = ids(&batch);
    append_chat(&mut body, &ids, 0);
    body["messages"]
        .as_array_mut()
        .unwrap()
        .push(receipt(&ids[0]));
    let mut branch = body.clone();
    branch["messages"][0]["content"] = json!("other conversation");
    assert!(fx.post(path, &branch).await.0.is_client_error());
    let other = skip_injection::injection_authorization(&fx.gateway).await;
    let key = std::mem::replace(&mut fx.auth, other);
    assert!(fx.post(path, &body).await.0.is_client_error());
    fx.auth = key;
    let owner = fx
        .gateway
        .admin()
        .list_api_keys()
        .await
        .unwrap()
        .into_iter()
        .find(|key| key.name == "inference-run-test-key")
        .unwrap();
    crate::tool_composition::cancel_principal(&Principal::new(owner.id));
    assert!(fx.post(path, &body).await.0.is_client_error());
    assert_eq!(fx.requests.lock().len(), 1);
    fx.close().await;
}

#[tokio::test]
async fn composition_http_serial_revocation() {
    let fx = Fixture::new(2).await;
    let (path, mut body) = initial(0, false);
    body["parallel_tool_calls"] = json!(false);
    let batch = fx.ok(path, &body).await;
    let ids = ids(&batch);
    append_chat(&mut body, &ids, 0);
    body["messages"]
        .as_array_mut()
        .unwrap()
        .push(receipt(&ids[0]));
    body["tools"].as_array_mut().unwrap().pop();
    let answer = fx.ok(path, &body).await;
    assert!(
        answer.contains("delivered") && !answer.contains("local-two"),
        "{answer}"
    );
    assert_eq!(
        *fx.progress.0.lock(),
        vec![
            vec![("read".to_owned(), false)],
            vec![("0".to_owned(), false)],
            vec![("1".to_owned(), true)]
        ]
    );
    fx.close().await;
}

#[tokio::test]
#[ignore = "requires isolated STRAVIA_TEST_POSTGRES_URL and STRAVIA_TEST_REDIS_URL"]
async fn composition_http_postgres_receipt_and_replay() {
    let db = crate::test_support::IsolatedPostgresSchema::connect_latest(
        &std::env::var("STRAVIA_TEST_POSTGRES_URL").unwrap(),
        "composition",
        1,
    )
    .await
    .unwrap();
    let mut config = crate::config::GatewayConfig::default();
    config.storage.backend = crate::config::StorageBackendKind::Postgres;
    config.storage.postgres.url = Some(db.isolated_url().unwrap());
    config.cache.redis_url = Some(std::env::var("STRAVIA_TEST_REDIS_URL").unwrap());
    let fx = Fixture::configured(1, parent(), config).await;
    let (path, mut body) = initial(0, false);
    let first = fx.ok(path, &body).await;
    let ids = ids(&first);
    append_chat(&mut body, &ids, 0);
    body["messages"]
        .as_array_mut()
        .unwrap()
        .push(receipt(&ids[0]));
    assert!(fx.ok(path, &body).await.contains("delivered"));
    body["messages"].as_array_mut().unwrap().extend([
        json!({"role":"assistant","content":"delivered"}),
        json!({"role":"user","content":"more"}),
    ]);
    assert!(fx.ok(path, &body).await.contains("replayed"));
    fx.close().await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn composition_http_restart_rejects_late_results() {
    let mut fx = Fixture::new(1).await;
    let (path, mut body) = initial(0, false);
    let batch = fx.ok(path, &body).await;
    let ids = ids(&batch);
    append_chat(&mut body, &ids, 0);
    body["messages"]
        .as_array_mut()
        .unwrap()
        .push(receipt(&ids[0]));
    shutdown_test_gateway(fx.gateway).await;
    fx.gateway = Gateway::new(crate::config::GatewayConfig {
        data_dir: fx.dir.path().into(),
        ..Default::default()
    })
    .await
    .unwrap();
    assert!(fx.post(path, &body).await.0.is_client_error());
    assert_eq!(fx.requests.lock().len(), 1);
    fx.close().await;
}

#[tokio::test]
async fn composition_http_large_batch() {
    let fx = Fixture::new(257).await;
    let (path, mut body) = initial(0, false);
    let batch = fx.ok(path, &body).await;
    let ids = ids(&batch);
    assert_eq!(ids.len(), 257);
    append_chat(&mut body, &ids, 0);
    body["messages"]
        .as_array_mut()
        .unwrap()
        .extend(ids.iter().rev().map(|id| receipt(id)));
    assert!(fx.ok(path, &body).await.contains("delivered"));
    fx.close().await;
}
