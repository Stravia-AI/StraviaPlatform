use super::*;
use stravia_admin::GatewayAdminExt;

use stravia_core::db::models::{CreateRoute, CreateTarget, RoutePurpose};

mod claude_context;

const MODEL: &str = "claude-sonnet-4-5";
const ROUTE: &str = "claude-replay-route";

/// 按脚本依次应答的回环上游，并记录每个收到的请求体。
#[derive(Clone, Default)]
struct Upstream {
    script: Arc<Mutex<VecDeque<(u16, Value)>>>,
    bodies: Arc<Mutex<Vec<Value>>>,
    headers: Arc<Mutex<Vec<axum::http::HeaderMap>>>,
}

async fn serve_script(State(upstream): State<Upstream>, request: AxumRequest) -> Response {
    upstream.headers.lock().push(request.headers().clone());
    let bytes = to_bytes(request.into_body(), 4 * 1024 * 1024)
        .await
        .expect("read upstream request");
    let body: Value = serde_json::from_slice(&bytes).expect("upstream request is JSON");
    let stream = body["stream"] == true;
    upstream.bodies.lock().push(body);
    let (status, body) = upstream
        .script
        .lock()
        .pop_front()
        .expect("upstream script exhausted: unexpected extra request");
    if stream && body["stall"] == true {
        return std::future::pending().await;
    }
    if stream && status == 200 {
        let mut start = body.clone();
        start["content"] = json!([]);
        start["stop_reason"] = Value::Null;
        start["stop_sequence"] = Value::Null;
        let mut events = vec![json!({"type":"message_start","message":start})];
        for (index, block) in body["content"].as_array().unwrap().iter().enumerate() {
            let mut initial = block.clone();
            if block["type"] == "text" {
                initial["text"] = json!("");
            }
            if block["type"] == "tool_use" {
                initial["input"] = json!({});
            }
            events
                .push(json!({"type":"content_block_start","index":index,"content_block":initial}));
            if block["type"] == "text" {
                events.push(json!({"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":block["text"]}}));
            } else if block["type"] == "tool_use" {
                events.push(json!({"type":"content_block_delta","index":index,"delta":{"type":"input_json_delta","partial_json":block["input"].to_string()}}));
            }
            events.push(json!({"type":"content_block_stop","index":index}));
        }
        if body["truncate"] == true {
            // 上游在首个内容块后以流内错误中断，不发送正常终止事件。
            events.push(
                json!({"type":"error","error":{"type":"api_error","message":"stream interrupted"}}),
            );
        } else {
            events.push(json!({"type":"message_delta","delta":{"stop_reason":body["stop_reason"],"stop_sequence":null},"usage":{"output_tokens":5}}));
            events.push(json!({"type":"message_stop"}));
        }
        let sse = events
            .into_iter()
            .map(|event| {
                format!(
                    "event: {}\ndata: {event}\n\n",
                    event["type"].as_str().unwrap()
                )
            })
            .collect::<String>();
        return Response::builder()
            .status(status)
            .header("content-type", "text/event-stream")
            .header(
                "request-id",
                format!("req_{}", upstream.bodies.lock().len()),
            )
            .body(Body::from(sse))
            .expect("upstream stream");
    }
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .header(
            "request-id",
            format!("req_{}", upstream.bodies.lock().len()),
        )
        .body(Body::from(body.to_string()))
        .expect("upstream response")
}

fn message(id: &str) -> (u16, Value) {
    (
        200,
        json!({
            "id": id, "type": "message", "role": "assistant", "model": MODEL,
            "content": [{"type": "text", "text": "READY"}],
            "stop_reason": "end_turn", "stop_sequence": null,
            "usage": {"input_tokens": 10, "output_tokens": 5}
        }),
    )
}

fn error(status: u16, code: Option<&str>) -> (u16, Value) {
    let details = code.map_or(Value::Null, |code| json!({"error_code": code}));
    (
        status,
        json!({"type": "error", "error": {
            "type": "invalid_request_error", "message": "scripted failure", "details": details}}),
    )
}

struct Harness {
    gateway: Gateway,
    upstream: Upstream,
    token: String,
    _directory: tempfile::TempDir,
    _server: tokio::task::JoinHandle<()>,
}

impl Harness {
    async fn start() -> anyhow::Result<Self> {
        Self::start_with_hook(None).await
    }

    async fn start_with_hook(
        hook: Option<Arc<dyn stravia_runtime_contract::hook::Hook>>,
    ) -> anyhow::Result<Self> {
        Self::configured(hook, None).await
    }

    async fn configured(
        hook: Option<Arc<dyn stravia_runtime_contract::hook::Hook>>,
        first_token_timeout_ms: Option<i64>,
    ) -> anyhow::Result<Self> {
        let directory = tempfile::tempdir()?;
        sqlite_fixture::seed_database(directory.path()).await?;
        let config = GatewayConfig {
            data_dir: directory.path().to_owned(),
            ..GatewayConfig::default()
        };
        let gateway = if let Some(hook) = hook {
            Gateway::builder(config).hook(hook).build().await?
        } else {
            Gateway::new(config).await?
        };
        install_distributed_vendor_plugin(&gateway, "claude-code").await?;

        let upstream = Upstream::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base_url = format!("http://{}", listener.local_addr()?);
        let router = Router::new()
            .fallback(serve_script)
            .with_state(upstream.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.expect("serve upstream");
        });

        let provider = Self::connect(&gateway, base_url, "Claude replay fixture").await?;
        let token = Self::create_route(&gateway, &provider, first_token_timeout_ms).await?;
        Ok(Self {
            gateway,
            upstream,
            token,
            _directory: directory,
            _server: server,
        })
    }

    async fn connect(
        gateway: &Gateway,
        base_url: String,
        name: &str,
    ) -> anyhow::Result<stravia_core::db::models::Provider> {
        let provider = gateway
            .storage
            .providers()
            .create(CreateProviderRecord {
                name: name.into(),
                vendor: Some("claude-code".into()),
                protocol: "anthropic-messages".into(),
                base_url,
                preset_key: None,
                channel: Some("oauth".into()),
                models_source: None,
                static_models: None,
                api_key: String::new(),
                adapter_credentials: "{}".into(),
                vendor_options: "{}".into(),
                auth_mode: "oauth".into(),
                rpm_limit: None,
                proxy_mode: "none".to_string(),
            })
            .await?;
        gateway
            .storage
            .oauth_credentials()
            .upsert(
                &provider.id,
                UpsertOAuthCredential {
                    driver_key: "claude-code".into(),
                    scheme: "oauth_auth_code_pkce".into(),
                    access_token: "sk-ant-oat01-fixture".into(),
                    meta: Some(
                        json!({
                            "account_uuid": "00000000-0000-4000-8000-0000000000aa",
                            "device_id": "0123456789abcdef".repeat(4),
                        })
                        .to_string(),
                    ),
                    ..UpsertOAuthCredential::default()
                },
            )
            .await?;
        Ok(provider)
    }

    async fn register_model(
        gateway: &Gateway,
        provider: &stravia_core::db::models::Provider,
    ) -> anyhow::Result<()> {
        gateway
            .admin()
            .create_manual_provider_model(
                &provider.id,
                MODEL,
                CreateManualProviderModel {
                    metadata: json!({
                        "id": MODEL, "name": MODEL,
                        "modalities": {"input": ["text", "image"], "output": ["text"]},
                        "limit": {"context": 200000, "output": 8192}
                    }),
                    template_id: None,
                },
            )
            .await?;
        Ok(())
    }

    async fn create_route(
        gateway: &Gateway,
        provider: &stravia_core::db::models::Provider,
        first_token_timeout_ms: Option<i64>,
    ) -> anyhow::Result<String> {
        Self::register_model(gateway, provider).await?;
        let route = gateway
            .admin()
            .create_model(CreateRoute {
                purpose: RoutePurpose::Inference,
                model_id: ROUTE.into(),
                display_name: None,
                balance: None,
                targets: vec![CreateTarget {
                    enabled: true,
                    provider_id: provider.id.clone(),
                    worker_id: None,
                    worker_engine_id: None,
                    model: MODEL.into(),
                    priority: Some(0),
                    first_token_timeout_ms,
                    target_retry_budget: Some(0),
                    target_cooldown_ms: Some(COOLDOWN_MS),
                    max_queue_wait_ms: None,
                    config_mode: None,
                    thinking_level_map: Vec::new(),
                }],
                default_thinking_level: None,
                billing: None,
            })
            .await?;
        let project_id = replay_project(gateway, &route.id).await?;
        replay_token(gateway, &project_id, "Claude replay key").await
    }

    fn script(&self, replies: impl IntoIterator<Item = (u16, Value)>) {
        self.upstream.script.lock().extend(replies);
    }

    /// 同一会话的第 `turn` 轮：历史由客户端完整重放，线程续接由插件决定。
    async fn turn(&self, turn: usize) -> (StatusCode, Value) {
        self.messages(Self::history(turn)).await
    }

    fn history(turn: usize) -> Vec<Value> {
        let mut messages = vec![json!({"role": "user", "content": "Remember the marker."})];
        for index in 1..=turn {
            messages
                .push(json!({"role": "assistant", "content": [{"type": "text", "text": "READY"}]}));
            messages.push(json!({"role": "user", "content": format!("Continue {index}.")}));
        }
        messages
    }

    async fn messages(&self, messages: Vec<Value>) -> (StatusCode, Value) {
        self.send(messages, false).await
    }

    async fn send(&self, messages: Vec<Value>, stream: bool) -> (StatusCode, Value) {
        let mut payload = json!({"model": ROUTE, "max_tokens": 256, "messages": messages});
        if stream {
            payload["stream"] = json!(true);
        }
        let response = create_router(self.gateway.clone())
            .oneshot(
                Request::post("/v1/messages")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {}", self.token))
                    .header("x-api-key", &self.token)
                    .header("anthropic-version", "2023-06-01")
                    .header("x-session-id", "claude-replay-session")
                    .body(Body::from(payload.to_string()))
                    .expect("proxy request"),
            )
            .await
            .expect("proxy response");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .expect("proxy response body");
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({"unparsed": String::from_utf8_lossy(&bytes)}));
        (status, body)
    }

    /// 持久化的 Target attempt 终态，按开始顺序：`(status, error_code)`。
    async fn attempts(&self) -> anyhow::Result<Vec<(String, Option<String>)>> {
        attempt_statuses(&self.gateway).await
    }

    async fn wait_for_probe(&self) -> anyhow::Result<()> {
        tokio::time::timeout(Duration::from_secs(10), async {
            while self.target_state().await? != "half_open" {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await?
    }

    async fn target_state(&self) -> anyhow::Result<String> {
        let statuses = self
            .gateway
            .admin()
            .get_model_target_statuses(ROUTE)
            .await?;
        Ok(serde_json::to_value(&statuses[0])?["state"]
            .as_str()
            .expect("target state")
            .to_owned())
    }
}

fn completed(count: usize) -> Vec<(String, Option<String>)> {
    vec![("completed".to_owned(), None); count]
}

#[tokio::test]
async fn connected_copy_sends_a_distinct_stable_device_id() -> anyhow::Result<()> {
    let harness = Harness::start().await?;
    let admin = harness.gateway.admin();
    let original = admin
        .list_providers()
        .await?
        .into_iter()
        .find(|p| p.name == "Claude replay fixture")
        .unwrap();
    harness.script([
        message("msg_1"),
        message("msg_2"),
        message("msg_3"),
        message("msg_4"),
    ]);
    assert_eq!(harness.turn(0).await.0, StatusCode::OK);
    assert_eq!(harness.turn(1).await.0, StatusCode::OK);
    let copy = Harness::connect(&harness.gateway, original.base_url, "Renamed copy").await?;
    Harness::register_model(&harness.gateway, &copy).await?;
    admin
        .bind_route(stravia_admin::BindRouteInput::Provider {
            route_id: Some(ROUTE.into()),
            purpose: None,
            provider_id: copy.id.clone(),
            model: MODEL.into(),
            priority: None,
            first_token_timeout_ms: None,
            target_retry_budget: None,
            target_cooldown_ms: None,
        })
        .await?;
    admin
        .update_provider(
            &original.id,
            stravia_core::db::models::UpdateProvider {
                is_enabled: Some(false),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(harness.turn(0).await.0, StatusCode::OK);
    assert_eq!(harness.turn(1).await.0, StatusCode::OK);
    let bodies = harness.upstream.bodies.lock();
    let devices = bodies
        .iter()
        .map(|body| {
            let identity: Value =
                serde_json::from_str(body["metadata"]["user_id"].as_str().unwrap()).unwrap();
            identity["device_id"].as_str().unwrap().to_owned()
        })
        .collect::<Vec<_>>();
    assert_eq!(devices.len(), 4);
    assert_ne!(devices[0], devices[2]);
    assert_eq!(devices[0], devices[1]);
    assert_eq!(devices[2], devices[3]);
    Ok(())
}

/// 创建、增量续接后线程失效，宿主在同一 attempt 完整重放含图工具结果。
#[tokio::test]
async fn rejected_thread_is_replayed_inside_one_completed_attempt() -> anyhow::Result<()> {
    use base64::Engine as _;

    let harness = Harness::start().await?;
    harness.script([
        message("msg_1"),
        message("msg_2"),
        error(404, Some("thread_not_found")),
        message("msg_3"),
    ]);

    assert_eq!(harness.turn(0).await.0, StatusCode::OK);
    assert_eq!(harness.turn(1).await.0, StatusCode::OK);
    let source = json!({
        "type": "base64", "media_type": "image/png",
        "data": base64::engine::general_purpose::STANDARD.encode(include_bytes!("../../../../../stravia-core/tests/fixtures/media/transparent.png"))
    });
    let (status, body) = harness.messages(vec![
        json!({"role": "user", "content": "Remember the marker."}),
        json!({"role": "assistant", "content": [{"type": "text", "text": "READY"}]}),
        json!({"role": "user", "content": "Continue 1."}),
        json!({"role": "assistant", "content": [{"type": "text", "text": "READY"}]}),
        json!({"role": "user", "content": "Inspect the screenshot."}),
        json!({"role": "assistant", "content": [{"type": "tool_use", "id": "read_image", "name": "read_image", "input": {}}]}),
        json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "read_image", "content": [
            {"type": "text", "text": "Screenshot"}, {"type": "image", "source": source}
        ]}]}),
    ]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["content"][0]["text"], "READY");

    {
        let sent = harness.upstream.bodies.lock();
        assert_eq!(sent.len(), 4, "one rejected send and exactly one replay");
        assert_eq!(sent[0]["thread"]["type"], "create");
        assert_eq!(sent[0]["messages"].as_array().unwrap().len(), 1);
        assert_eq!(sent[1]["thread"]["type"], "continue");
        assert_eq!(sent[1]["thread"]["previous_message_id"], "msg_1");
        assert_eq!(sent[1]["messages"].as_array().unwrap().len(), 1);
        assert_eq!(sent[2]["thread"]["type"], "continue");
        assert_eq!(sent[2]["thread"]["previous_message_id"], "msg_2");
        assert_eq!(sent[2]["messages"].as_array().unwrap().len(), 3);
        assert!(sent[3].get("thread").is_none());
        assert_eq!(sent[3]["messages"].as_array().unwrap().len(), 7);
        assert_eq!(sent[2]["messages"][1]["content"][0]["type"], "tool_use");
        assert_eq!(sent[3]["messages"][5]["content"][0]["type"], "tool_use");
        assert_eq!(
            sent[2]["messages"][2]["content"][0]["content"][1]["source"],
            source
        );
        assert_eq!(
            sent[3]["messages"][6]["content"][0]["content"][1]["source"],
            source
        );
    }

    // 被消化的线程拒绝不是 attempt：三轮各一条成功，没有失败记录。
    assert_eq!(harness.attempts().await?, completed(3));
    assert_eq!(harness.target_state().await?, "available");
    Ok(())
}

/// 普通请求错误不是线程拒绝，即使请求携带 thread 也不得重放。
#[tokio::test]
async fn ordinary_error_with_thread_is_an_observed_failure() -> anyhow::Result<()> {
    let harness = Harness::start().await?;
    harness.script([message("msg_1"), error(400, None)]);

    assert_eq!(harness.turn(0).await.0, StatusCode::OK);
    let (status, body) = harness.turn(1).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    {
        let sent = harness.upstream.bodies.lock();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[1]["thread"]["type"], "continue");
        assert_eq!(sent[1]["thread"]["previous_message_id"], "msg_1");
    }

    let attempts = harness.attempts().await?;
    assert_eq!(attempts.len(), 2, "{attempts:?}");
    assert_eq!(attempts[0].0, "completed");
    assert_eq!(attempts[1].0, "failed", "{attempts:?}");
    Ok(())
}

/// 明确不支持线程时重放一次，并在同一会话后续请求中保持禁用。
#[tokio::test]
async fn unsupported_thread_is_replayed_and_disabled_for_session() -> anyhow::Result<()> {
    let harness = Harness::start().await?;
    harness.script([
        message("msg_1"),
        error(400, Some("thread_unsupported_request")),
        message("msg_2"),
        message("msg_3"),
    ]);

    assert_eq!(harness.turn(0).await.0, StatusCode::OK);
    let (status, body) = harness.turn(1).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = harness.turn(2).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    {
        let sent = harness.upstream.bodies.lock();
        assert_eq!(sent.len(), 4);
        assert_eq!(sent[0]["thread"]["type"], "create");
        assert_eq!(sent[1]["thread"]["type"], "continue");
        assert_eq!(sent[1]["thread"]["previous_message_id"], "msg_1");
        assert_eq!(sent[1]["messages"].as_array().unwrap().len(), 1);
        assert!(sent[2].get("thread").is_none());
        assert_eq!(sent[2]["messages"].as_array().unwrap().len(), 3);
        assert!(sent[3].get("thread").is_none());
        assert_eq!(sent[3]["messages"].as_array().unwrap().len(), 5);
    }
    assert_eq!(harness.attempts().await?, completed(3));
    assert_eq!(harness.target_state().await?, "available");
    Ok(())
}

/// 重放遇到真实错误时只记录一次失败，不再重放。
#[tokio::test]
async fn error_after_replay_is_an_observed_failure() -> anyhow::Result<()> {
    let harness = Harness::start().await?;
    harness.script([
        message("msg_1"),
        error(404, Some("thread_not_found")),
        error(400, None),
    ]);

    assert_eq!(harness.turn(0).await.0, StatusCode::OK);
    let (status, body) = harness.turn(1).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    {
        let sent = harness.upstream.bodies.lock();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[1]["thread"]["type"], "continue");
        assert!(sent[2].get("thread").is_none());
        assert_eq!(sent[2]["messages"].as_array().unwrap().len(), 3);
    }
    let attempts = harness.attempts().await?;
    assert_eq!(attempts.len(), 2, "{attempts:?}");
    assert_eq!(attempts[0].0, "completed");
    assert_eq!(attempts[1].0, "failed", "{attempts:?}");
    Ok(())
}

/// 半开探测在单个 attempt 中续接线程，成功后 Target 回到 Available。
#[tokio::test]
async fn two_rejected_continuations_leave_the_third_on_the_original_thread() -> anyhow::Result<()> {
    let harness = Harness::start().await?;
    harness.script([
        message("msg_1"),
        error(503, None),
        error(503, None),
        message("msg_2"),
    ]);
    assert_eq!(harness.turn(0).await.0, StatusCode::OK);
    for _ in 0..2 {
        assert!(!harness.turn(1).await.0.is_success());
        harness.wait_for_probe().await?;
    }
    assert_eq!(harness.turn(1).await.0, StatusCode::OK);
    let sent = harness.upstream.bodies.lock();
    assert_eq!(sent.len(), 4);
    for request in &sent[1..] {
        assert_eq!(request["thread"]["type"], "continue");
        assert_eq!(request["thread"]["previous_message_id"], "msg_1");
    }
    Ok(())
}

#[tokio::test]
async fn committed_turn_forces_create_on_both_half_open_rewinds() -> anyhow::Result<()> {
    let harness = Harness::start().await?;
    harness.script([
        message("msg_1"),
        message("msg_2"),
        error(503, None),
        error(503, None),
        message("msg_alt"),
    ]);
    assert_eq!(harness.turn(0).await.0, StatusCode::OK);
    assert_eq!(harness.turn(1).await.0, StatusCode::OK);
    assert!(!harness.turn(2).await.0.is_success());
    harness.wait_for_probe().await?;
    let mut rewind = Harness::history(1);
    rewind[2]["content"] = json!("Try another answer.");
    assert!(!harness.messages(rewind.clone()).await.0.is_success());
    harness.wait_for_probe().await?;
    assert_eq!(harness.messages(rewind).await.0, StatusCode::OK);
    let sent = harness.upstream.bodies.lock();
    assert_eq!(sent.len(), 5);
    assert_eq!(sent[1]["thread"]["type"], "continue");
    assert_eq!(sent[3]["thread"]["type"], "create");
    assert_eq!(sent[4]["thread"]["type"], "create");
    Ok(())
}

#[tokio::test]
async fn sent_timeout_or_truncated_stream_forces_create_on_retry() -> anyhow::Result<()> {
    for fault in ["stall", "truncate"] {
        let harness = Harness::configured(None, Some(3000)).await?;
        let mut broken = message("msg_broken");
        broken.1[fault] = json!(true);
        harness.script([message("msg_1"), broken, message("msg_retry")]);
        assert_eq!(harness.turn(0).await.0, StatusCode::OK);
        let (status, body) = harness.send(Harness::history(1), true).await;
        if fault == "stall" {
            assert!(!status.is_success(), "{body}");
        } else {
            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(
                body["unparsed"].as_str().unwrap().contains("event: error"),
                "{body}"
            );
        }
        if harness.target_state().await? != "available" {
            harness.wait_for_probe().await?;
        }
        assert_eq!(harness.turn(1).await.0, StatusCode::OK);
        let sent = harness.upstream.bodies.lock();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[1]["thread"]["type"], "continue");
        assert_eq!(sent[2]["thread"]["type"], "create", "{fault}");
    }
    Ok(())
}

#[tokio::test]
async fn half_open_probe_sends_one_continuation_attempt() -> anyhow::Result<()> {
    let harness = Harness::start().await?;
    harness.script([message("msg_1"), error(503, None), message("msg_2")]);

    assert_eq!(harness.turn(0).await.0, StatusCode::OK);
    // 重试预算 0：一次上游失败即冷却。
    assert!(!harness.turn(1).await.0.is_success());
    // 慢速 runner 读取状态时可能已经跨过冷却截止时间。
    let state = harness.target_state().await?;
    assert!(
        matches!(state.as_str(), "cooling_down" | "half_open"),
        "{state}"
    );
    tokio::time::sleep(Duration::from_millis(COOLDOWN_MS as u64 + 150)).await;
    assert_eq!(harness.target_state().await?, "half_open");

    let (status, body) = harness.turn(1).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    {
        let sent = harness.upstream.bodies.lock();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[2]["thread"]["type"], "continue");
        assert_eq!(sent[2]["thread"]["previous_message_id"], "msg_1");
        assert_eq!(sent[2]["messages"].as_array().unwrap().len(), 1);
    }

    // 仅冷却前的 503 是失败；探测 attempt 本身是一条成功，并关闭了熔断。
    let attempts = harness.attempts().await?;
    assert_eq!(attempts.len(), 3, "{attempts:?}");
    assert_eq!(attempts[0].0, "completed");
    assert_eq!(attempts[1].0, "failed");
    assert_eq!(attempts[2], ("completed".to_owned(), None));
    assert_eq!(harness.target_state().await?, "available");
    Ok(())
}
