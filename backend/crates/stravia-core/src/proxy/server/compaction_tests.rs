use std::future::Future;
use std::time::Duration;

use axum::{Json, Router, extract::State, http::StatusCode, response::IntoResponse, routing::post};
use futures::{SinkExt, StreamExt};
use reqwest_websocket::Upgrade as _;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::Gateway;
use crate::config::GatewayConfig;
use crate::db::models::{
    CreateApiKey, CreateProvider, CreateRoute, ProviderCredentialInput, ProviderSourceInput,
};
use crate::interaction_observation::ForestQuery;
use crate::provider_models::CreateManualProviderModel;
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24;

struct ProviderRequest {
    body: Value,
    respond: oneshot::Sender<Value>,
}

async fn responses(
    State(requests): State<mpsc::Sender<ProviderRequest>>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let (respond, response) = oneshot::channel();
    requests
        .send(ProviderRequest { body, respond })
        .await
        .unwrap();
    let response = response.await.expect("test supplies Provider response");
    if response.get("error").is_some_and(Value::is_object) {
        return (axum::http::StatusCode::SERVICE_UNAVAILABLE, Json(response)).into_response();
    }
    let mut created = response.clone();
    created["status"] = json!("in_progress");
    created["output"] = json!([]);
    created["completed_at"] = Value::Null;
    created["usage"] = Value::Null;
    let mut frames = format!(
        "event: response.created\ndata: {}\n\n",
        json!({"type":"response.created","response":created})
    );
    for (index, item) in response["output"].as_array().unwrap().iter().enumerate() {
        frames.push_str(&format!(
            "event: response.output_item.added\ndata: {}\n\n",
            json!({"type":"response.output_item.added","output_index":index,"item":item})
        ));
        frames.push_str(&format!(
            "event: response.output_item.done\ndata: {}\n\n",
            json!({"type":"response.output_item.done","output_index":index,"item":item})
        ));
    }
    frames.push_str(&format!(
        "event: response.completed\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"type":"response.completed","response":response})
    ));
    ([("content-type", "text/event-stream")], frames).into_response()
}

fn completed(id: &str, output: Value) -> Value {
    stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot(
        id,
        "upstream-model",
        "completed",
        output.as_array().unwrap().clone(),
        Value::Null,
        Value::Null,
        json!({"input_tokens":32,"output_tokens":4,"total_tokens":36,"input_tokens_details":{"cached_tokens":0},"output_tokens_details":{"reasoning_tokens":0}}),
    )
}

// The test owns both ends of this channel: the Provider cannot send native state
// until the HTTP client has actually observed the preceding public text.
struct PublicationRequest {
    body: Value,
    frames: mpsc::Sender<Result<axum::body::Bytes, std::io::Error>>,
}

async fn publication_responses(
    State(requests): State<mpsc::Sender<PublicationRequest>>,
    Json(body): Json<Value>,
) -> impl axum::response::IntoResponse {
    let (frames, receiver) = mpsc::channel(8);
    requests
        .send(PublicationRequest { body, frames })
        .await
        .unwrap();
    let stream = futures::stream::unfold(receiver, |mut receiver| async {
        receiver.recv().await.map(|frame| (frame, receiver))
    });
    (
        [("content-type", "text/event-stream")],
        axum::body::Body::from_stream(stream),
    )
}

fn v2_compaction_events(id: &str, state: &Value) -> String {
    let mut resource = completed(id, json!([]));
    resource["status"] = "in_progress".into();
    resource["completed_at"] = Value::Null;
    resource["usage"] = Value::Null;
    let created = json!({
        "type": "response.created",
        "response": resource
    });
    let mut stream = format!("event: response.created\ndata: {created}\n\n");
    for event in [
        json!({"type":"response.output_item.added","output_index":0,"item":{"type":"compaction","id":state["id"]}}),
        json!({"type":"response.output_item.done","output_index":0,"item":state}),
        json!({"type":"response.completed","response":completed(id, json!([state]))}),
    ] {
        stream.push_str(&format!(
            "event: {}\ndata: {event}\n\n",
            event["type"].as_str().unwrap()
        ));
    }
    stream
}

async fn v2_compaction_responses(
    State(requests): State<mpsc::Sender<ProviderRequest>>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let is_standalone = body["input"]
        .as_array()
        .and_then(|items| items.last())
        .is_some_and(|item| item["type"] == "compaction_trigger");
    if !is_standalone {
        return responses(State(requests), Json(body)).await;
    }
    let (respond, response) = oneshot::channel();
    requests
        .send(ProviderRequest { body, respond })
        .await
        .unwrap();
    let response = response
        .await
        .expect("test supplies V2 compaction response");
    (
        [("content-type", "text/event-stream")],
        response.as_str().unwrap_or_default().to_owned(),
    )
        .into_response()
}

async fn publication_v2_responses(
    State((inline, compact)): State<(
        mpsc::Sender<PublicationRequest>,
        mpsc::Sender<ProviderRequest>,
    )>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let is_standalone = body["input"]
        .as_array()
        .and_then(|items| items.last())
        .is_some_and(|item| item["type"] == "compaction_trigger");
    if is_standalone {
        v2_compaction_responses(State(compact), Json(body)).await
    } else {
        publication_responses(State(inline), Json(body))
            .await
            .into_response()
    }
}

fn publication_frame(event: Value) -> Result<axum::body::Bytes, std::io::Error> {
    Ok(format!(
        "event: {}\ndata: {event}\n\n",
        event["type"].as_str().unwrap()
    )
    .into())
}

#[tokio::test]
async fn registry_failure_gates_http_native_publication_and_standalone_compaction() {
    // Gateway initialization performs independent local fixture preparation; keep the
    // scenario watchdog focused on configuration and the actual HTTP exchanges.
    let directory = tempfile::tempdir().unwrap();
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .unwrap();
    let stage = std::cell::Cell::new("provider setup");
    tokio::time::timeout(Duration::from_secs(20), async {
        let (requests, mut received) = mpsc::channel::<PublicationRequest>(1);
        let (compact_requests, mut compact_received) = mpsc::channel::<ProviderRequest>(1);
        let provider_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider_address = provider_listener.local_addr().unwrap();
        let provider_router = Router::new()
            .route("/v1/responses", post(publication_v2_responses).with_state((requests, compact_requests)));
        let provider_server = tokio::spawn(async move {
            axum::serve(provider_listener, provider_router).await.unwrap();
        });
        stage.set("provider and route configuration");
        let admin = gateway.admin();
        let provider = admin.create_provider(CreateProvider {
            name: Some("local publication fault Provider".into()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".into(), channel: "default".into(),
                protocol: Some("open-responses".into()),
                base_url: format!("http://{provider_address}/v1"),
                models_source: None, static_models: None,
            },
            credential: ProviderCredentialInput::ApiKey { value: "local-provider-key".into() },
            vendor_options: Default::default(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        }).await.unwrap();
        admin.create_manual_provider_model(&provider.id, "upstream-model", CreateManualProviderModel {
            metadata: json!({"id":"upstream-model","name":"upstream-model","modalities":{"input":["text"],"output":["text"]}}),
            template_id: None,
        }).await.unwrap();
        admin.create_model(CreateRoute { purpose: crate::db::models::RoutePurpose::Inference, model_id: "native-publication".into(), display_name: None, balance: None,
        targets: vec![crate::db::models::CreateTarget {
                        provider_id: provider.id,
                        worker_id: None,
                        worker_engine_id: None,
                        model: "upstream-model".into(),
                        enabled: true,
                        priority: None,
                        first_token_timeout_ms: None,
                        target_retry_budget: None,
                        target_cooldown_ms: None,
                        max_queue_wait_ms: None,
                        config_mode: None,
                        thinking_level_map: Vec::new(),
                    }],
            billing: None,
        default_thinking_level: None, }).await.unwrap();
        let key = admin.create_api_key(CreateApiKey { project_id: None, key: None, name: "local publication client".into(), rpm_limit: None, expires_at: None, history_recall_enabled: false, transparent_injection_enabled: false,
        spend_reset_policy: None,
        spend_limit: None,  }).await.unwrap();
        let mut connection = gateway._sqlite_pool.as_ref().unwrap().begin_write().await.unwrap();
        sqlx::query("CREATE TRIGGER deny_native_publication BEFORE INSERT ON native_compactions BEGIN SELECT RAISE(ABORT, 'injected registration failure'); END")
            .execute(&mut *connection).await.unwrap();
        connection.commit().await.unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = super::create_router(gateway.clone());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = reqwest::Client::new();
        let sending = client.post(format!("http://{address}/v1/responses"))
            .bearer_auth(&key.token)
            // 声明可压缩的客户端仍须逐帧收到 SSE；reqwest 此处不会解压，被压缩或缓冲都会让下面的断言失败。
            .header("accept-encoding", "gzip, deflate, br, zstd")
            .json(&json!({"model":"native-publication","stream":true,"input":"publish public text before native state","context_management":[{"type":"compaction","compact_threshold":128}]}));
        stage.set("inline provider request and headers");
        let mut sending = tokio::spawn(async move { sending.send().await });
        let (provider_request, early_response) = tokio::select! {
            request = received.recv() => (request.expect("inline Provider request"), None),
            response = &mut sending => {
                let response = response.unwrap().unwrap();
                assert!(response.status().is_success(), "Gateway rejected the inline request before reaching the Provider: {}", response.status());
                (received.recv().await.expect("inline Provider request"), Some(response))
            }
        };
        assert_eq!(provider_request.body["stream"], true);
        let text = "public text delivered before registration";
        let message = json!({"type":"message","id":"public-message","role":"assistant","status":"completed","content":[{"type":"output_text","text":text,"annotations":[]}]});
        let native = json!({"type":"compaction","id":"undeliverable-native-state","encrypted_content":"never-public-ciphertext"});
        let mut created = completed("publication-failure", json!([]));
        created["status"] = json!("in_progress");
        created["completed_at"] = Value::Null;
        created["usage"] = Value::Null;
        provider_request.frames.send(publication_frame(json!({"type":"response.created","response":created}))).await.unwrap();
        provider_request.frames.send(publication_frame(json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"public-message","role":"assistant","status":"in_progress","content":[]}}))).await.unwrap();
        provider_request.frames.send(publication_frame(json!({"type":"response.content_part.added","output_index":0,"item_id":"public-message","content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}))).await.unwrap();
        provider_request.frames.send(publication_frame(json!({"type":"response.output_text.delta","output_index":0,"item_id":"public-message","content_index":0,"delta":text}))).await.unwrap();
        stage.set("public text delivery");
        let response = match early_response {
            Some(response) => response,
            None => sending.await.unwrap().unwrap(),
        };
        assert!(response.status().is_success());
        let mut bytes = response.bytes_stream();
        let mut wire = String::new();
        while !wire.contains(text) {
            let chunk = bytes.next().await.expect("public text must arrive before Provider releases native state").unwrap();
            wire.push_str(std::str::from_utf8(&chunk).unwrap());
        }
        let native_frames = [
            json!({"type":"response.output_text.done","output_index":0,"item_id":"public-message","content_index":0,"text":text}),
            json!({"type":"response.content_part.done","output_index":0,"item_id":"public-message","content_index":0,"part":message["content"][0]}),
            json!({"type":"response.output_item.done","output_index":0,"item":message}),
            json!({"type":"response.output_item.added","output_index":1,"item":native}),
            json!({"type":"response.output_item.done","output_index":1,"item":native}),
            json!({"type":"response.completed","response":completed("publication-failure", json!([message,native]))}),
        ].into_iter().map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap())).collect::<String>();
        stage.set("inline registration failure delivery");
        provider_request.frames.send(Ok(native_frames.into())).await.unwrap();
        drop(provider_request.frames);
        while let Some(chunk) = bytes.next().await {
            wire.push_str(std::str::from_utf8(&chunk.unwrap()).unwrap());
        }
        assert!(!wire.contains("never-public-ciphertext"), "unregistered resumable state leaked: {wire}");
        let events: Vec<Value> = wire.lines().filter_map(|line| line.strip_prefix("data: "))
            .filter(|data| *data != "[DONE]")
            .map(|data| serde_json::from_str(data).unwrap()).collect();
        assert!(!events.iter().any(|event| event["type"] == "response.completed"), "registration failure cannot complete successfully: {wire}");
        assert!(events.iter().any(|event| event["type"] == "error" || event["type"] == "response.failed"), "client must observe terminal failure: {wire}");

        stage.set("standalone registration failure exchange");
        let sending = client.post(format!("http://{address}/v1/responses"))
            .bearer_auth(&key.token)
            .json(&json!({"model":"native-publication","stream":true,"input":[
                {"role":"user","content":[{"type":"input_text","text":"standalone source window"}]},
                {"type":"compaction_trigger"}
            ]}))
            .send();
        let supply = async {
            let request = compact_received.recv().await.unwrap();
            assert_eq!(request.body["stream"], true);
            assert_eq!(
                request.body["input"].as_array().unwrap().last().unwrap()["type"],
                "compaction_trigger"
            );
            request.respond.send(json!(v2_compaction_events("standalone-failure", &native))).unwrap();
        };
        let response = exchange(sending, supply).await;
        let status = response.status();
        let failure = response.text().await.unwrap();
        assert_eq!(status, reqwest::StatusCode::SERVICE_UNAVAILABLE, "{failure}");
        let failure: Value = serde_json::from_str(&failure).unwrap();
        assert_eq!(failure["error"]["code"], "compaction_storage_failed");
        assert_eq!(failure["error"]["type"], "server_error");
        assert!(!failure.to_string().contains("injected registration failure"));

        // 查询路径不再隐式等待观测 writer；显式屏障代替基于时间的轮询。
        stage.set("failed request observation flush and query");
        admin.observation_flush().await.unwrap();
        let forest = admin.observation_forest(ForestQuery::default()).await.unwrap();
        let interactions: Vec<_> = forest.roots.iter().flat_map(|root| &root.interactions).collect();
        assert_eq!(interactions.len(), 2, "both failed requests remain visible in admin");
        let mut committed_runs = 0;
        let mut failed_runs = 0;
        for interaction in interactions {
            let detail = admin.observation_interaction(&interaction.id, ForestQuery::default()).await.unwrap().unwrap();
            assert!(!detail.runs.is_empty());
            for run in detail.runs {
                assert_eq!(run.status, "failed");
                failed_runs += 1;
                committed_runs += usize::from(run.client_output_committed);
                assert!(run.generation_node_id.is_none(), "failed publication must not commit a Generation");
            }
        }
        assert_eq!(failed_runs, 2);
        assert_eq!(committed_runs, 1, "SSE public text is committed; failed unary output is not");
        // The identical real compact payload succeeds when only the database fault
        // is removed, ruling out Provider schema/routing errors as the failure cause.
        let mut connection = gateway._sqlite_pool.as_ref().unwrap().begin_write().await.unwrap();
        sqlx::query("DROP TRIGGER deny_native_publication")
            .execute(&mut *connection).await.unwrap();
        connection.commit().await.unwrap();
        stage.set("standalone registration success exchange");
        let sending = client.post(format!("http://{address}/v1/responses"))
            .bearer_auth(&key.token)
            .json(&json!({"model":"native-publication","stream":true,"input":[
                {"role":"user","content":[{"type":"input_text","text":"standalone source window"}]},
                {"type":"compaction_trigger"}
            ]}))
            .send();
        let supply = async {
            let request = compact_received.recv().await.unwrap();
            assert_eq!(request.body["stream"], true);
            assert_eq!(
                request.body["input"].as_array().unwrap().last().unwrap()["type"],
                "compaction_trigger"
            );
            request.respond.send(json!(v2_compaction_events("standalone-success", &native))).unwrap();
        };
        let response = exchange(sending, supply).await;
        assert!(response.status().is_success());
        let wire = response.text().await.unwrap();
        assert!(wire.contains("response.output_item.done"));
        assert!(wire.contains("response.completed"));
        assert!(wire.contains("never-public-ciphertext"));
        let pair = stravia_protocol_codec::transform::ProtocolTransform::global()
            .bind(OPEN_RESPONSES_2026_04_24, OPEN_RESPONSES_2026_04_24).unwrap();
        let decoded = pair.decode_request(json!({"model":"native-publication","input":[native]})).unwrap();
        assert!(gateway.compaction.resolve(&Principal::new(key.id), &decoded.items).await.unwrap().is_some());

        stage.set("pre-admission corrupt registry payload");
        let mut connection = gateway._sqlite_pool.as_ref().unwrap().begin_write().await.unwrap();
        sqlx::query("UPDATE native_compactions SET payload = '{}'")
            .execute(&mut *connection).await.unwrap();
        connection.commit().await.unwrap();
        let replay = || client.post(format!("http://{address}/v1/responses"))
            .bearer_auth(&key.token)
            .json(&json!({"model":"native-publication","stream":true,"input":[native]}));
        let response = replay().send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "compaction_conflict");

        stage.set("pre-admission registry lookup failure");
        let mut connection = gateway._sqlite_pool.as_ref().unwrap().begin_write().await.unwrap();
        sqlx::query("ALTER TABLE native_compaction_states RENAME TO unavailable_states")
            .execute(&mut *connection).await.unwrap();
        connection.commit().await.unwrap();
        let response = replay().send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "compaction_storage_failed");
        assert_eq!(body["error"]["type"], "server_error");
        assert_eq!(body["error"]["message"], "compaction_storage_failed");
        server.abort();
        provider_server.abort();
        stage.set("observation shutdown");
        gateway.observation.shutdown().await;
    }).await.unwrap_or_else(|_| panic!("registry publication failure scenario timed out at {}", stage.get()));
}

#[tokio::test]
async fn inbound_responses_websocket_preserves_inline_native_compaction_and_replays_current_window()
{
    let directory = tempfile::tempdir().unwrap();
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .unwrap();
    let stage = std::cell::Cell::new("provider setup");
    tokio::time::timeout(Duration::from_secs(20), async {
        let (requests, mut received) = mpsc::channel::<ProviderRequest>(2);
        let provider_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider_address = provider_listener.local_addr().unwrap();
        let provider_server = tokio::spawn(async move {
            axum::serve(
                provider_listener,
                Router::new().route("/v1/responses", post(responses)).with_state(requests),
            )
            .await
            .unwrap();
        });
        stage.set("provider and route configuration");
        let admin = gateway.admin();
        let provider = admin.create_provider(CreateProvider {
            name: Some("local HTTP Responses provider".into()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".into(),
                channel: "default".into(),
                protocol: Some("open-responses".into()),
                base_url: format!("http://{provider_address}/v1"),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::ApiKey { value: "local-provider-key".into() },
            vendor_options: Default::default(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        }).await.unwrap();
        admin.create_manual_provider_model(&provider.id, "upstream-model", CreateManualProviderModel {
            metadata: json!({"id":"upstream-model","name":"upstream-model","modalities":{"input":["text"],"output":["text"]}}),
            template_id: None,
        }).await.unwrap();
        admin.create_model(CreateRoute { purpose: crate::db::models::RoutePurpose::Inference, model_id: "native-ws".into(),
        display_name: None,
        balance: None,
        targets: vec![crate::db::models::CreateTarget {
                        provider_id: provider.id,
                        worker_id: None,
                        worker_engine_id: None,
                        model: "upstream-model".into(),
                        enabled: true,
                        priority: None,
                        first_token_timeout_ms: None,
                        target_retry_budget: None,
                        target_cooldown_ms: None,
                        max_queue_wait_ms: None,
                        config_mode: None,
                        thinking_level_map: Vec::new(),
                    }],
            billing: None,
        default_thinking_level: None, }).await.unwrap();
        let key = admin.create_api_key(CreateApiKey { project_id: None, key: None,
        name: "local ingress WebSocket".into(), rpm_limit: None, expires_at: None,
        history_recall_enabled: false,
        transparent_injection_enabled: false,
        spend_reset_policy: None,
        spend_limit: None,  }).await.unwrap();
        let principal = Principal::new(key.id.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = super::create_router(gateway.clone());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        stage.set("WebSocket upgrade");
        let mut socket = reqwest::Client::new()
            .get(format!("http://{address}/v1/responses"))
            .bearer_auth(&key.token)
            .upgrade().send().await.unwrap()
            .into_websocket().await.unwrap();
        let removed = json!({"type":"message","role":"user","content":[{"type":"input_text","text":"history deliberately removed after compaction"}]});
        let retained = json!({"type":"message","role":"user","content":[{"type":"input_text","text":"retained current question"}]});
        stage.set("initial inline dispatch");
        socket.send(reqwest_websocket::Message::Text(json!({
            "type":"response.create","model":"native-ws","input":[removed.clone(),retained.clone()],
            "context_management":[{"type":"compaction","compact_threshold":128}]
        }).to_string())).await.unwrap();
        let first = tokio::select! {
            request = received.recv() => request.expect("inline Provider request"),
            event = socket.next() => panic!("Gateway answered before reaching the inline Provider: {event:?}"),
        };
        assert_eq!(first.body["input"], json!([removed, retained.clone()]));
        assert_eq!(first.body["context_management"], json!([{"type":"compaction","compact_threshold":128}]));
        assert_eq!(first.body["stream"], true);
        let native = json!({
            "type":"compaction","id":"native-state-exact",
            "encrypted_content":"opaque+/cipher==",
            "rolling_identity":{"version":7,"cursor":"preserve-me","nested":[1,{"flag":true}]}
        });
        stage.set("initial native state delivery and registration");
        first.respond.send(completed("first-native", json!([native.clone()]))).unwrap();
        let pair = stravia_protocol_codec::transform::ProtocolTransform::global()
            .bind(OPEN_RESPONSES_2026_04_24, OPEN_RESPONSES_2026_04_24).unwrap();
        let mut exposed = false;
        let terminal = loop {
            let message = socket.next().await.expect("Gateway event").unwrap();
            let reqwest_websocket::Message::Text(text) = message else { continue };
            let event: Value = serde_json::from_str(&text).unwrap();
            assert_ne!(event["type"], "error", "{event}");
            if event["type"] == "response.output_item.done" && event["item"]["type"] == "compaction" {
                assert_eq!(event["item"], native);
                let decoded = pair.decode_request(json!({"model":"native-ws","input":[event["item"].clone()]})).unwrap();
                assert!(gateway.compaction.resolve(&principal, &decoded.items).await.unwrap().is_some(),
                    "native state must be replayable as soon as the client can observe it");
                exposed = true;
            }
            if event["type"] == "response.completed" { break event["response"].clone(); }
        };
        assert!(exposed, "native output item must reach the inbound WebSocket");
        assert_eq!(terminal["output"], json!([native.clone()]));
        let followup = json!({"type":"message","role":"user","content":[{"type":"input_text","text":"continue with this complete current window"}]});
        stage.set("native replay dispatch");
        let current_window = json!([retained, terminal["output"][0].clone(), followup]);
        socket.send(reqwest_websocket::Message::Text(json!({
            "type":"response.create","model":"native-ws","input":current_window,
            "context_management":[]
        }).to_string())).await.unwrap();
        let second = loop {
            tokio::select! {
                request = received.recv() => break request.expect("replay provider request"),
                message = socket.next() => {
                    let message = message.expect("replay connection remains open").unwrap();
                    if let reqwest_websocket::Message::Text(text) = message {
                        let event: Value = serde_json::from_str(&text).unwrap();
                        assert_ne!(event["type"], "error", "{event}");
                        assert_ne!(event["type"], "response.failed", "{event}");
                    }
                }
            }
        };
        assert_eq!(second.body["input"], current_window,
            "replay must retain the whole supplied window without restoring removed history");
        assert!(second.body.get("context_management").is_none());
        stage.set("native replay terminal delivery");
        second.respond.send(completed("native-replayed", json!([{
            "type":"message","id":"accepted","role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":"native replay accepted","annotations":[]}]
        }]))).unwrap();
        loop {
            let message = socket.next().await.expect("replay event").unwrap();
            let reqwest_websocket::Message::Text(text) = message else { continue };
            let event: Value = serde_json::from_str(&text).unwrap();
            assert_ne!(event["type"], "error", "{event}");
            if event["type"] == "response.completed" {
                assert_eq!(event["response"]["output"][0]["content"][0]["text"], "native replay accepted");
                break;
            }
        }
        // 查询路径不再隐式等待观测 writer；显式屏障代替基于时间的轮询。
        stage.set("replay observation flush and query");
        admin.observation_flush().await.unwrap();
        let forest = admin.observation_forest(ForestQuery::default()).await.unwrap();
        let replay = forest.roots.iter().flat_map(|root| &root.interactions)
            .find(|interaction| interaction.context_events.iter().any(|event| event.kind == "native_compaction_associated"))
            .expect("admin forest exposes the native replay association");
        let detail = admin.observation_interaction(&replay.id, ForestQuery::default()).await.unwrap().unwrap();
        assert!(detail.runs.iter().flat_map(|run| &run.events)
            .any(|event| event.kind == "native_compaction_associated"));
        stage.set("upstream rejection dispatch");
        socket.send(reqwest_websocket::Message::Text(json!({
            "type":"response.create","model":"native-ws","input":"return the upstream error",
            "context_management":[{"type":"compaction","compact_threshold":128}]
        }).to_string())).await.unwrap();
        let rejected = tokio::select! {
            request = received.recv() => request.expect("client-requested compaction"),
            event = socket.next() => panic!("Gateway answered before reaching the compaction Provider: {event:?}"),
        };
        let upstream_error = json!({
            "type":"provider_capacity_error","code":"compaction_unavailable",
            "message":"Compaction capacity is exhausted.","param":"context_management",
            "details":{"retryable":true}
        });
        stage.set("upstream error delivery");
        rejected.respond.send(json!({"error":upstream_error})).unwrap();
        loop {
            let message = socket.next().await.expect("upstream error event").unwrap();
            let reqwest_websocket::Message::Text(text) = message else { continue };
            let event: Value = serde_json::from_str(&text).unwrap();
            if event["type"] == "error" {
                assert_eq!(event["status"], 503);
                assert_eq!(event["error"], upstream_error);
                break;
            }
            assert_ne!(event["type"], "response.completed", "{event}");
        }
        stage.set("WebSocket close");
        socket.close(reqwest_websocket::CloseCode::Normal, None).await.unwrap();
        server.abort();
        provider_server.abort();
        stage.set("observation shutdown");
        gateway.observation.shutdown().await;
    }).await.unwrap_or_else(|_| panic!("native ingress WebSocket scenario timed out at {}", stage.get()));
}

#[tokio::test]
async fn inbound_responses_websocket_runs_standalone_compaction_without_generation() {
    let directory = tempfile::tempdir().unwrap();
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .unwrap();
    let stage = std::cell::Cell::new("provider and route configuration");
    tokio::time::timeout(Duration::from_secs(20), async {
        let (requests, mut received) = mpsc::channel::<ProviderRequest>(2);
        let harness = Harness::start_with_gateway(
            "open-responses",
            Router::new()
                .route("/v1/responses", post(v2_compaction_responses).with_state(requests)),
            gateway,
            directory,
        )
        .await;
        stage.set("WebSocket upgrade");
        let mut socket = reqwest::Client::new()
            .get(harness.url("/v1/responses"))
            .bearer_auth(&harness.token)
            .upgrade()
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        let history = json!({"type":"message","role":"user","content":[{"type":"input_text","text":"standalone source window"}]});
        let trigger = json!({"type":"compaction_trigger"});
        stage.set("malformed trigger rejections");
        for input in [
            json!([trigger.clone(), history.clone()]),
            json!([trigger.clone(), trigger.clone()]),
        ] {
            socket
                .send(reqwest_websocket::Message::Text(
                    json!({"type":"response.create","model":"cross","input":input}).to_string(),
                ))
                .await
                .unwrap();
            let message = socket.next().await.expect("rejection frame").unwrap();
            let reqwest_websocket::Message::Text(text) = message else {
                panic!("expected a JSON text error frame");
            };
            let event: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(event["type"], "error", "{event}");
            assert_eq!(event["status"], 400, "{event}");
            assert_eq!(event["error"]["code"], "invalid_request", "{event}");
        }
        assert!(
            received.try_recv().is_err(),
            "malformed standalone compaction must not be dispatched to the upstream"
        );

        stage.set("standalone compaction dispatch");
        socket
            .send(reqwest_websocket::Message::Text(
                json!({"type":"response.create","model":"cross","input":[history, trigger]})
                    .to_string(),
            ))
            .await
            .unwrap();
        let compact = tokio::select! {
            request = received.recv() => request.expect("standalone compaction request"),
            event = socket.next() => panic!("Gateway answered before reaching the upstream: {event:?}"),
        };
        assert_eq!(compact.body["stream"], true);
        assert_eq!(
            compact.body["input"].as_array().unwrap().last().unwrap()["type"],
            "compaction_trigger"
        );
        let native = json!({"type":"compaction","id":"ws-standalone-state","encrypted_content":"ws-native-ciphertext"});
        stage.set("standalone compaction delivery");
        compact
            .respond
            .send(json!(v2_compaction_events("ws-standalone", &native)))
            .unwrap();
        let mut compaction_item = None;
        let terminal = loop {
            let message = socket.next().await.expect("compaction event").unwrap();
            let reqwest_websocket::Message::Text(text) = message else {
                continue;
            };
            let event: Value = serde_json::from_str(&text).unwrap();
            assert_ne!(event["type"], "error", "{event}");
            if event["type"] == "response.output_item.done" && event["item"]["type"] == "compaction" {
                compaction_item = Some(event["item"].clone());
            }
            if event["type"] == "response.completed" {
                break event;
            }
        };
        assert_eq!(terminal["response"]["status"], "completed", "{terminal}");
        assert_eq!(
            terminal["response"]["output"].as_array().map(Vec::len),
            Some(1),
            "{terminal}"
        );
        let compaction_item = compaction_item.expect("native compaction item delivered over WebSocket");
        let pair = stravia_protocol_codec::transform::ProtocolTransform::global()
            .bind(OPEN_RESPONSES_2026_04_24, OPEN_RESPONSES_2026_04_24)
            .unwrap();
        let decoded = pair
            .decode_request(json!({"model":"cross","input":[compaction_item]}))
            .unwrap();
        assert!(
            harness
                .gateway
                .compaction
                .resolve(&harness.principal, &decoded.items)
                .await
                .unwrap()
                .is_some(),
            "delivered native state must resolve for later replay"
        );

        assert_eq!(harness.gateway.instance_window_status().await.unwrap().total, 1);

        // The connection stays usable for an ordinary inference after compaction.
        stage.set("ordinary inference dispatch");
        socket
            .send(reqwest_websocket::Message::Text(
                json!({"type":"response.create","model":"cross","input":"ordinary request"})
                    .to_string(),
            ))
            .await
            .unwrap();
        let ordinary = tokio::select! {
            request = received.recv() => request.expect("ordinary inference request"),
            event = socket.next() => panic!("Gateway answered before reaching the upstream: {event:?}"),
        };
        assert!(
            ordinary.body.to_string().contains("ordinary request"),
            "{}",
            ordinary.body
        );
        stage.set("ordinary inference terminal delivery");
        ordinary
            .respond
            .send(completed(
                "ordinary-completed",
                json!([{
                    "type":"message","id":"ordinary-output","role":"assistant","status":"completed",
                    "content":[{"type":"output_text","text":"ordinary response","annotations":[]}]
                }]),
            ))
            .unwrap();
        let terminal = loop {
            let message = socket.next().await.expect("ordinary event").unwrap();
            let reqwest_websocket::Message::Text(text) = message else {
                continue;
            };
            let event: Value = serde_json::from_str(&text).unwrap();
            assert_ne!(event["type"], "error", "{event}");
            if event["type"] == "response.completed" {
                break event;
            }
        };
        assert_eq!(terminal["response"]["status"], "completed", "{terminal}");

        assert_eq!(harness.gateway.instance_window_status().await.unwrap().total, 2);

        // The ordinary request is admitted only after the compaction run's delivery
        // bookkeeping finishes, so its publication receipt is observable here.
        stage.set("publication observation");
        let admin = harness.gateway.admin();
        admin.observation_flush().await.unwrap();
        let forest = admin.observation_forest(ForestQuery::default()).await.unwrap();
        let mut phases = Vec::new();
        for interaction in forest.roots.iter().flat_map(|root| &root.interactions) {
            let detail = admin
                .observation_interaction(&interaction.id, ForestQuery::default())
                .await
                .unwrap()
                .unwrap();
            for run in &detail.runs {
                for event in run.events.iter().filter(|event| event.kind == "compaction_operation") {
                    phases.push(event.payload["phase"].as_str().unwrap_or_default().to_owned());
                }
            }
        }
        assert!(phases.iter().any(|phase| phase == "published"), "{phases:?}");
        assert!(!phases.iter().any(|phase| phase == "delivery_unconfirmed"), "{phases:?}");
        stage.set("WebSocket close");
        socket
            .close(reqwest_websocket::CloseCode::Normal, None)
            .await
            .unwrap();
        stage.set("observation shutdown");
        harness.finish().await;
    })
    .await
    .unwrap_or_else(|_| panic!("WebSocket standalone compaction timed out at {}", stage.get()));
}

// ── Cross-protocol Remote Compaction (ADR-0089) ─────────────────────────────────

/// Drives a client request against the scripted upstream. Streaming success headers
/// can precede upstream dispatch, so keep supplying the upstream in that case.
async fn exchange(
    sending: impl Future<Output = reqwest::Result<reqwest::Response>>,
    supply: impl Future<Output = ()>,
) -> reqwest::Response {
    tokio::pin!(sending);
    tokio::pin!(supply);
    tokio::select! {
        response = &mut sending => {
            let response = response.unwrap();
            assert!(response.status().is_success(), "Gateway rejected the request before reaching the upstream: {}", response.status());
            supply.await;
            response
        }
        () = &mut supply => sending.await.unwrap(),
    }
}

struct Harness {
    provider_address: std::net::SocketAddr,
    gateway: Gateway,
    address: std::net::SocketAddr,
    token: String,
    principal: Principal,
    servers: Vec<tokio::task::JoinHandle<()>>,
    _directory: tempfile::TempDir,
}

impl Harness {
    async fn start_with_gateway(
        protocol: &str,
        upstream: Router,
        gateway: Gateway,
        directory: tempfile::TempDir,
    ) -> Self {
        let provider_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider_address = provider_listener.local_addr().unwrap();
        let provider_server = tokio::spawn(async move {
            axum::serve(provider_listener, upstream).await.unwrap();
        });
        let admin = gateway.admin();
        let provider = admin
            .create_provider(CreateProvider {
                name: Some("local cross-protocol compaction Provider".into()),
                source: ProviderSourceInput::Custom {
                    vendor: "custom".into(),
                    channel: "default".into(),
                    protocol: Some(protocol.into()),
                    base_url: format!("http://{provider_address}/v1"),
                    models_source: None,
                    static_models: None,
                },
                credential: ProviderCredentialInput::ApiKey {
                    value: "local-provider-key".into(),
                },
                vendor_options: Default::default(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            })
            .await
            .unwrap();
        admin
            .create_manual_provider_model(
                &provider.id,
                "upstream-model",
                CreateManualProviderModel {
                    metadata: json!({"id":"upstream-model","name":"upstream-model","modalities":{"input":["text"],"output":["text"]}}),
                    template_id: None,
                },
            )
            .await
            .unwrap();
        admin
            .create_model(CreateRoute {
                purpose: crate::db::models::RoutePurpose::Inference,
                model_id: "cross".into(),
                display_name: None,
                balance: None,
                targets: vec![crate::db::models::CreateTarget {
                    provider_id: provider.id,
                    worker_id: None,
                    worker_engine_id: None,
                    model: "upstream-model".into(),
                    enabled: true,
                    priority: None,
                    first_token_timeout_ms: None,
                    target_retry_budget: None,
                    target_cooldown_ms: None,
                    max_queue_wait_ms: None,
                    config_mode: None,
                    thinking_level_map: Vec::new(),
                }],
                billing: None,
                default_thinking_level: None,
            })
            .await
            .unwrap();
        let key = admin
            .create_api_key(CreateApiKey {
                project_id: None,
                key: None,
                name: "local cross-protocol compaction client".into(),
                rpm_limit: None,
                expires_at: None,
                history_recall_enabled: false,
                transparent_injection_enabled: false,
                spend_reset_policy: None,
                spend_limit: None,
            })
            .await
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = super::create_router(gateway.clone());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            provider_address,
            gateway,
            address,
            token: key.token,
            principal: Principal::new(key.id),
            servers: vec![provider_server, server],
            _directory: directory,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }

    async fn finish(self) {
        for server in &self.servers {
            server.abort();
        }
        self.gateway.observation.shutdown().await;
    }
}

#[tokio::test]
async fn restored_sealed_agent_message_rejected_before_admission() {
    let directory = tempfile::tempdir().unwrap();
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .unwrap();
    let (requests, mut received) = mpsc::channel::<ProviderRequest>(2);
    let harness = Harness::start_with_gateway(
        "open-responses",
        Router::new().route("/v1/responses", post(responses).with_state(requests)),
        gateway,
        directory,
    )
    .await;
    let client = reqwest::Client::new();
    let send = |body: Value| {
        client
            .post(harness.url("/v1/responses"))
            .bearer_auth(&harness.token)
            .json(&body)
            .send()
    };
    let agent = json!({"type":"agent_message","id":"amsg_fixture","author":"a","recipient":"b","content":[{"type":"encrypted_content","encrypted_content":"synthetic-opaque-part"}]});
    let initial = exchange(
        send(json!({"model":"cross","input":"first","store":true})),
        async {
            let request = received.recv().await.unwrap();
            request
                .respond
                .send(completed("resp_first", json!([agent])))
                .unwrap();
        },
    )
    .await;
    let body: Value = initial.json().await.unwrap();
    assert_eq!(body["output"][0]["id"], "amsg_fixture", "{body}");
    let id = body["id"].as_str().unwrap();
    let previous = harness
        .gateway
        .instance_window_status()
        .await
        .unwrap()
        .total;
    for followup in [
        json!({"model":"cross","previous_response_id":id,"input":"next"}),
        json!({"model":"cross","previous_response_id":id,"input":[{"type":"compaction_trigger"}],"stream":true}),
        json!({"model":"cross","previous_response_id":id,"input":[{"type":"item_reference","id":"amsg_fixture"}]}),
    ] {
        let response = tokio::select! {
            response = send(followup) => response.unwrap(),
            _ = received.recv() => panic!("sealed history reached upstream"),
        };
        let status = response.status();
        let body: Value = response.json().await.unwrap();
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["error"]["code"], "sealed_agent_message_unsupported",
            "{body}"
        );
        assert!(!body.to_string().contains("synthetic-opaque-part"));
    }
    assert_eq!(
        harness
            .gateway
            .instance_window_status()
            .await
            .unwrap()
            .total,
        previous
    );
    harness.finish().await;
}

#[tokio::test]
async fn sealed_agent_message_rejected_before_routing() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let directory = tempfile::tempdir().unwrap();
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let upstream_calls = calls.clone();
    let harness = Harness::start_with_gateway(
        "open-responses",
        Router::new().fallback(post(move || {
            upstream_calls.fetch_add(1, Ordering::Relaxed);
            async { StatusCode::BAD_GATEWAY }
        })),
        gateway,
        directory,
    )
    .await;
    let client = reqwest::Client::new();
    let part = json!({"type":"encrypted_content","encrypted_content":"synthetic-opaque-part"});
    let sealed = json!({"type":"agent_message","id":"amsg_fixture","author":"a","recipient":"b","content":[{"type":"input_text","text":"Payload:"}, part]});
    let code = "sealed_agent_message_unsupported";
    // 只建立隔离的 Target，不注入真实凭据，也不允许向回环以外地址请求。
    let routes = harness.gateway.storage.routes().list().await.unwrap();
    let target = crate::db::models::CreateTarget::from_target_config(
        &routes
            .iter()
            .find(|route| route.model_id == "cross")
            .unwrap()
            .targets[0],
    );
    let mut cases = vec![
        ("cross", sealed.clone(), code),
        ("nonexistent-route", sealed.clone(), code),
    ];
    for (model, vendor, channel, protocol) in [
        ("codex", "openai-codex", "codex", "open-responses"),
        ("siwc", "openai-codex", "siwc", "open-responses"),
        ("anthropic", "custom", "default", "anthropic-messages"),
        ("gemini", "custom", "default", "google-gemini"),
        ("bedrock", "amazon-bedrock", "default", "bedrock-converse"),
    ] {
        let provider = harness
            .gateway
            .storage
            .providers()
            .create(crate::db::models::CreateProviderRecord {
                name: model.into(),
                vendor: Some(vendor.into()),
                channel: Some(channel.into()),
                protocol: protocol.into(),
                base_url: format!("http://{}/v1", harness.provider_address),
                preset_key: None,
                models_source: None,
                static_models: None,
                api_key: String::new(),
                adapter_credentials: "{}".into(),
                vendor_options: "{}".into(),
                auth_mode: if vendor == "openai-codex" {
                    "oauth"
                } else {
                    "apikey"
                }
                .into(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            })
            .await
            .unwrap();
        let admin = harness.gateway.admin();
        admin.create_manual_provider_model(&provider.id,&target.model,CreateManualProviderModel {
            metadata: json!({"capabilities":["infer"],"modalities":{"input":["text"],"output":["text"]}}), template_id:None,
        }).await.unwrap();
        admin
            .create_model(CreateRoute {
                purpose: crate::db::models::RoutePurpose::Inference,
                model_id: model.into(),
                display_name: None,
                balance: None,
                targets: vec![crate::db::models::CreateTarget {
                    provider_id: provider.id,
                    config_mode: None,
                    ..target.clone()
                }],
                billing: None,
                default_thinking_level: None,
            })
            .await
            .unwrap();
        cases.push((model, sealed.clone(), code));
    }
    let sealed_count = cases.len() as i64;
    cases.push((
        "cross",
        json!({"type":"message","role":"user","content":[part]}),
        "invalid_request",
    ));
    for (model, item, expected) in cases {
        let response = client
            .post(harness.url("/v1/responses"))
            .bearer_auth(&harness.token)
            .json(&json!({"model":model,"input":[item]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], expected, "{body}");
        assert!(!body.to_string().contains("synthetic-opaque-part"));
    }
    harness.gateway.observation.flush().await.unwrap();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM rejected_request_observations WHERE code=? AND stage='protocol' AND status_code=400")
        .bind(code).fetch_one(harness.gateway.sqlite_pool().unwrap()).await.unwrap();
    assert_eq!(count, sealed_count);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    assert_eq!(
        harness
            .gateway
            .instance_window_status()
            .await
            .unwrap()
            .total,
        0
    );
    harness.finish().await;
}

#[tokio::test]
async fn removed_anthropic_compaction_is_rejected_before_upstream() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let directory = tempfile::tempdir().unwrap();
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let upstream_calls = Arc::clone(&calls);
    let harness = Harness::start_with_gateway(
        "anthropic-messages",
        Router::new().fallback(post(move || {
            upstream_calls.fetch_add(1, Ordering::Relaxed);
            async { StatusCode::BAD_GATEWAY }
        })),
        gateway,
        directory,
    )
    .await;
    let client = reqwest::Client::new();
    for control in [
        json!({"compaction": {"type": "summarize"}}),
        json!({"context_management": {"edits": [{
            "type": "compact_20260112",
            "trigger": {"type": "input_tokens", "value": 50000}
        }]}}),
        json!({"messages": [{"role": "assistant", "content": [{
            "type": "compaction", "content": "old summary", "signature": "old-signature"
        }]}]}),
    ] {
        let mut body = json!({
            "model": "cross",
            "max_tokens": 1024,
            "messages": [{"role": "user", "content": "history"}]
        });
        body.as_object_mut()
            .unwrap()
            .extend(control.as_object().unwrap().clone());
        let response = client
            .post(harness.url("/v1/messages"))
            .header("x-api-key", &harness.token)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }
    let response = client
        .post(harness.url("/v1/responses"))
        .bearer_auth(&harness.token)
        .json(&json!({
            "model": "cross", "stream": true,
            "input": [
                {"role": "user", "content": "history"},
                {"type": "compaction_trigger"}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let error: Value = response.json().await.unwrap();
    assert_eq!(error["error"]["code"], "compaction_unsupported");
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    harness.finish().await;
}
