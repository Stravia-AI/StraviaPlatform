use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use parking_lot::Mutex;
use std::time::{Duration, Instant};
use stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24;

use reqwest::header::{HeaderMap, HeaderValue};

use futures::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;
use crate::Gateway;
use crate::config::GatewayConfig;
use crate::db::models::{
    CreateProvider, CreateRoute, CreateTarget, ProviderCredentialInput, ProviderSourceInput,
};
use crate::provider_models::CreateManualProviderModel;
use stravia_runtime_contract::CancellationToken;
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::protocol::ir::AiResponse;
use stravia_runtime_contract::protocol::ir::AiStreamDelta;
use stravia_runtime_contract::thinking::ThinkingLevel;

fn credential_observer(
    gateway: &Gateway,
    principal: &Principal,
) -> crate::interaction_observation::RunObserver {
    let id = stravia_runtime_contract::identifier::new_id();
    gateway
        .observation
        .observe_ingress(crate::interaction_observation::IngressStart {
            id: id.clone(),
            method: "POST".into(),
            path: "/v1/chat/completions".into(),
            protocol: "openai-compatible".into(),
        })
        .admit(
            crate::interaction_observation::RunStart {
                id,
                principal: principal.api_key_id().unwrap().into(),
                api_key_id: None,
                api_key_name: Some("Discovery test".into()),
                route_id: "discovery-model".into(),
                model_display_name: None,
                ingress_protocol: "openai-compatible".into(),
            },
            crate::interaction_observation::AdmissionFacts {
                client_request: stravia_runtime_contract::protocol::ir::AiRequest::new(
                    "model",
                    Vec::new(),
                )
                .into(),
                has_new_user: true,
                has_matching_pending_tool_result: false,
                generation_root_id: None,
                generation_parent_id: None,
            },
        )
}

async fn drain_test_http_request(socket: &mut tokio::net::TcpStream) {
    read_captured_http_request(socket).await;
}

async fn read_captured_http_request(socket: &mut tokio::net::TcpStream) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        let read = socket.read(&mut chunk).await.expect("read test request");
        assert_ne!(read, 0, "peer closed before sending a complete request");
        bytes.extend_from_slice(&chunk[..read]);
        let Some(header_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&bytes[..header_end]);
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        if bytes.len() >= header_end + 4 + content_length {
            return bytes;
        }
    }
}

async fn add_test_provider_model(gateway: &Gateway, provider_id: &str) {
    gateway
        .admin()
        .create_manual_provider_model(
            provider_id,
            "upstream-model",
            CreateManualProviderModel {
                metadata: serde_json::json!({
                    "id": "upstream-model",
                    "name": "upstream-model",
                    "modalities": {"input": ["text"], "output": ["text"]},
                }),
                template_id: None,
            },
        )
        .await
        .expect("Provider Model");
}

async fn serve_openai_status(status: u16, body: serde_json::Value) -> (String, Arc<AtomicUsize>) {
    serve_openai_status_repeated(status, body, 1).await
}

async fn serve_openai_status_repeated(
    status: u16,
    body: serde_json::Value,
    request_count: usize,
) -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind provider");
    let address = listener.local_addr().expect("provider address");
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    tokio::spawn(async move {
        let body = body.to_string();
        for _ in 0..request_count {
            let (mut socket, _) = listener.accept().await.expect("accept provider request");
            let mut request = vec![0_u8; 16 * 1024];
            let bytes_read = socket.read(&mut request).await.expect("read request");
            request.truncate(bytes_read);
            observed.fetch_add(1, Ordering::SeqCst);
            let response = format!(
                "HTTP/1.1 {status} Test\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write response");
        }
    });
    (format!("http://{address}/v1"), calls)
}

async fn serve_rate_limit_then_success(retry_after: u64) -> (String, Arc<Mutex<Vec<Instant>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let observed = calls.clone();
    tokio::spawn(async move {
        for attempt in 0..2 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 16 * 1024];
            if socket.read(&mut request).await.unwrap() == 0 {
                break;
            }
            observed.lock().push(Instant::now());
            let (status, headers, body) = if attempt == 0 {
                (
                    429,
                    format!("retry-after: {retry_after}\r\n"),
                    serde_json::json!({"error":{"message":"temporarily rate limited","type":"rate_limit_error"}}),
                )
            } else {
                (
                    200,
                    String::new(),
                    serde_json::json!({"id":"retry-success","object":"chat.completion","created":1,"model":"upstream-model","choices":[{"index":0,"message":{"role":"assistant","content":"retry succeeded"},"finish_reason":"stop"}]}),
                )
            };
            let body = body.to_string();
            socket.write_all(format!("HTTP/1.1 {status} Test\r\ncontent-type: application/json\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        }
    });
    (format!("http://{address}/v1"), calls)
}

async fn retry_window_fixture(
    model: &str,
    backup: bool,
    retry_after: u64,
) -> (
    tempfile::TempDir,
    Gateway,
    crate::db::models::ApiKeyWithBindings,
    Arc<Mutex<Vec<Instant>>>,
) {
    let (dir, gateway, _, key) =
        gateway_with_captured_thinking(model, true, "backup response", None).await;
    let success = gateway.admin().get_model(model).await.unwrap().targets[0]
        .provider_id()
        .unwrap()
        .to_string();
    let (url, calls) = serve_rate_limit_then_success(retry_after).await;
    let limited = add_captured_thinking_provider(&gateway, url).await;
    let mut target = thinking_target(&limited, &[], 20);
    target.target_retry_budget = Some(5);
    let mut targets = vec![target];
    if backup {
        targets.push(thinking_target(&success, &[], 10));
    }
    set_thinking_targets(&gateway, model, targets).await;
    (dir, gateway, key, calls)
}

#[tokio::test]
async fn retry_after_outside_fixed_window_fails_over() {
    let (_dir, gateway, key, calls) =
        retry_window_fixture("retry-window-backup", true, 11450).await;
    let turn = tokio::time::timeout(
        Duration::from_secs(2),
        gateway.model_turn.execute(
            TurnInput::new(
                Principal::new(key.id),
                AiRequest::new("retry-window-backup", Vec::new()),
            )
            .with_execution(
                CancellationToken::new(),
                Deadline::fixed(Instant::now() + Duration::from_secs(5)),
            ),
        ),
    )
    .await
    .expect("failover must not wait for the request deadline")
    .expect("backup must succeed before deadline");
    let output = turn.output.collect::<Vec<_>>().await;
    assert!(
        matches!(output.last(), Some(Ok(CanonicalEvent::Completed(response))) if response.output_text() == "backup response")
    );
    assert_eq!(calls.lock().len(), 1);
}

#[tokio::test]
async fn retry_after_outside_shared_window_preserves_upstream_error() {
    let (_dir, gateway, key, calls) =
        retry_window_fixture("retry-window-no-backup", false, 11450).await;
    let provider_id = gateway
        .admin()
        .get_model("retry-window-no-backup")
        .await
        .unwrap()
        .targets[0]
        .provider_id()
        .unwrap()
        .to_string();
    let mut limited = thinking_target(&provider_id, &[], 20);
    limited.model = "UPSTREAM-MODEL".into();
    limited.target_retry_budget = Some(5);
    limited.target_cooldown_ms = Some(0);
    set_thinking_targets(&gateway, "retry-window-no-backup", vec![limited.clone()]).await;
    let started_at = chrono::Utc::now().timestamp_millis();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        gateway.model_turn.execute(
            TurnInput::new(
                Principal::new(key.id.clone()),
                AiRequest::new("retry-window-no-backup", Vec::new()),
            )
            .with_execution(
                CancellationToken::new(),
                Deadline::from_now(Duration::from_secs(5)),
            ),
        ),
    )
    .await
    .expect("upstream error must return before idle expiry");
    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("rate limit must fail"),
    };
    assert_eq!(error.upstream_status, Some(429));
    assert_ne!(error.code, "deadline_exceeded");
    assert_eq!(calls.lock().len(), 1);

    let finished_at = chrono::Utc::now().timestamp_millis();
    let suspensions = gateway
        .storage
        .providers()
        .model_allowance_suspensions()
        .await
        .unwrap();
    let until = suspensions[&provider_id]["upstream-model"];
    assert!((started_at + 11_450_000..=finished_at + 11_450_001).contains(&until));

    let blocked = gateway
        .model_turn
        .execute(TurnInput::new(
            Principal::new(key.id.clone()),
            AiRequest::new("retry-window-no-backup", Vec::new()),
        ))
        .await;
    assert!(matches!(blocked, Err(error) if error.code == "allowance_suspended"));
    assert_eq!(calls.lock().len(), 1, "must not dispatch a paused model");

    gateway
        .admin()
        .create_manual_provider_model(
            &provider_id,
            "sibling",
            CreateManualProviderModel {
                metadata: serde_json::json!({
                    "id": "sibling", "name": "Sibling",
                    "modalities": {"input": ["text"], "output": ["text"]},
                }),
                template_id: None,
            },
        )
        .await
        .unwrap();
    let mut sibling = thinking_target(&provider_id, &[], 10);
    sibling.model = "sibling".into();
    set_thinking_targets(&gateway, "retry-window-no-backup", vec![limited, sibling]).await;
    let turn = gateway
        .model_turn
        .execute(TurnInput::new(
            Principal::new(key.id),
            AiRequest::new("retry-window-no-backup", Vec::new()),
        ))
        .await
        .expect("another model on the same Provider can still run");
    let output = turn.output.collect::<Vec<_>>().await;
    assert!(
        matches!(output.last(), Some(Ok(CanonicalEvent::Completed(response))) if response.output_text() == "retry succeeded")
    );
    assert_eq!(calls.lock().len(), 2);
}

#[tokio::test]
async fn retry_after_equal_to_window_respects_delay() {
    let (_dir, gateway, key, calls) = retry_window_fixture("retry-window-delay", false, 1).await;
    let provider = gateway
        .admin()
        .get_model("retry-window-delay")
        .await
        .unwrap()
        .targets[0]
        .provider_id()
        .unwrap()
        .to_string();
    let mut configured = thinking_target(&provider, &[], 20);
    configured.first_token_timeout_ms = Some(1_000);
    configured.target_retry_budget = Some(5);
    configured.target_cooldown_ms = Some(100);
    set_thinking_targets(&gateway, "retry-window-delay", vec![configured]).await;
    let turn = gateway
        .model_turn
        .execute(
            TurnInput::new(
                Principal::new(key.id),
                AiRequest::new("retry-window-delay", Vec::new()),
            )
            .with_execution(
                CancellationToken::new(),
                Deadline::fixed(Instant::now() + Duration::from_secs(5)),
            ),
        )
        .await
        .expect("same target retry");
    let output = turn.output.collect::<Vec<_>>().await;
    assert!(
        matches!(output.last(), Some(Ok(CanonicalEvent::Completed(response))) if response.output_text() == "retry succeeded")
    );
    let calls = calls.lock();
    assert_eq!(calls.len(), 2);
    assert!(calls[1].duration_since(calls[0]) >= Duration::from_secs(1));
}

async fn serve_openai_response(body: serde_json::Value) -> (String, Arc<AtomicUsize>) {
    serve_openai_status(200, body).await
}

async fn serve_incomplete_openai_stream(request_count: usize) -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind streaming provider");
    let address = listener.local_addr().expect("provider address");
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    tokio::spawn(async move {
        for _ in 0..request_count {
            let (mut socket, _) = listener.accept().await.expect("accept provider request");
            let mut request = vec![0_u8; 16 * 1024];
            let _ = socket.read(&mut request).await.expect("read request");
            observed.fetch_add(1, Ordering::SeqCst);
            let frame = format!(
                "data: {}\n\n",
                serde_json::json!({
                        "id": "chatcmpl-partial",
                        "object": "chat.completion.chunk",
                        "created": 1,
                        "model": "upstream-model",
                        "choices": [{
                            "index": 0,
                            "delta": {"role": "assistant", "content": "partial"},
                            "finish_reason": null
                        }]
                })
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{frame}",
                frame.len() + 1024
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write partial response");
        }
    });
    (format!("http://{address}/v1"), calls)
}

async fn serve_zdr_then_responses_stream() -> (String, Arc<Mutex<Vec<serde_json::Value>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ZDR provider");
    let address = listener.local_addr().expect("ZDR provider address");
    let captured = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&captured);
    tokio::spawn(async move {
        for attempt in 0..2 {
            let (mut socket, _) = listener.accept().await.expect("accept ZDR request");
            let mut request = vec![0_u8; 16 * 1024];
            let bytes_read = socket.read(&mut request).await.expect("read ZDR request");
            request.truncate(bytes_read);
            let (_, body) = captured_http(&request);
            observed.lock().push(body);

            let (status, content_type, body) = if attempt == 0 {
                (
                    "404 Not Found",
                    "application/json",
                    serde_json::json!({
                        "code": "not-found",
                        "error": "Previous response cannot be used for this organization due to Zero Data Retention"
        })
                    .to_string(),
                )
            } else {
                let created =
                    stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot(
                        "resp-replayed",
                        "upstream-model",
                        "in_progress",
                        Vec::new(),
                        serde_json::Value::Null,
                        serde_json::Value::Null,
                        serde_json::Value::Null,
                    );
                let completed =
                    stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot(
                        "resp-replayed",
                        "upstream-model",
                        "completed",
                        Vec::new(),
                        serde_json::Value::Null,
                        serde_json::Value::Null,
                        serde_json::Value::Null,
                    );
                (
                    "200 OK",
                    "text/event-stream",
                    format!(
                        "event: response.created\ndata: {}\n\n\
                         event: response.completed\ndata: {}\n\ndata: [DONE]\n\n",
                        serde_json::json!({
                            "type": "response.created",
                            "sequence_number": 0,
                            "response": created,
                        }),
                        serde_json::json!({
                            "type": "response.completed",
                            "sequence_number": 1,
                            "response": completed,
                        }),
                    ),
                )
            };
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write ZDR response");
        }
    });
    (format!("http://{address}/v1"), captured)
}

async fn serve_openai_capture_text(text: &'static str) -> (String, Arc<Mutex<Vec<u8>>>) {
    serve_capture_text(text, "openai-compatible").await
}

async fn serve_capture_text(
    text: &'static str,
    protocol: &'static str,
) -> (String, Arc<Mutex<Vec<u8>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind capturing provider");
    let address = listener.local_addr().expect("capturing provider address");
    let captured = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&captured);
    tokio::spawn(async move {
        let (mut socket, _) = listener
            .accept()
            .await
            .expect("accept capturing provider request");
        let request = read_captured_http_request(&mut socket).await;
        *observed.lock() = request;
        let body = if protocol == "open-responses" {
            stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot(
                "resp-capture",
                "upstream-model",
                "completed",
                vec![serde_json::json!({
                    "id": "msg-capture",
                    "type": "message",
                    "role": "assistant",
                    "status": "completed",
                    "content": [{"type": "output_text", "text": text, "annotations": []}]
                })],
                serde_json::json!({"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}),
                serde_json::Value::Null,
                serde_json::Value::Null,
            )
        } else if protocol == "anthropic-messages" {
            serde_json::json!({
                "id": "msg-capture",
                "type": "message",
                "role": "assistant",
                "model": "upstream-model",
                "content": [{"type": "text", "text": text}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            })
        } else {
            serde_json::json!({
                "id": "chatcmpl-capture",
                "object": "chat.completion",
                "created": 1,
                "model": "upstream-model",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": text},
                    "finish_reason": "stop"
                }],
                "usage": {
                    "prompt_tokens": 1,
                    "completion_tokens": 1,
                    "total_tokens": 2,
                    "prompt_tokens_details": {"cached_tokens": 0}
                }
            })
        }
        .to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        socket
            .write_all(response.as_bytes())
            .await
            .expect("write capturing response");
    });
    (format!("http://{address}/v1"), captured)
}

fn captured_http(raw: &[u8]) -> (String, serde_json::Value) {
    let text = String::from_utf8_lossy(raw);
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let body = serde_json::from_str(body.trim_end_matches('\0')).unwrap_or(serde_json::Value::Null);
    (head.to_owned(), body)
}

pub(super) async fn gateway_with_captured_model(
    model_name: &str,
    bind_key: bool,
) -> (
    tempfile::TempDir,
    crate::Gateway,
    Arc<Mutex<Vec<u8>>>,
    crate::db::models::ApiKeyWithBindings,
) {
    gateway_with_captured_thinking(model_name, bind_key, "ok", None).await
}

async fn gateway_with_captured_thinking(
    model_name: &str,
    bind_key: bool,
    text: &'static str,
    default_thinking_level: Option<ThinkingLevel>,
) -> (
    tempfile::TempDir,
    crate::Gateway,
    Arc<Mutex<Vec<u8>>>,
    crate::db::models::ApiKeyWithBindings,
) {
    gateway_with_captured_protocol(
        model_name,
        bind_key,
        text,
        default_thinking_level,
        "openai-compatible",
    )
    .await
}

async fn gateway_with_captured_protocol(
    model_name: &str,
    bind_key: bool,
    text: &'static str,
    default_thinking_level: Option<ThinkingLevel>,
    protocol: &'static str,
) -> (
    tempfile::TempDir,
    crate::Gateway,
    Arc<Mutex<Vec<u8>>>,
    crate::db::models::ApiKeyWithBindings,
) {
    let (base_url, captured) = serve_capture_text(text, protocol).await;
    let (data_dir, gateway, key) = gateway_with_protocol_url(
        model_name,
        bind_key,
        default_thinking_level,
        protocol,
        base_url,
    )
    .await;
    (data_dir, gateway, captured, key)
}

async fn gateway_with_protocol_url(
    model_name: &str,
    bind_key: bool,
    default_thinking_level: Option<ThinkingLevel>,
    protocol: &str,
    base_url: String,
) -> (
    tempfile::TempDir,
    Gateway,
    crate::db::models::ApiKeyWithBindings,
) {
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let gateway = Gateway::new(GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .expect("Gateway");
    let admin = gateway.admin();
    let provider = admin
        .create_provider(CreateProvider {
            name: Some("Capture".into()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".into(),
                channel: "default".into(),
                protocol: Some(protocol.into()),
                base_url,
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::ApiKey {
                value: "test-provider-key".into(),
            },
            vendor_options: Default::default(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await
        .expect("Provider");
    admin
        .create_manual_provider_model(
            &provider.id,
            "upstream-model",
            CreateManualProviderModel {
                metadata: serde_json::json!({
                    "id": "upstream-model",
                    "modalities": {"input": ["text"], "output": ["text"]},
                    "reasoning_efforts": ["none", "minimal", "low", "medium", "high"],
                }),
                template_id: None,
            },
        )
        .await
        .expect("Provider Model with declared thinking efforts");
    let model = admin
        .create_model(CreateRoute {
            purpose: crate::db::models::RoutePurpose::Inference,
            model_id: model_name.into(),
            display_name: None,
            balance: None,
            targets: vec![CreateTarget {
                provider_id: provider.id.clone(),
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
            default_thinking_level,
            billing: None,
        })
        .await
        .expect("Model");
    let model_ids: Vec<String> = if bind_key {
        vec![model.id.into()]
    } else {
        let other_model = admin
            .create_model(CreateRoute {
                purpose: crate::db::models::RoutePurpose::Inference,
                model_id: format!("{model_name}-other"),
                display_name: None,
                balance: None,
                targets: vec![CreateTarget {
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
                default_thinking_level: None,
                billing: None,
            })
            .await
            .expect("other Model");
        vec![other_model.id.into()]
    };
    let project = admin
        .create_project(crate::db::models::CreateProject {
            name: "Capture project".into(),
            model_ids,
            ..Default::default()
        })
        .await
        .expect("capture project");
    let key = admin
        .create_api_key(crate::db::models::CreateApiKey {
            project_id: Some(project.id),
            key: None,
            name: "Capture key".into(),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: false,
            spend_reset_policy: None,
            spend_limit: None,
        })
        .await
        .expect("API key");
    (data_dir, gateway, key)
}

#[tokio::test]
async fn in_memory_adapter_uses_the_same_execute_interface() {
    let mut response = AiResponse::new("response-1", "model-1");
    response.push_output_text("scripted");
    let executor = InMemoryModelTurnExecutor::scripted([response]);
    let request = AiRequest::new("model-1", Vec::new());

    let turn = executor
        .execute(TurnInput::new(
            Principal::new("principal-1"),
            request.clone(),
        ))
        .await
        .expect("Model Turn");
    let events = turn.output.collect::<Vec<_>>().await;

    let requests = executor.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].model, request.model);
    assert!(matches!(
        events.last(),
        Some(Ok(CanonicalEvent::Completed(response)))
            if response.output_text() == "scripted"
    ));
}

#[tokio::test]
async fn execute_distinguishes_cancellation_from_deadline() {
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let gateway = Gateway::from_storage(
        GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..Default::default()
        },
        Arc::new(crate::storage::MemoryStorage::new(
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )),
    )
    .await
    .expect("Gateway");
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let cancelled = match gateway
        .model_turn
        .execute(
            TurnInput::new(
                Principal::new("principal"),
                AiRequest::new("model", Vec::new()),
            )
            .with_execution(
                cancellation,
                stravia_runtime_contract::Deadline::from_now(Duration::from_secs(1)),
            ),
        )
        .await
    {
        Ok(_) => panic!("cancelled turn must fail"),
        Err(error) => error,
    };
    let deadline = match gateway
        .model_turn
        .execute(
            TurnInput::new(
                Principal::new("principal"),
                AiRequest::new("model", Vec::new()),
            )
            .with_execution(
                CancellationToken::new(),
                stravia_runtime_contract::Deadline::fixed(Instant::now()),
            ),
        )
        .await
    {
        Ok(_) => panic!("expired turn must fail"),
        Err(error) => error,
    };

    assert_eq!(cancelled.code, "cancelled");
    assert_eq!(deadline.code, "deadline_exceeded");
}

async fn first_token_timeout_fixture(
    heartbeat: bool,
    timeout_ms: i64,
) -> (
    tempfile::TempDir,
    Gateway,
    Principal,
    AiRequest,
    tokio::task::JoinHandle<()>,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::mpsc::UnboundedSender<bool>,
) {
    let (connected_tx, connected_rx) = tokio::sync::oneshot::channel();
    let (command_tx, mut command_rx) = tokio::sync::mpsc::unbounded_channel();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        drain_test_http_request(&mut socket).await;
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let _ = connected_tx.send(());
        if heartbeat {
            while command_rx.recv().await == Some(true) {
                if socket.write_all(b": upstream heartbeat\n\n").await.is_err() {
                    return;
                }
            }
            let created = stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot(
                "resp-heartbeat",
                "upstream-model",
                "in_progress",
                Vec::new(),
                serde_json::Value::Null,
                serde_json::Value::Null,
                serde_json::Value::Null,
            );
            let completed = stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot(
                "resp-heartbeat",
                "upstream-model",
                "completed",
                Vec::new(),
                serde_json::Value::Null,
                serde_json::Value::Null,
                serde_json::Value::Null,
            );
            let body = format!(
                "event: response.created\ndata: {}\n\nevent: response.completed\ndata: {}\n\ndata: [DONE]\n\n",
                serde_json::json!({"type": "response.created", "sequence_number": 0, "response": created}),
                serde_json::json!({"type": "response.completed", "sequence_number": 1, "response": completed})
            );
            let _ = socket.write_all(body.as_bytes()).await;
        } else {
            let _ = tokio::io::copy(&mut socket, &mut tokio::io::sink()).await;
        }
    });
    let directory = tempfile::tempdir().unwrap();
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .unwrap();
    let admin = gateway.admin();
    let provider = admin
        .create_provider(CreateProvider {
            name: Some("Timeout fixture".into()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".into(),
                channel: "default".into(),
                protocol: Some("open-responses".into()),
                base_url,
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::ApiKey {
                value: "test-key".into(),
            },
            vendor_options: Default::default(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await
        .unwrap();
    add_test_provider_model(&gateway, &provider.id).await;
    admin
        .create_model(CreateRoute {
            purpose: crate::db::models::RoutePurpose::Inference,
            model_id: "timeout-model".into(),
            display_name: None,
            balance: None,
            targets: vec![CreateTarget {
                enabled: true,
                provider_id: provider.id,
                worker_id: None,
                worker_engine_id: None,
                model: "upstream-model".into(),
                priority: None,
                first_token_timeout_ms: Some(timeout_ms),
                target_retry_budget: Some(0),
                target_cooldown_ms: None,
                max_queue_wait_ms: None,
                config_mode: None,
                thinking_level_map: Vec::new(),
            }],
            default_thinking_level: None,
            billing: None,
        })
        .await
        .unwrap();
    let key = admin
        .create_api_key(crate::db::models::CreateApiKey {
            project_id: None,
            key: None,
            name: "Timeout fixture".into(),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: false,
            spend_reset_policy: None,
            spend_limit: None,
        })
        .await
        .unwrap();
    let principal = Principal::new(key.id);
    let request = stravia_protocol_codec::transform::ProtocolTransform::global()
        .bind(OPEN_RESPONSES_2026_04_24, OPEN_RESPONSES_2026_04_24)
        .unwrap()
        .decode_request(serde_json::json!({"model": "timeout-model", "input": "wait for output"}))
        .unwrap();
    (
        directory,
        gateway,
        principal,
        request,
        upstream,
        connected_rx,
        command_tx,
    )
}

#[tokio::test]
async fn unary_and_standalone_compaction_use_the_shared_deadline() {
    for (purpose, stream) in [
        (ModelTurnPurpose::Generation, false),
        (ModelTurnPurpose::Compact, false),
        (ModelTurnPurpose::Compact, true),
    ] {
        let (_directory, gateway, principal, mut request, upstream, _connected, _commands) =
            first_token_timeout_fixture(false, 1000).await;
        request.stream.enabled = stream;
        let mut input = TurnInput::new(principal, request).with_execution(
            CancellationToken::new(),
            Deadline::from_now(Duration::from_millis(1500)),
        );
        input.purpose = purpose;
        let error = match gateway.model_turn.execute(input).await {
            Ok(_) => panic!("silent upstream must reach the shared deadline"),
            Err(error) => error,
        };
        assert_eq!(error.code, "deadline_exceeded", "{}", error.message);
        upstream.abort();
        let _ = upstream.await;
    }
}

struct FirstOutputClock(tokio::task::JoinHandle<()>);

impl FirstOutputClock {
    fn pause() -> Self {
        tokio::time::pause();
        // Network and database I/O must not cause Tokio to auto-advance time.
        Self(tokio::spawn(async {
            loop {
                tokio::task::yield_now().await;
            }
        }))
    }
}

impl Drop for FirstOutputClock {
    fn drop(&mut self) {
        self.0.abort();
        tokio::time::resume();
    }
}

async fn wait_for_upstream_read(
    deadline: &Deadline,
    before: Instant,
    turn: &tokio::task::JoinHandle<Result<ModelTurn, ModelTurnError>>,
) {
    let watchdog = Instant::now() + Duration::from_secs(20);
    while deadline.at() <= before {
        assert!(
            !turn.is_finished(),
            "active attempt ended before reading the heartbeat"
        );
        assert!(Instant::now() < watchdog, "upstream heartbeat was not read");
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn first_token_idle_timeout_tracks_only_this_attempts_upstream_activity() {
    let (
        _active_dir,
        active,
        active_principal,
        mut active_request,
        active_upstream,
        active_connected,
        commands,
    ) = first_token_timeout_fixture(true, 1000).await;
    let (
        _silent_dir,
        silent,
        silent_principal,
        mut silent_request,
        silent_upstream,
        silent_connected,
        _commands,
    ) = first_token_timeout_fixture(false, 1000).await;
    active_request.stream.enabled = true;
    silent_request.stream.enabled = true;
    let active_deadline = Deadline::from_now(Duration::from_secs(10));
    let silent_deadline = Deadline::from_now(Duration::from_secs(10));
    let _clock = FirstOutputClock::pause();
    let active_input = TurnInput::new(active_principal, active_request)
        .with_execution(CancellationToken::new(), active_deadline.clone());
    let silent_input = TurnInput::new(silent_principal, silent_request)
        .with_execution(CancellationToken::new(), silent_deadline);
    let active_turn = tokio::spawn(async move { active.model_turn.execute(active_input).await });
    let silent_turn = tokio::spawn(async move { silent.model_turn.execute(silent_input).await });
    active_connected.await.unwrap();
    silent_connected.await.unwrap();

    // Each host read is followed by another guest-host call, which renews the
    // active attempt's deadline. Observe it before advancing the clock again.
    for _ in 0..6 {
        let before = active_deadline.at();
        commands.send(true).unwrap();
        wait_for_upstream_read(&active_deadline, before, &active_turn).await;
    }
    tokio::time::advance(Duration::from_millis(600)).await;
    let before = active_deadline.at();
    commands.send(true).unwrap();
    wait_for_upstream_read(&active_deadline, before, &active_turn).await;
    tokio::time::advance(Duration::from_millis(600)).await;
    let silent_result = silent_turn.await.unwrap();
    assert!(
        matches!(silent_result, Err(ModelTurnError { ref code, .. }) if code == "first_token_timeout")
    );
    commands.send(false).unwrap();
    assert!(
        active_turn.await.unwrap().is_ok(),
        "upstream heartbeats must keep the active attempt alive"
    );
    active_upstream.abort();
    silent_upstream.abort();
}

#[tokio::test]
async fn zero_first_token_timeout_leaves_silent_stream_to_cancellation() {
    let (_directory, gateway, principal, mut request, upstream, connected, _commands) =
        first_token_timeout_fixture(false, 0).await;
    request.stream.enabled = true;
    let cancellation = CancellationToken::new();
    let input = TurnInput::new(principal, request).with_execution(
        cancellation.clone(),
        Deadline::from_now(Duration::from_secs(10)),
    );
    let _clock = FirstOutputClock::pause();
    let turn = tokio::spawn(async move { gateway.model_turn.execute(input).await });
    connected.await.unwrap();
    tokio::time::advance(Duration::from_secs(3)).await;
    assert!(
        !turn.is_finished(),
        "zero disables the first-output timeout"
    );
    cancellation.cancel();
    let result = turn.await.unwrap();
    assert!(matches!(result, Err(ModelTurnError { ref code, .. }) if code == "cancelled"));
    upstream.abort();
}

#[tokio::test]
async fn first_token_timeout_records_one_precise_attempt_terminal_without_usage() {
    let (_directory, gateway, principal, mut request, upstream, _connected, _commands) =
        first_token_timeout_fixture(false, 1000).await;
    let observer = credential_observer(&gateway, &principal);
    request.stream.enabled = true;
    let result = gateway
        .model_turn
        .execute(TurnInput::new(principal, request).with_observer(observer))
        .await;
    assert!(
        matches!(result, Err(ModelTurnError { ref code, .. }) if code == "first_token_timeout")
    );
    gateway.observation.flush().await.unwrap();
    let forest = gateway
        .observation
        .query_forest(crate::interaction_observation::ForestQuery::default())
        .await
        .unwrap();
    let detail = gateway
        .observation
        .get_interaction(
            &forest.roots[0].interactions[0].id,
            crate::interaction_observation::ForestQuery::default(),
        )
        .await
        .unwrap()
        .unwrap();
    let events = &detail.runs[0].events;
    let terminals = events
        .iter()
        .filter(|event| event.kind == "model_turn_finished")
        .collect::<Vec<_>>();
    assert_eq!(terminals.len(), 1);
    assert!(
        events
            .iter()
            .all(|event| event.kind != "target_attempt_finished"),
        "attempt terminal is folded into the Model Turn terminal: {:?}",
        events
            .iter()
            .map(|e| (e.sequence, e.kind.clone()))
            .collect::<Vec<_>>()
    );
    let terminal = &terminals[0].payload["attempt"];
    assert_eq!(terminal["error_code"], "first_token_timeout");
    assert_eq!(terminal["status"], "failed");
    assert!(terminal["first_token_ms"].is_null());
    assert!(terminal.get("usage").is_none_or(serde_json::Value::is_null));
    upstream.abort();
    let _ = upstream.await;
}

async fn read_http_request_body(socket: &mut tokio::net::TcpStream) -> String {
    let mut request = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        let read = socket.read(&mut chunk).await.unwrap();
        assert_ne!(read, 0, "connection closed before the request completed");
        request.extend_from_slice(&chunk[..read]);
        let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
        let length = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .map_or(0, |value| value.trim().parse::<usize>().unwrap());
        if request.len() >= end + 4 + length {
            return String::from_utf8_lossy(&request[end + 4..end + 4 + length]).into_owned();
        }
    }
}

#[tokio::test]
async fn protected_reasoning_rejection_is_terminal_for_anthropic() {
    use stravia_runtime_contract::protocol::ir::{AiItem, MessageContent, Role};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let (bodies_tx, mut bodies_rx) = tokio::sync::mpsc::unbounded_channel();
    let upstream = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            bodies_tx
                .send(read_http_request_body(&mut socket).await)
                .unwrap();
            let body = br#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.1.content.0: Invalid `signature` in `thinking` block"}}"#;
            let head = format!(
                "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(body).await.unwrap();
        }
    });
    let directory = tempfile::tempdir().unwrap();
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .unwrap();
    let admin = gateway.admin();
    let provider = admin
        .create_provider(CreateProvider {
            name: Some("Rejection fixture".into()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".into(),
                channel: "default".into(),
                protocol: Some("anthropic-messages".into()),
                base_url,
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::ApiKey {
                value: "test-key".into(),
            },
            vendor_options: Default::default(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await
        .unwrap();
    add_test_provider_model(&gateway, &provider.id).await;
    admin
        .create_model(CreateRoute {
            purpose: crate::db::models::RoutePurpose::Inference,
            model_id: "rejection-model".into(),
            display_name: None,
            balance: None,
            targets: vec![CreateTarget {
                enabled: true,
                provider_id: provider.id,
                worker_id: None,
                worker_engine_id: None,
                model: "upstream-model".into(),
                priority: None,
                first_token_timeout_ms: Some(2000),
                target_retry_budget: Some(1),
                target_cooldown_ms: None,
                max_queue_wait_ms: None,
                config_mode: None,
                thinking_level_map: Vec::new(),
            }],
            default_thinking_level: None,
            billing: None,
        })
        .await
        .unwrap();
    let key = admin
        .create_api_key(crate::db::models::CreateApiKey {
            project_id: None,
            key: None,
            name: "Rejection fixture".into(),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: false,
            spend_reset_policy: None,
            spend_limit: None,
        })
        .await
        .unwrap();
    let user = |text: &str| AiItem {
        role: Role::User,
        content: MessageContent::Text(std::sync::Arc::new(text.into())),
        tool_calls: None,
        tool_call_id: None,
        meta: None,
    };
    let mut request = AiRequest::new(
        "rejection-model",
        vec![
            user("first"),
            AiItem::thinking("client reasoning", Some("client-signature".into())),
            AiItem::output_text("prior answer"),
            user("second"),
        ],
    );
    request.stream.enabled = true;
    let result = gateway
        .model_turn
        .execute(TurnInput::new(Principal::new(key.id), request))
        .await
        .map(drop)
        .map_err(|error| error.code);
    let mut bodies = Vec::new();
    while let Ok(body) = bodies_rx.try_recv() {
        bodies.push(body);
    }
    upstream.abort();
    let _ = upstream.await;
    assert!(result.is_err());
    assert_eq!(bodies.len(), 1);
    assert!(!bodies[0].contains("client-signature"));
    assert_eq!(bodies[0].matches("client reasoning").count(), 1);
}

#[tokio::test]
async fn request_scoped_http_errors_count_without_same_target_retries() {
    let (base_url, calls) = serve_openai_status_repeated(
        404,
        serde_json::json!({"error": {"message": "request-specific resource is missing"}}),
        6,
    )
    .await;
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let gateway = Gateway::new(GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .expect("Gateway");
    let admin = gateway.admin();
    let provider = admin
        .create_provider(CreateProvider {
            name: Some("Request scoped failure".into()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".into(),
                channel: "default".into(),
                protocol: Some("openai-compatible".into()),
                base_url,
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::ApiKey {
                value: "test-provider-key".into(),
            },
            vendor_options: Default::default(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await
        .expect("Provider");
    add_test_provider_model(&gateway, &provider.id).await;
    admin
        .create_model(CreateRoute {
            purpose: crate::db::models::RoutePurpose::Inference,
            model_id: "request-error-model".into(),
            display_name: None,
            balance: None,
            targets: vec![CreateTarget {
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
            default_thinking_level: None,
            billing: None,
        })
        .await
        .expect("Model");
    let key = admin
        .create_api_key(crate::db::models::CreateApiKey {
            project_id: None,
            key: None,
            name: "Request error key".into(),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: false,
            spend_reset_policy: None,
            spend_limit: None,
        })
        .await
        .expect("API key");

    for failure_count in 1..=6 {
        let result = gateway
            .model_turn
            .execute(TurnInput::new(
                Principal::new(key.id.clone()),
                AiRequest::new("request-error-model", Vec::new()),
            ))
            .await;
        let Err(error) = result else {
            panic!("request-scoped 404 must fail the request");
        };
        assert_eq!(error.code, "upstream_error");
        assert_eq!(calls.load(Ordering::SeqCst), failure_count);
    }
    let result = gateway
        .model_turn
        .execute(TurnInput::new(
            Principal::new(key.id),
            AiRequest::new("request-error-model", Vec::new()),
        ))
        .await;
    assert!(matches!(result, Err(ModelTurnError { code, .. }) if code == "model_unavailable"));
    assert_eq!(calls.load(Ordering::SeqCst), 6);
}

mod cooldown_isolation {
    use super::*;

    async fn execute_root(
        gateway: &Gateway,
        key: &str,
        root: &crate::rpm::RootRequest,
    ) -> Result<Vec<Result<CanonicalEvent, ModelTurnError>>, ModelTurnError> {
        let mut input = TurnInput::new(
            Principal::new(key.to_owned()),
            AiRequest::new("root-cooldown", Vec::new()),
        );
        input.root_request = root.clone();
        let turn = gateway.model_turn.execute(input).await?;
        Ok(turn.output.collect().await)
    }

    #[tokio::test]
    async fn independent_roots_each_receive_one_exception_and_full_success_restores() {
        let (_directory, gateway, _capture, key) =
            gateway_with_captured_model("root-cooldown", true).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        tokio::spawn(async move {
            for index in 0..6 {
                let (mut socket, _) = listener.accept().await.unwrap();
                drain_test_http_request(&mut socket).await;
                observed.fetch_add(1, Ordering::SeqCst);
                let (status, body) = if index < 2 {
                    (
                        400,
                        serde_json::json!({"error":{"code":"unsupported_parameter",
                        "message":"Unsupported parameter"}}),
                    )
                } else if index < 4 {
                    (
                        404,
                        serde_json::json!({"error":{"message":"resource missing"}}),
                    )
                } else {
                    (
                        200,
                        serde_json::json!({"id":"restored","object":"chat.completion",
                        "model":"upstream-model","choices":[{"index":0,
                        "message":{"role":"assistant","content":"restored"},
                        "finish_reason":"stop"}],"usage":{"prompt_tokens":1,
                        "completion_tokens":1,"total_tokens":2}}),
                    )
                };
                let body = body.to_string();
                socket.write_all(format!("HTTP/1.1 {status} Test\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
        });
        let provider =
            add_captured_thinking_provider(&gateway, format!("http://{address}/v1")).await;
        let mut target = thinking_target(&provider, &[], 0);
        target.target_cooldown_ms = Some(60_000);
        set_thinking_targets(&gateway, "root-cooldown", vec![target]).await;
        let first = crate::rpm::RootRequest::default();
        let second = crate::rpm::RootRequest::default();
        assert!(execute_root(&gateway, &key.id, &first).await.is_err());
        assert!(execute_root(&gateway, &key.id, &second).await.is_err());
        assert!(
            execute_root(&gateway, &key.id, &crate::rpm::RootRequest::default())
                .await
                .is_err()
        );
        let unrelated = execute_root(&gateway, &key.id, &crate::rpm::RootRequest::default()).await;
        assert!(
            matches!(unrelated, Err(ModelTurnError { code, .. }) if code == "model_unavailable")
        );
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert!(execute_root(&gateway, &key.id, &first).await.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        let hidden = execute_root(&gateway, &key.id, &first).await;
        assert!(matches!(hidden, Err(ModelTurnError { code, .. }) if code == "model_unavailable"));
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        let events = execute_root(&gateway, &key.id, &second).await.unwrap();
        assert!(events.iter().any(
            |event| matches!(event, Ok(CanonicalEvent::Completed(response))
                    if response.error.is_none() && response.output_texts().eq(["restored"]))
        ));
        let events = execute_root(&gateway, &key.id, &crate::rpm::RootRequest::default())
            .await
            .unwrap();
        assert!(events.iter().any(
            |event| matches!(event, Ok(CanonicalEvent::Completed(response))
                    if response.error.is_none() && response.output_texts().eq(["restored"]))
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 6);
    }

    #[tokio::test]
    async fn rejected_transport_resend_does_not_refund_a_consumed_root_exception() {
        let (_directory, gateway, _capture, key) =
            gateway_with_captured_model("root-cooldown", true).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        tokio::spawn(async move {
            for index in 0..4 {
                let (mut socket, _) = listener.accept().await.unwrap();
                drain_test_http_request(&mut socket).await;
                observed.fetch_add(1, Ordering::SeqCst);
                let response = match index {
                    0 => {
                        let body = r#"{"error":{"code":"unsupported_parameter","message":"Unsupported parameter"}}"#;
                        format!("HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
                    }
                    1 => "HTTP/1.1 404 Not Found\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}".into(),
                    _ => "HTTP/1.1 307 Temporary Redirect\r\nlocation: /v1/chat/completions\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".into(),
                };
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let provider =
            add_captured_thinking_provider(&gateway, format!("http://{address}/v1")).await;
        let mut target = thinking_target(&provider, &[], 0);
        target.target_cooldown_ms = Some(60_000);
        set_thinking_targets(&gateway, "root-cooldown", vec![target]).await;
        let root = crate::rpm::RootRequest::default();
        assert!(execute_root(&gateway, &key.id, &root).await.is_err());
        assert!(
            execute_root(&gateway, &key.id, &Default::default())
                .await
                .is_err()
        );
        let resend = execute_root(&gateway, &key.id, &root).await;
        assert!(matches!(resend, Err(ModelTurnError { code, .. }) if code == "target_ineligible"));
        let hidden = execute_root(&gateway, &key.id, &root).await;
        assert!(matches!(hidden, Err(ModelTurnError { code, .. }) if code == "model_unavailable"));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn parameter_rejections_preserve_existing_failure_budget() {
        let (_directory, gateway, _capture, key) =
            gateway_with_captured_model("isolated-errors", true).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        tokio::spawn(async move {
            for index in 0..5 {
                let (mut socket, _) = listener.accept().await.unwrap();
                drain_test_http_request(&mut socket).await;
                observed.fetch_add(1, Ordering::SeqCst);
                let (status, body) = if index == 0 {
                    (
                        400,
                        serde_json::json!({"error":{"type":"invalid_request_error",
                        "message":"Request rejected"}}),
                    )
                } else if index == 4 {
                    (
                        400,
                        serde_json::json!({"error":{"code":"insufficient_quota",
                        "message":"Account quota exhausted"}}),
                    )
                } else {
                    let code = [
                        "unsupported_parameter",
                        "context_length_exceeded",
                        "content_policy_violation",
                    ][index - 1];
                    (
                        400,
                        serde_json::json!({"error":{"code":code,
                        "message":"This request cannot be accepted"}}),
                    )
                };
                let body = body.to_string();
                socket.write_all(format!("HTTP/1.1 {status} Test\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
        });
        let provider =
            add_captured_thinking_provider(&gateway, format!("http://{address}/v1")).await;
        let mut target = thinking_target(&provider, &[], 0);
        target.target_retry_budget = Some(1);
        target.target_cooldown_ms = Some(60_000);
        set_thinking_targets(&gateway, "isolated-errors", vec![target]).await;
        for expected in 1..=5 {
            let mut request = AiRequest::new("isolated-errors", Vec::new());
            request.instructions = Some(format!("request {expected}"));
            let result = gateway
                .model_turn
                .execute(TurnInput::new(Principal::new(key.id.clone()), request))
                .await;
            if expected == 4 {
                assert!(
                    matches!(result, Err(ModelTurnError { code, upstream_status: Some(400), .. }) if code == "content_filtered")
                );
            } else {
                assert!(
                    matches!(result, Err(ModelTurnError { code, .. }) if code == "upstream_error")
                );
            }
            assert_eq!(calls.load(Ordering::SeqCst), expected);
        }
        let result = gateway
            .model_turn
            .execute(TurnInput::new(
                Principal::new(key.id),
                AiRequest::new("isolated-errors", Vec::new()),
            ))
            .await;
        assert!(matches!(result, Err(ModelTurnError { code, .. }) if code == "model_unavailable"));
        assert_eq!(calls.load(Ordering::SeqCst), 5);
    }

    #[tokio::test]
    async fn newer_cooldown_does_not_cancel_active_stream_or_accept_its_stale_success() {
        let (_directory, gateway, _capture, key) =
            gateway_with_captured_model("root-cooldown", true).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let release = Arc::new(tokio::sync::Notify::new());
        let upstream_release = release.clone();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            drain_test_http_request(&mut stream).await;
            let prefix = format!(
                "data: {}\n\n",
                serde_json::json!({
                    "id":"active","object":"chat.completion.chunk","model":"upstream-model",
                    "choices":[{"index":0,"delta":{"role":"assistant","content":"first"},
                        "finish_reason":null}]
                })
            );
            let suffix = format!(
                "data: {}\n\ndata: [DONE]\n\n",
                serde_json::json!({
                    "id":"active","object":"chat.completion.chunk","model":"upstream-model",
                    "choices":[{"index":0,"delta":{"content":"last"},"finish_reason":"stop"}]
                })
            );
            stream.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{prefix}", prefix.len() + suffix.len()).as_bytes()).await.unwrap();
            tokio::spawn(async move {
                upstream_release.notified().await;
                stream.write_all(suffix.as_bytes()).await.unwrap();
            });
            let (mut failure, _) = listener.accept().await.unwrap();
            drain_test_http_request(&mut failure).await;
            let body = serde_json::json!({"error":{"message":"resource missing"}}).to_string();
            failure.write_all(format!("HTTP/1.1 404 Test\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        });
        let provider =
            add_captured_thinking_provider(&gateway, format!("http://{address}/v1")).await;
        let mut target = thinking_target(&provider, &[], 0);
        target.target_cooldown_ms = Some(60_000);
        set_thinking_targets(&gateway, "root-cooldown", vec![target]).await;
        let mut request = AiRequest::new("root-cooldown", Vec::new());
        request.stream.enabled = true;
        let turn = gateway
            .model_turn
            .execute(TurnInput::new(Principal::new(key.id.clone()), request))
            .await
            .unwrap();
        assert!(
            execute_root(&gateway, &key.id, &crate::rpm::RootRequest::default())
                .await
                .is_err()
        );
        release.notify_one();
        let events = turn.output.collect::<Vec<_>>().await;
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Ok(CanonicalEvent::Delta(AiStreamDelta::TextDelta(text))) if text == "last"))
        );
        assert!(matches!(
            events.last(),
            Some(Ok(CanonicalEvent::Completed(_)))
        ));
        let unrelated = execute_root(&gateway, &key.id, &crate::rpm::RootRequest::default()).await;
        assert!(
            matches!(unrelated, Err(ModelTurnError { code, .. }) if code == "model_unavailable")
        );
    }
}

mod rpm_admission {
    use stravia_vendor_sdk::AiErrorKind;

    use super::*;
    use crate::rpm::{DestinationRpmLimit, RpmConfig};

    struct Fixture {
        _directory: tempfile::TempDir,
        gateway: Arc<Gateway>,
        key: String,
        providers: [String; 2],
        calls: [Arc<AtomicUsize>; 2],
    }

    struct Clock {
        keeper: tokio::task::JoinHandle<()>,
    }

    impl Clock {
        fn pause() -> Self {
            tokio::time::pause();
            // 外部 HTTP/SQLite I/O 仍须调度，不能让虚拟钟自动跳过窗口边界。
            let keeper = tokio::spawn(async {
                loop {
                    tokio::task::yield_now().await;
                }
            });
            Self { keeper }
        }
    }

    impl Drop for Clock {
        fn drop(&mut self) {
            self.keeper.abort();
            tokio::time::resume();
        }
    }

    async fn upstream() -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let observed = observed.clone();
                tokio::spawn(async move {
                    drain_test_http_request(&mut socket).await;
                    observed.fetch_add(1, Ordering::SeqCst);
                    let body = serde_json::json!({"id":"rpm-response",
                        "object":"chat.completion","model":"upstream-model",
                        "choices":[{"index":0,"message":{"role":"assistant",
                        "content":"admitted"},"finish_reason":"stop"}],
                        "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}})
                    .to_string();
                    socket.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                });
            }
        });
        (format!("http://{address}/v1"), calls)
    }

    fn target(provider: &str) -> CreateTarget {
        CreateTarget {
            provider_id: provider.into(),
            worker_id: None,
            worker_engine_id: None,
            model: "upstream-model".into(),
            enabled: true,
            priority: Some(0),
            first_token_timeout_ms: Some(60_000),
            target_retry_budget: Some(0),
            target_cooldown_ms: Some(0),
            max_queue_wait_ms: None,
            config_mode: None,
            thinking_level_map: Vec::new(),
        }
    }

    async fn fixture(shared_destination: bool) -> Fixture {
        let (url_a, calls_a) = upstream().await;
        let (url_b, calls_b) = upstream().await;
        let directory = tempfile::tempdir().unwrap();
        let gateway = Arc::new(
            Gateway::new(GatewayConfig {
                data_dir: directory.path().to_path_buf(),
                ..Default::default()
            })
            .await
            .unwrap(),
        );
        let provider_a = add_captured_thinking_provider(&gateway, url_a).await;
        let provider_b = add_captured_thinking_provider(&gateway, url_b).await;
        let mut route_ids = Vec::new();
        for (name, provider) in [
            ("rpm-a", &provider_a),
            (
                "rpm-b",
                if shared_destination {
                    &provider_a
                } else {
                    &provider_b
                },
            ),
        ] {
            route_ids.push(
                gateway
                    .admin()
                    .create_model(CreateRoute {
                        purpose: crate::db::models::RoutePurpose::Inference,
                        model_id: name.into(),
                        display_name: None,
                        balance: None,
                        targets: vec![target(provider)],
                        default_thinking_level: None,
                        billing: None,
                    })
                    .await
                    .unwrap()
                    .id
                    .to_string(),
            );
        }
        let key = gateway
            .admin()
            .create_api_key(crate::db::models::CreateApiKey {
                project_id: None,
                key: None,
                name: "Target RPM behavior".into(),
                rpm_limit: None,
                expires_at: None,
                history_recall_enabled: false,
                transparent_injection_enabled: false,
                spend_reset_policy: None,
                spend_limit: None,
            })
            .await
            .unwrap()
            .id;
        Fixture {
            _directory: directory,
            gateway,
            key,
            providers: [provider_a, provider_b],
            calls: [calls_a, calls_b],
        }
    }

    async fn configure(fixture: &Fixture, config: RpmConfig) {
        fixture
            .gateway
            .admin()
            .set_setting(
                crate::rpm::SETTINGS_KEY,
                &serde_json::to_string(&config).unwrap(),
            )
            .await
            .unwrap();
    }

    fn destination(provider: &str, limit: i32) -> DestinationRpmLimit {
        DestinationRpmLimit {
            provider_id: provider.into(),
            worker_id: None,
            worker_engine_id: None,
            model: "upstream-model".into(),
            rpm_limit: Some(limit),
        }
    }

    async fn execute(
        gateway: &Gateway,
        key: &str,
        model: &str,
    ) -> Result<Vec<Result<CanonicalEvent, ModelTurnError>>, ModelTurnError> {
        let input = TurnInput::new(
            Principal::new(key.to_owned()),
            AiRequest::new(model, Vec::new()),
        )
        .with_execution(
            CancellationToken::new(),
            stravia_runtime_contract::Deadline::never(),
        );
        let turn = gateway.model_turn.execute(input).await?;
        Ok(turn.output.collect().await)
    }

    fn exhausted(result: Result<Vec<Result<CanonicalEvent, ModelTurnError>>, ModelTurnError>) {
        assert!(
            matches!(result, Err(ModelTurnError { code, .. }) if code == "target_rpm_exceeded")
        );
    }

    fn spawn_root(
        fixture: &Fixture,
        root: crate::rpm::RootRequest,
        cancellation: CancellationToken,
        deadline: stravia_runtime_contract::Deadline,
    ) -> tokio::task::JoinHandle<Result<Vec<Result<CanonicalEvent, ModelTurnError>>, ModelTurnError>>
    {
        let gateway = fixture.gateway.clone();
        let key = fixture.key.clone();
        tokio::spawn(async move {
            let mut input =
                TurnInput::new(Principal::new(key), AiRequest::new("rpm-a", Vec::new()))
                    .with_execution(cancellation, deadline);
            input.root_request = root;
            let turn = gateway.model_turn.execute(input).await?;
            Ok(turn.output.collect().await)
        })
    }

    #[tokio::test]
    async fn provider_rpm_busy_skips_sibling_before_another_send() -> anyhow::Result<()> {
        let fixture = fixture(false).await;
        let gw = &fixture.gateway;
        let [a, b] = &fixture.providers;
        gw.admin().create_manual_provider_model(a, "sibling", CreateManualProviderModel {
            metadata: serde_json::json!({"id":"sibling", "name":"sibling", "modalities":{"input":["text"],"output":["text"]}}),
            template_id: None,
        }).await?;
        let mut first = target(a);
        first.priority = Some(2);
        let mut sibling = target(a);
        sibling.model = "sibling".into();
        sibling.priority = Some(1);
        gw.admin()
            .create_model(CreateRoute {
                purpose: crate::db::models::RoutePurpose::Inference,
                model_id: "rpm-mixed".into(),
                display_name: None,
                balance: None,
                targets: vec![first, sibling, target(b)],
                default_thinking_level: None,
                billing: None,
            })
            .await?;
        let rpm = &gw.rpm_admission;
        rpm.apply_provider_limit(a, Some(1));
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *rpm.validation_gate.lock() = Some((entered.clone(), release.clone()));
        let gateway = gw.clone();
        let key = fixture.key.clone();
        let pending = tokio::spawn(async move { execute(&gateway, &key, "rpm-mixed").await });
        tokio::time::timeout(Duration::from_secs(10), entered.notified()).await?;
        // 另一条路由在选中 A/m1 后、发送提交前占用 A 的最后一个名额。
        let competing = execute(gw, &fixture.key, "rpm-a").await;
        release.notify_one();
        assert!(competing?.iter().all(Result::is_ok));
        assert!(pending.await??.iter().all(Result::is_ok));
        assert_eq!(fixture.calls[0].load(Ordering::SeqCst), 1);
        assert_eq!(fixture.calls[1].load(Ordering::SeqCst), 1);
        assert_eq!(rpm.metrics_snapshot()["rpm_reject_total"]["provider"], 1);
        Ok(())
    }

    #[tokio::test]
    async fn account_suspension_between_selection_and_send_blocks_dispatch() -> anyhow::Result<()> {
        use crate::db::models::{AllowanceSuspensionState, ProviderCredentialVersion};
        let fixture = fixture(true).await;
        let rpm = &fixture.gateway.rpm_admission;
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *rpm.validation_gate.lock() = Some((entered.clone(), release.clone()));
        let pending = spawn_root(
            &fixture,
            Default::default(),
            CancellationToken::new(),
            stravia_runtime_contract::Deadline::never(),
        );
        entered.notified().await;
        let store = fixture.gateway.storage.providers();
        let id = &fixture.providers[0];
        let provider = store.get(id).await?.expect("fixture provider");
        let keys = vec!["daily".to_owned()];
        store.replace_guarded_allowance_keys(id, &keys).await?;
        let now = chrono::Utc::now();
        let suspension = AllowanceSuspensionState {
            suspended: true,
            suspended_at: Some(now.to_rfc3339()),
            triggered_keys: keys.clone(),
            earliest_reset_at: None,
            evidence_completed_at: now.timestamp_micros(),
        };
        assert!(
            store
                .write_allowance_suspension(
                    id,
                    ProviderCredentialVersion {
                        provider_revision: provider.revision,
                        oauth_status_version: None
                    },
                    &suspension,
                    &keys
                )
                .await?
        );
        fixture
            .gateway
            .notify_allowance_suspension_changed(id, None);
        release.notify_one();
        assert!(pending.await?.is_err());
        assert_eq!(fixture.calls[0].load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[tokio::test]
    async fn fingerprint_hold_published_during_send_revalidation_prevents_send() {
        let fixture = fixture(false).await;
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let rpm = &fixture.gateway.rpm_admission;
        *rpm.validation_gate.lock() = Some((entered.clone(), release.clone()));
        let pending = spawn_root(
            &fixture,
            Default::default(),
            CancellationToken::new(),
            stravia_runtime_contract::Deadline::never(),
        );
        entered.notified().await;
        rpm.policy.model_routing_holds.store(Arc::new(
            fixture
                .providers
                .iter()
                .map(|id| {
                    (
                        (id.clone(), "upstream-model".to_owned()),
                        crate::gateway::ModelRoutingHoldInfo {
                            kind: crate::gateway::ModelRoutingHoldKind::Temporary,
                            reason: "held".into(),
                            retry_at_unix_ms: None,
                        },
                    )
                })
                .collect(),
        ));
        rpm.targets_changed();
        release.notify_one();
        assert!(pending.await.unwrap().is_err());
        for calls in &fixture.calls {
            assert_eq!(calls.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn published_limit_reduction_or_disable_invalidates_an_inflight_send_snapshot() {
        for disable in [false, true] {
            let fixture = fixture(false).await;
            configure(
                &fixture,
                RpmConfig {
                    total_wait_ms: 0,
                    preferred_wait_ms: 0,
                    destinations: vec![
                        destination(&fixture.providers[0], 2),
                        destination(&fixture.providers[1], 1),
                    ],
                    ..Default::default()
                },
            )
            .await;
            set_thinking_targets(
                &fixture.gateway,
                "rpm-b",
                vec![target(&fixture.providers[1])],
            )
            .await;
            let events = execute(&fixture.gateway, &fixture.key, "rpm-b")
                .await
                .unwrap();
            assert!(events.iter().any(
                |event| matches!(event, Ok(CanonicalEvent::Completed(response))
                    if response.error.is_none() && response.output_texts().eq(["admitted"]))
            ));
            assert_eq!(fixture.calls[1].load(Ordering::SeqCst), 1);
            execute(&fixture.gateway, &fixture.key, "rpm-a")
                .await
                .unwrap();
            assert_eq!(fixture.calls[0].load(Ordering::SeqCst), 1);
            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            *fixture.gateway.rpm_admission.validation_gate.lock() =
                Some((entered.clone(), release.clone()));
            let pending = spawn_root(
                &fixture,
                Default::default(),
                CancellationToken::new(),
                stravia_runtime_contract::Deadline::never(),
            );
            entered.notified().await;
            configure(
                &fixture,
                RpmConfig {
                    preferred_wait_ms: 0,
                    total_wait_ms: 0,
                    destinations: fixture
                        .providers
                        .iter()
                        .map(|id| destination(id, 1))
                        .collect(),
                    ..Default::default()
                },
            )
            .await;
            let mut updated = target(&fixture.providers[0]);
            updated.enabled = !disable;
            set_thinking_targets(
                &fixture.gateway,
                "rpm-a",
                vec![updated, target(&fixture.providers[1])],
            )
            .await;
            release.notify_one();
            let result = pending.await.unwrap();
            assert!(
                result.is_err()
                    || result.as_ref().is_ok_and(|events| {
                        events.iter().any(|event| {
                            event.is_err()
                                || matches!(event, Ok(CanonicalEvent::Completed(response))
                        if response.error.is_some())
                        })
                    }),
                "invalidated send unexpectedly completed successfully"
            );
            assert_eq!(fixture.calls[0].load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_single_attempt_sends_only_one_actual_http_request() {
        let fixture = fixture(false).await;
        configure(
            &fixture,
            RpmConfig {
                destinations: vec![destination(&fixture.providers[0], 2)],
                ..Default::default()
            },
        )
        .await;
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *fixture.gateway.rpm_admission.validation_gate.lock() = Some((entered.clone(), release));
        let (capture, captured) = tokio::sync::oneshot::channel();
        *fixture.gateway.rpm_admission.capture_send.lock() = Some(capture);
        let pending = spawn_root(
            &fixture,
            Default::default(),
            CancellationToken::new(),
            stravia_runtime_contract::Deadline::never(),
        );
        let mut admission = captured.await.unwrap();
        entered.notified().await;
        admission.eligibility.as_mut().unwrap().single_attempt = true;
        let (url, calls) = upstream().await;
        let barrier = Arc::new(tokio::sync::Barrier::new(3));
        let mut competitors = Vec::new();
        for _ in 0..2 {
            let admission = admission.clone();
            let url = url.clone();
            let barrier = barrier.clone();
            competitors.push(tokio::spawn(async move {
                barrier.wait().await;
                if admission.acquire().await.is_ok() {
                    reqwest::Client::new().get(url).send().await.unwrap();
                    true
                } else {
                    false
                }
            }));
        }
        barrier.wait().await;
        let first = competitors.remove(0).await.unwrap();
        let second = competitors.remove(0).await.unwrap();
        assert_ne!(first, second);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // Two legal destination slots do not grant a second single-attempt opportunity.
        assert!(admission.acquire().await.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        admission.reset_unexecuted_send().unwrap();
        admission.acquire().await.unwrap();
        reqwest::Client::new().get(&url).send().await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(admission.acquire().await.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        pending.abort();
        assert!(pending.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn a_window_release_at_the_wait_deadline_cannot_start_a_late_send() {
        let fixture = fixture(true).await;
        configure(
            &fixture,
            RpmConfig {
                destinations: vec![destination(&fixture.providers[0], 1)],
                ..Default::default()
            },
        )
        .await;
        let _clock = Clock::pause();
        execute(&fixture.gateway, &fixture.key, "rpm-a")
            .await
            .unwrap();
        tokio::time::advance(Duration::from_secs(30)).await;
        let queued = spawn_root(
            &fixture,
            Default::default(),
            CancellationToken::new(),
            stravia_runtime_contract::Deadline::never(),
        );
        fixture.gateway.rpm_admission.wait_started.notified().await;
        tokio::time::advance(Duration::from_millis(30_001)).await;
        exhausted(queued.await.unwrap());
        assert_eq!(fixture.calls[0].load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn removing_a_queued_destination_limit_releases_the_waiter() {
        let mut fixture = fixture(false).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let sent = Arc::new(tokio::sync::Notify::new());
        let observed = sent.clone();
        tokio::spawn(async move {
            for index in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                drain_test_http_request(&mut socket).await;
                if index == 1 {
                    observed.notify_one();
                }
                let body = serde_json::json!({"id":"rebound","model":"upstream-model",
                    "choices":[{"index":0,"message":{"role":"assistant","content":"rebound"},
                    "finish_reason":"stop"}]})
                .to_string();
                socket.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
        });
        fixture.providers[0] =
            add_captured_thinking_provider(&fixture.gateway, format!("http://{address}/v1")).await;
        set_thinking_targets(
            &fixture.gateway,
            "rpm-a",
            vec![target(&fixture.providers[0])],
        )
        .await;
        let config = RpmConfig {
            destinations: vec![destination(&fixture.providers[0], 1)],
            ..Default::default()
        };
        configure(&fixture, config.clone()).await;
        let _clock = Clock::pause();
        execute(&fixture.gateway, &fixture.key, "rpm-a")
            .await
            .unwrap();
        let queued = spawn_root(
            &fixture,
            Default::default(),
            CancellationToken::new(),
            stravia_runtime_contract::Deadline::never(),
        );
        fixture.gateway.rpm_admission.wait_started.notified().await;
        configure(
            &fixture,
            RpmConfig {
                destinations: Vec::new(),
                ..config
            },
        )
        .await;
        tokio::select! {
            biased;
            () = sent.notified() => {}
            () = fixture.gateway.rpm_admission.wait_started.notified() => {
                queued.abort();
                panic!("queued request retained its removed destination limit");
            }
        }
        let events = queued.await.unwrap().unwrap();
        assert!(events.iter().any(
            |event| matches!(event, Ok(CanonicalEvent::Completed(response))
            if response.error.is_none() && response.output_texts().eq(["rebound"]))
        ));
    }

    #[tokio::test]
    async fn quota_exhaustion_is_not_rewritten_as_backup_rpm_recovery() {
        let mut fixture = fixture(false).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        tokio::spawn(async move {
            for index in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                drain_test_http_request(&mut socket).await;
                observed.fetch_add(1, Ordering::SeqCst);
                let (status, code) = if index == 0 {
                    (400, "insufficient_quota")
                } else {
                    (503, "overloaded_error")
                };
                let body = serde_json::json!({"error":{"code":code,"message":code}}).to_string();
                socket.write_all(format!("HTTP/1.1 {status} Test\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
        });
        fixture.providers[0] =
            add_captured_thinking_provider(&fixture.gateway, format!("http://{address}/v1")).await;
        let mut primary = target(&fixture.providers[0]);
        primary.priority = Some(10);
        set_thinking_targets(
            &fixture.gateway,
            "rpm-a",
            vec![primary, target(&fixture.providers[1])],
        )
        .await;
        configure(
            &fixture,
            RpmConfig {
                preferred_wait_ms: 0,
                total_wait_ms: 0,
                destinations: vec![destination(&fixture.providers[1], 1)],
                ..Default::default()
            },
        )
        .await;
        execute(&fixture.gateway, &fixture.key, "rpm-b")
            .await
            .unwrap();
        let quota = execute(&fixture.gateway, &fixture.key, "rpm-a")
            .await
            .unwrap_err();
        assert_eq!(quota.upstream_error_kind, Some(AiErrorKind::QuotaExceeded));
        assert!(quota.retry_after_secs.is_none());
        let transient = execute(&fixture.gateway, &fixture.key, "rpm-a")
            .await
            .unwrap_err();
        assert_eq!(transient.code, "target_rpm_exceeded");
        assert!(
            transient
                .retry_after_secs
                .is_some_and(|seconds| seconds > 0 && seconds <= 60)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(fixture.calls[1].load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn upstream_forbidden_switches_target_and_cools_after_the_threshold() {
        let mut fixture = fixture(false).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let denied_calls = Arc::new(AtomicUsize::new(0));
        let observed = denied_calls.clone();
        let denied = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                drain_test_http_request(&mut socket).await;
                observed.fetch_add(1, Ordering::SeqCst);
                let body = serde_json::json!({"error":{
                    "message":"Your Go plan doesn't include API access"}})
                .to_string();
                socket.write_all(format!("HTTP/1.1 403 Forbidden\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
        });
        fixture.providers[0] =
            add_captured_thinking_provider(&fixture.gateway, format!("http://{address}/v1")).await;
        let mut primary = target(&fixture.providers[0]);
        primary.priority = Some(10);
        primary.target_retry_budget = Some(1);
        primary.target_cooldown_ms = Some(120_000);
        set_thinking_targets(
            &fixture.gateway,
            "rpm-a",
            vec![primary, target(&fixture.providers[1])],
        )
        .await;

        for (denied_total, fallback_total) in [(1, 1), (2, 2), (2, 3)] {
            let events = execute(&fixture.gateway, &fixture.key, "rpm-a")
                .await
                .unwrap();
            assert!(events.iter().any(
                |event| matches!(event, Ok(CanonicalEvent::Completed(response))
                    if response.error.is_none() && response.output_texts().eq(["admitted"]))
            ));
            assert_eq!(denied_calls.load(Ordering::SeqCst), denied_total);
            assert_eq!(fixture.calls[1].load(Ordering::SeqCst), fallback_total);
        }
        // 第二次 403 超过重试预算后冷却，第三次请求不再打到被拒绝的 Target。
        denied.abort();
    }

    #[tokio::test]
    async fn transport_redirects_debit_each_real_send_in_the_destination() {
        let mut fixture = fixture(false).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        tokio::spawn(async move {
            for index in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                drain_test_http_request(&mut socket).await;
                observed.fetch_add(1, Ordering::SeqCst);
                let response = if index == 0 {
                    "HTTP/1.1 307 Temporary Redirect\r\nlocation: /v1/redirected\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".into()
                } else {
                    let body = serde_json::json!({"id":"redirected",
                        "object":"chat.completion","model":"upstream-model",
                        "choices":[{"index":0,"message":{"role":"assistant",
                        "content":"redirected"},"finish_reason":"stop"}],
                        "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}})
                    .to_string();
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        fixture.providers[0] =
            add_captured_thinking_provider(&fixture.gateway, format!("http://{address}/v1")).await;
        set_thinking_targets(
            &fixture.gateway,
            "rpm-a",
            vec![target(&fixture.providers[0])],
        )
        .await;
        configure(
            &fixture,
            RpmConfig {
                preferred_wait_ms: 0,
                total_wait_ms: 0,
                destinations: vec![destination(&fixture.providers[0], 2)],
                ..Default::default()
            },
        )
        .await;
        let events = execute(&fixture.gateway, &fixture.key, "rpm-a")
            .await
            .unwrap();
        assert!(
            events.iter().any(
                |event| matches!(event, Ok(CanonicalEvent::Completed(response))
            if response.error.is_none() && response.output_texts().eq(["redirected"]))
            ),
            "{events:?}"
        );
        exhausted(execute(&fixture.gateway, &fixture.key, "rpm-a").await);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn original_target_outside_budget_immediately_uses_an_available_backup() {
        let fixture = fixture(false).await;
        let mut preferred = target(&fixture.providers[0]);
        preferred.priority = Some(10);
        set_thinking_targets(
            &fixture.gateway,
            "rpm-a",
            vec![preferred, target(&fixture.providers[1])],
        )
        .await;
        configure(
            &fixture,
            RpmConfig {
                destinations: vec![destination(&fixture.providers[0], 1)],
                ..Default::default()
            },
        )
        .await;
        let _clock = Clock::pause();
        let root = crate::rpm::RootRequest::default();
        spawn_root(
            &fixture,
            root.clone(),
            CancellationToken::new(),
            stravia_runtime_contract::Deadline::never(),
        )
        .await
        .unwrap()
        .unwrap();
        let waiting = spawn_root(
            &fixture,
            root.clone(),
            CancellationToken::new(),
            stravia_runtime_contract::Deadline::never(),
        );
        // 旧目标还要等 60s，远超 5s 优先预算；必须立即切换且不占用等待位。
        let before = tokio::time::Instant::now();
        tokio::select! {
            biased;
            () = fixture.gateway.rpm_admission.wait_started.notified() => panic!("unreachable preferred target queued"),
            result = waiting => { result.unwrap().unwrap(); }
        }
        assert_eq!(tokio::time::Instant::now(), before);
        assert_eq!(fixture.calls[0].load(Ordering::SeqCst), 1);
        assert_eq!(fixture.calls[1].load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn preferred_and_general_waits_share_thirty_seconds_across_hidden_turns() {
        let fixture = fixture(true).await;
        configure(
            &fixture,
            RpmConfig {
                destinations: vec![destination(&fixture.providers[0], 1)],
                ..Default::default()
            },
        )
        .await;
        let _clock = Clock::pause();
        let root = crate::rpm::RootRequest::default();
        spawn_root(
            &fixture,
            root.clone(),
            CancellationToken::new(),
            stravia_runtime_contract::Deadline::never(),
        )
        .await
        .unwrap()
        .unwrap();
        // 让唯一目的地恰好在优先预算内恢复；下一隐藏轮次只能再等 25s。
        tokio::time::advance(Duration::from_secs(55)).await;
        let waiting = spawn_root(
            &fixture,
            root.clone(),
            CancellationToken::new(),
            stravia_runtime_contract::Deadline::never(),
        );
        fixture.gateway.rpm_admission.wait_started.notified().await;
        tokio::time::advance(Duration::from_millis(4_999)).await;
        assert!(!waiting.is_finished());
        assert_eq!(fixture.calls[0].load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_millis(2)).await;
        waiting.await.unwrap().unwrap();
        assert_eq!(
            fixture.gateway.rpm_admission.metrics_snapshot()["affiliated_routing_total"]["wait"],
            1
        );
        let waiting = spawn_root(
            &fixture,
            root.clone(),
            CancellationToken::new(),
            stravia_runtime_contract::Deadline::never(),
        );
        fixture.gateway.rpm_admission.wait_started.notified().await;
        tokio::time::advance(Duration::from_millis(24_998)).await;
        assert!(!waiting.is_finished());
        assert_eq!(fixture.calls[0].load(Ordering::SeqCst), 2);
        tokio::time::advance(Duration::from_millis(2)).await;
        exhausted(waiting.await.unwrap());
        let before = tokio::time::Instant::now();
        exhausted(
            spawn_root(
                &fixture,
                root,
                CancellationToken::new(),
                stravia_runtime_contract::Deadline::never(),
            )
            .await
            .unwrap(),
        );
        assert_eq!(tokio::time::Instant::now(), before);
        assert_eq!(fixture.calls[0].load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn parallel_hidden_waits_share_wall_time_and_one_queue_position() {
        let fixture = fixture(true).await;
        configure(
            &fixture,
            RpmConfig {
                preferred_wait_ms: 0,
                queue_capacity: 1,
                destinations: vec![destination(&fixture.providers[0], 1)],
                ..Default::default()
            },
        )
        .await;
        let _clock = Clock::pause();
        execute(&fixture.gateway, &fixture.key, "rpm-a")
            .await
            .unwrap();
        let root = crate::rpm::RootRequest::default();
        let cancellation = CancellationToken::new();
        let first = spawn_root(
            &fixture,
            root.clone(),
            cancellation.clone(),
            stravia_runtime_contract::Deadline::never(),
        );
        fixture.gateway.rpm_admission.wait_started.notified().await;
        let second = spawn_root(
            &fixture,
            root.clone(),
            cancellation.clone(),
            stravia_runtime_contract::Deadline::never(),
        );
        fixture.gateway.rpm_admission.wait_started.notified().await;
        tokio::time::advance(Duration::from_secs(10)).await;
        cancellation.cancel();
        for result in [first.await.unwrap(), second.await.unwrap()] {
            assert!(matches!(result, Err(ModelTurnError { code, .. }) if code == "cancelled"));
        }
        let remaining = spawn_root(
            &fixture,
            root,
            CancellationToken::new(),
            stravia_runtime_contract::Deadline::never(),
        );
        fixture.gateway.rpm_admission.wait_started.notified().await;
        tokio::time::advance(Duration::from_millis(19_999)).await;
        assert!(!remaining.is_finished());
        tokio::time::advance(Duration::from_millis(2)).await;
        exhausted(remaining.await.unwrap());
        assert_eq!(fixture.calls[0].load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn default_queue_allows_128_waiters_in_addition_to_an_active_stream() {
        let mut fixture = fixture(false).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let release = Arc::new(tokio::sync::Notify::new());
        let finish = release.clone();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            drain_test_http_request(&mut socket).await;
            let first = serde_json::json!({"id":"queue-stream","model":"upstream-model",
                "choices":[{"index":0,"delta":{"role":"assistant","content":"active"},
                "finish_reason":null}]})
            .to_string();
            socket.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: {first}\n\n").as_bytes()).await.unwrap();
            finish.notified().await;
            socket.write_all(b"data: [DONE]\n\n").await.unwrap();
        });
        fixture.providers[0] =
            add_captured_thinking_provider(&fixture.gateway, format!("http://{address}/v1")).await;
        set_thinking_targets(
            &fixture.gateway,
            "rpm-a",
            vec![target(&fixture.providers[0])],
        )
        .await;
        configure(
            &fixture,
            RpmConfig {
                destinations: vec![destination(&fixture.providers[0], 1)],
                ..Default::default()
            },
        )
        .await;
        let _clock = Clock::pause();
        let mut request = AiRequest::new("rpm-a", Vec::new());
        request.stream.enabled = true;
        let mut active = fixture
            .gateway
            .model_turn
            .execute(
                TurnInput::new(Principal::new(fixture.key.clone()), request).with_execution(
                    CancellationToken::new(),
                    stravia_runtime_contract::Deadline::never(),
                ),
            )
            .await
            .unwrap();
        loop {
            if matches!(active.output.next().await.unwrap().unwrap(),
                CanonicalEvent::Delta(AiStreamDelta::TextDelta(text)) if text == "active")
            {
                break;
            }
        }
        let completion = tokio::spawn(async move { active.output.collect::<Vec<_>>().await });
        let cancellation = CancellationToken::new();
        let mut waiters = Vec::with_capacity(128);
        for _ in 0..128 {
            waiters.push(spawn_root(
                &fixture,
                Default::default(),
                cancellation.clone(),
                stravia_runtime_contract::Deadline::never(),
            ));
            fixture.gateway.rpm_admission.wait_started.notified().await;
        }
        assert!(!completion.is_finished());
        let overflow = spawn_root(
            &fixture,
            Default::default(),
            CancellationToken::new(),
            stravia_runtime_contract::Deadline::never(),
        )
        .await
        .unwrap();
        assert!(
            matches!(overflow, Err(ModelTurnError { code, .. }) if code == "target_rpm_queue_full")
        );
        cancellation.cancel();
        for waiter in waiters {
            assert!(
                matches!(waiter.await.unwrap(), Err(ModelTurnError { code, .. }) if code == "cancelled")
            );
        }
        release.notify_one();
        assert!(
            completion
                .await
                .unwrap()
                .into_iter()
                .all(|event| event.is_ok())
        );
        let cancellation = CancellationToken::new();
        let reused = spawn_root(
            &fixture,
            Default::default(),
            cancellation.clone(),
            stravia_runtime_contract::Deadline::never(),
        );
        fixture.gateway.rpm_admission.wait_started.notified().await;
        cancellation.cancel();
        assert!(
            matches!(reused.await.unwrap(), Err(ModelTurnError { code, .. }) if code == "cancelled")
        );
    }

    #[tokio::test]
    async fn queue_capacity_cancel_and_deadline_release_waiters_without_late_sends() {
        let fixture = fixture(true).await;
        configure(
            &fixture,
            RpmConfig {
                queue_capacity: 1,
                destinations: vec![destination(&fixture.providers[0], 1)],
                ..Default::default()
            },
        )
        .await;
        let _clock = Clock::pause();
        execute(&fixture.gateway, &fixture.key, "rpm-a")
            .await
            .unwrap();
        let cancellation = CancellationToken::new();
        let first = spawn_root(
            &fixture,
            Default::default(),
            cancellation.clone(),
            stravia_runtime_contract::Deadline::never(),
        );
        fixture.gateway.rpm_admission.wait_started.notified().await;
        let rejected = execute(&fixture.gateway, &fixture.key, "rpm-b").await;
        assert!(
            matches!(rejected, Err(ModelTurnError { code, .. }) if code == "target_rpm_queue_full")
        );
        cancellation.cancel();
        let cancelled = first.await.unwrap();
        assert!(matches!(cancelled, Err(ModelTurnError { code, .. }) if code == "cancelled"));
        let deadline = stravia_runtime_contract::Deadline::never();
        let second = spawn_root(
            &fixture,
            Default::default(),
            CancellationToken::new(),
            deadline.clone(),
        );
        fixture.gateway.rpm_admission.wait_started.notified().await;
        deadline.reset(std::time::Instant::now() - Duration::from_secs(1));
        let expired = second.await.unwrap();
        assert!(matches!(expired, Err(ModelTurnError { code, .. }) if code == "deadline_exceeded"));
        // 两种终态都回收队列名额；预算耗尽后不迟到发送，离窗后新请求才能获准。
        let third = spawn_root(
            &fixture,
            Default::default(),
            CancellationToken::new(),
            stravia_runtime_contract::Deadline::never(),
        );
        fixture.gateway.rpm_admission.wait_started.notified().await;
        assert_eq!(fixture.calls[0].load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_millis(30_001)).await;
        exhausted(third.await.unwrap());
        assert_eq!(fixture.calls[0].load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_millis(29_999)).await;
        execute(&fixture.gateway, &fixture.key, "rpm-a")
            .await
            .unwrap();
        assert_eq!(fixture.calls[0].load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn destination_gcra_is_shared_across_routes_and_refills_at_exact_intervals() {
        let fixture = fixture(true).await;
        configure(
            &fixture,
            RpmConfig {
                preferred_wait_ms: 0,
                total_wait_ms: 0,
                destinations: vec![destination(&fixture.providers[0], 2)],
                ..Default::default()
            },
        )
        .await;
        let _clock = Clock::pause();
        execute(&fixture.gateway, &fixture.key, "rpm-a")
            .await
            .unwrap();
        tokio::time::advance(Duration::from_secs(20)).await;
        execute(&fixture.gateway, &fixture.key, "rpm-b")
            .await
            .unwrap();
        // 两个请求在 t=0、20s 提交；2 RPM 每 30 秒恢复一个发送机会。
        tokio::time::advance(Duration::from_millis(9_999)).await;
        exhausted(execute(&fixture.gateway, &fixture.key, "rpm-a").await);
        assert_eq!(fixture.calls[0].load(Ordering::SeqCst), 2);
        tokio::time::advance(Duration::from_millis(1)).await;
        execute(&fixture.gateway, &fixture.key, "rpm-b")
            .await
            .unwrap();
        tokio::time::advance(Duration::from_millis(29_999)).await;
        exhausted(execute(&fixture.gateway, &fixture.key, "rpm-a").await);
        assert_eq!(fixture.calls[0].load(Ordering::SeqCst), 3);
        tokio::time::advance(Duration::from_millis(1)).await;
        execute(&fixture.gateway, &fixture.key, "rpm-a")
            .await
            .unwrap();
        assert_eq!(fixture.calls[0].load(Ordering::SeqCst), 4);
        assert_eq!(fixture.calls[1].load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn simultaneous_sends_share_one_atomic_destination_allowance() {
        let fixture = fixture(true).await;
        configure(
            &fixture,
            RpmConfig {
                preferred_wait_ms: 0,
                total_wait_ms: 0,
                // 30 RPM 的突发容量是 3；仍须在并发竞争中准确放行 3 个。
                destinations: vec![destination(&fixture.providers[0], 30)],
                ..Default::default()
            },
        )
        .await;
        let _clock = Clock::pause();
        let requests = (0..12).map(|index| {
            execute(
                &fixture.gateway,
                &fixture.key,
                if index % 2 == 0 { "rpm-a" } else { "rpm-b" },
            )
        });
        let results = futures::future::join_all(requests).await;
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 3);
        for result in results.into_iter().filter(Result::is_err) {
            exhausted(result);
        }
        assert_eq!(fixture.calls[0].load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn different_providers_have_independent_destination_capacity() {
        let fixture = fixture(false).await;
        configure(
            &fixture,
            RpmConfig {
                preferred_wait_ms: 0,
                total_wait_ms: 0,
                destinations: fixture
                    .providers
                    .iter()
                    .map(|id| destination(id, 1))
                    .collect(),
                ..Default::default()
            },
        )
        .await;
        let _clock = Clock::pause();
        for (model, provider) in ["rpm-a", "rpm-b"].into_iter().zip(&fixture.providers) {
            set_thinking_targets(&fixture.gateway, model, vec![target(provider)]).await;
        }
        execute(&fixture.gateway, &fixture.key, "rpm-a")
            .await
            .unwrap();
        exhausted(execute(&fixture.gateway, &fixture.key, "rpm-a").await);
        execute(&fixture.gateway, &fixture.key, "rpm-b")
            .await
            .unwrap();
        exhausted(execute(&fixture.gateway, &fixture.key, "rpm-b").await);
        configure(
            &fixture,
            RpmConfig {
                preferred_wait_ms: 0,
                total_wait_ms: 0,
                destinations: fixture
                    .providers
                    .iter()
                    .map(|id| destination(id, 1))
                    .collect(),
                ..Default::default()
            },
        )
        .await;
        for (model, provider) in ["rpm-a", "rpm-b"].into_iter().zip(&fixture.providers) {
            set_thinking_targets(&fixture.gateway, model, vec![target(provider)]).await;
            exhausted(execute(&fixture.gateway, &fixture.key, model).await);
        }
        assert_eq!(fixture.calls[0].load(Ordering::SeqCst), 1);
        assert_eq!(fixture.calls[1].load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn execute_tools_without_model_capability_declarations() {
    let (base_url, calls) = serve_openai_response(serde_json::json!({
        "id": "chatcmpl-tool",
        "object": "chat.completion",
        "created": 1,
        "model": "upstream-model",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": null, "tool_calls": [{
                "id": "call-lookup",
                "type": "function",
                "function": {"name": "lookup", "arguments": "{\"query\":\"local\"}"}
            }]},
            "finish_reason": "tool_calls"
        }]
    }))
    .await;
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let gateway = Gateway::new(GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .expect("Gateway");
    let admin = gateway.admin();
    let provider = admin
        .create_provider(CreateProvider {
            name: Some("No tools".into()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".into(),
                channel: "default".into(),
                protocol: Some("openai-compatible".into()),
                base_url,
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::ApiKey {
                value: "test-provider-key".into(),
            },
            vendor_options: Default::default(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await
        .expect("Provider");
    add_test_provider_model(&gateway, &provider.id).await;
    admin
        .create_model(CreateRoute {
            purpose: crate::db::models::RoutePurpose::Inference,
            model_id: "no-tools-model".into(),
            display_name: None,
            balance: None,
            targets: vec![CreateTarget {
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
            default_thinking_level: None,
            billing: None,
        })
        .await
        .expect("Model");
    let key = admin
        .create_api_key(crate::db::models::CreateApiKey {
            project_id: None,
            key: None,
            name: "No tools key".into(),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: false,
            spend_reset_policy: None,
            spend_limit: None,
        })
        .await
        .expect("API key");
    let mut request = AiRequest::new("no-tools-model", Vec::new());
    request.tools = Some(vec![stravia_runtime_contract::protocol::ir::ToolSpec {
        name: "lookup".into(),
        description: None,
        parameters: serde_json::json!({"type": "object"}),
        strict: None,
        defer_loading: None,
    }]);

    let turn = gateway
        .model_turn
        .execute(TurnInput::new(Principal::new(key.id), request))
        .await
        .expect("protocol-supported tools must reach the provider");
    let events = turn.output.collect::<Vec<_>>().await;
    let Some(Ok(CanonicalEvent::Completed(response))) = events.last() else {
        panic!("expected completed tool response: {events:?}");
    };
    let tool = response
        .tool_calls()
        .next()
        .expect("returned function call");
    assert_eq!(tool.id, "call-lookup");
    assert_eq!(tool.name, "lookup");
    assert_eq!(tool.arguments, "{\"query\":\"local\"}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn execute_omits_previous_response_id_when_lookup_misses() {
    let (_data_dir, gateway, captured, key) =
        gateway_with_captured_protocol("lookup-miss-model", true, "ok", None, "open-responses")
            .await;
    let executor = LiveModelTurnExecutor::new(
        gateway.clone(),
        crate::router::continuation::ScriptedContinuation::miss(),
    );
    let mut request = AiRequest::new(
        "lookup-miss-model",
        vec![
            stravia_runtime_contract::protocol::ir::AiItem::output_text("prior answer"),
            stravia_runtime_contract::protocol::ir::AiItem {
                role: stravia_runtime_contract::protocol::ir::Role::User,
                content: stravia_runtime_contract::protocol::ir::MessageContent::Text(
                    "follow-up".to_owned().into(),
                ),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            },
        ],
    );
    crate::router::stamp_previous_response_id(&mut request, "stravia-parent");

    let turn = executor
        .execute(TurnInput::new(Principal::new(key.id), request))
        .await
        .expect("missed continuation still executes");
    let events = turn.output.collect::<Vec<_>>().await;
    assert!(matches!(
        events.last(),
        Some(Ok(CanonicalEvent::Completed(response))) if response.id == "resp-capture"
    ));
    let (head, body) = captured_http(&captured.lock());

    assert!(head.starts_with("POST /v1/responses "));
    assert!(body.get("previous_response_id").is_none());
    assert_eq!(body["input"].as_array().map(Vec::len), Some(2));
    assert_eq!(body["input"][0]["content"][0]["text"], "prior answer");
    assert_eq!(body["input"][1]["content"][0]["text"], "follow-up");
}

#[tokio::test]
async fn execute_sends_previous_response_id_when_lookup_hits() {
    let (_data_dir, gateway, captured, key) =
        gateway_with_captured_protocol("lookup-hit-model", true, "ok", None, "open-responses")
            .await;
    let executor = LiveModelTurnExecutor::new(
        gateway.clone(),
        crate::router::continuation::ScriptedContinuation::hit("upstream-resp-1"),
    );
    let mut request = AiRequest::new("lookup-hit-model", Vec::new());
    crate::router::stamp_previous_response_id(&mut request, "stravia-parent");

    let turn = executor
        .execute(TurnInput::new(Principal::new(key.id), request))
        .await
        .expect("hit continuation executes");
    let events = turn.output.collect::<Vec<_>>().await;
    assert!(matches!(
        events.last(),
        Some(Ok(CanonicalEvent::Completed(response))) if response.id == "resp-capture"
    ));
    let (head, body) = captured_http(&captured.lock());

    assert!(head.starts_with("POST /v1/responses "));
    assert_eq!(
        body.get("previous_response_id")
            .and_then(|value| value.as_str()),
        Some("upstream-resp-1")
    );
}

#[tokio::test]
async fn execute_does_not_send_responses_continuation_to_chat_target() {
    let (_data_dir, gateway, captured, key) =
        gateway_with_captured_model("chat-continuation-model", true).await;
    let executor = LiveModelTurnExecutor::new(
        gateway,
        crate::router::continuation::ScriptedContinuation::hit("upstream-resp-1"),
    );
    let mut request = AiRequest::new("chat-continuation-model", Vec::new());
    crate::router::stamp_previous_response_id(&mut request, "stravia-parent");

    let turn = executor
        .execute(TurnInput::new(Principal::new(key.id), request))
        .await
        .expect("Chat target executes without Responses-only controls");
    let events = turn.output.collect::<Vec<_>>().await;
    assert!(matches!(
        events.last(),
        Some(Ok(CanonicalEvent::Completed(response))) if response.id == "chatcmpl-capture"
    ));
    let (head, body) = captured_http(&captured.lock());
    assert!(head.starts_with("POST /v1/chat/completions "));
    assert!(body.get("previous_response_id").is_none());
}

#[tokio::test]
async fn execute_ignores_unlisted_extra_headers_without_overriding_authorization() {
    let (_data_dir, gateway, captured, key) =
        gateway_with_captured_model("header-model", true).await;
    let mut extra_headers = HeaderMap::new();
    extra_headers.insert("openai-beta", HeaderValue::from_static("responses=v1"));
    extra_headers.insert(
        "authorization",
        HeaderValue::from_static("Bearer attacker-key"),
    );

    let turn = gateway
        .model_turn
        .execute(
            TurnInput::new(
                Principal::new(key.id),
                AiRequest::new("header-model", Vec::new()),
            )
            .with_extra_headers(extra_headers),
        )
        .await
        .expect("extra-header Model Turn");
    let _ = turn.output.collect::<Vec<_>>().await;
    let (head, _) = captured_http(&captured.lock());
    let head = head.to_ascii_lowercase();

    assert!(!head.contains("openai-beta: responses=v1"));
    assert!(head.contains("authorization: bearer test-provider-key"));
    assert!(!head.contains("attacker-key"));
}

fn restricted_thinking_map(levels: &[ThinkingLevel]) -> Vec<crate::thinking::ThinkingLevelMapping> {
    ThinkingLevel::ALL
        .into_iter()
        .map(|level| crate::thinking::ThinkingLevelMapping {
            level,
            control: if levels.contains(&level) {
                stravia_runtime_contract::thinking::TargetThinkingControl::Effort {
                    value: level.as_str().into(),
                }
            } else {
                stravia_runtime_contract::thinking::TargetThinkingControl::Hidden
            },
            source: crate::thinking::ThinkingMappingSource::Overridden,
        })
        .collect()
}

fn thinking_target(provider_id: &str, levels: &[ThinkingLevel], priority: i32) -> CreateTarget {
    CreateTarget {
        provider_id: provider_id.into(),
        worker_id: None,
        worker_engine_id: None,
        model: "upstream-model".into(),
        enabled: true,
        priority: Some(priority),
        first_token_timeout_ms: None,
        target_retry_budget: Some(0),
        target_cooldown_ms: None,
        max_queue_wait_ms: None,
        config_mode: None,
        thinking_level_map: restricted_thinking_map(levels),
    }
}

async fn set_thinking_targets(gateway: &Gateway, model: &str, targets: Vec<CreateTarget>) {
    gateway
        .admin()
        .update_model(
            model,
            crate::db::models::UpdateRoute {
                targets: Some(targets),
                ..Default::default()
            },
        )
        .await
        .expect("update thinking Targets");
}

async fn add_captured_thinking_provider(gateway: &Gateway, base_url: String) -> String {
    let provider = gateway
        .admin()
        .create_provider(CreateProvider {
            name: Some(format!("Second capture {base_url}")),
            source: ProviderSourceInput::Custom {
                vendor: "custom".into(),
                channel: "default".into(),
                protocol: Some("openai-compatible".into()),
                base_url,
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::ApiKey {
                value: "test-provider-key".into(),
            },
            vendor_options: Default::default(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await
        .expect("second Provider");
    add_test_provider_model(gateway, &provider.id).await;
    provider.id
}

#[tokio::test]
async fn protocol_selection_failure_records_the_pinned_plugin_before_execution()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..Default::default()
    })
    .await?;
    let provider_id = add_captured_thinking_provider(&gateway, "http://127.0.0.1:1".into()).await;
    let mut context = crate::plugin::VendorCallContext::new(
        CancellationToken::new(),
        Deadline::fixed(Instant::now() + Duration::from_secs(30)),
    );
    let mut execution = gateway
        .prepare_vendor_execution(
            &provider_id,
            Some("upstream-model"),
            stravia_vendor_sdk::Operation::Infer,
            &context,
        )
        .await?;
    let pinned = execution.pinned_component();
    let op = gateway.start_platform_op("provider_connection_check", None, None);
    context.operation_sink = Some(Arc::new(op.clone()));
    context.deadline = Deadline::fixed(Instant::now());
    let error = gateway
        .select_vendor_protocol(
            &mut execution,
            &AiRequest::new("upstream-model", Vec::new()),
            &context,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<stravia_vendor_runtime::RuntimeError>(),
        Some(stravia_vendor_runtime::RuntimeError::DeadlineExceeded)
    ));
    op.finish_error("selection_failed", "protocol selection failed", None, false)
        .await;
    let detail = gateway
        .observation
        .flight_recorder()
        .get_platform_error(op.op_id())
        .unwrap();
    assert_eq!(
        detail.runtime_snapshot.provider_id.as_ref(),
        Some(&provider_id)
    );
    assert_eq!(
        detail.runtime_snapshot.plugin_digest.as_deref(),
        Some(pinned.identity())
    );
    assert_eq!(
        detail.runtime_snapshot.plugin_version.unwrap(),
        pinned.descriptor().version.to_string()
    );
    drop(execution);
    gateway.shutdown().await;
    Ok(())
}

async fn set_thinking_metadata(gateway: &Gateway, provider_id: &str, efforts: Option<&[&str]>) {
    let detail = gateway
        .admin()
        .get_provider_model(provider_id, "upstream-model")
        .await
        .expect("Provider Model");
    let changes = efforts
        .map(|efforts| {
            std::collections::BTreeMap::from([(
                "reasoning_efforts".to_string(),
                serde_json::json!(efforts),
            )])
        })
        .unwrap_or_default();
    gateway
        .admin()
        .update_provider_model(
            provider_id,
            "upstream-model",
            crate::provider_models::UpdateProviderModel {
                revision: detail.revision,
                changes,
            },
        )
        .await
        .expect("update declared reasoning efforts");
}

async fn captured_reasoning_effort(
    gateway: &crate::Gateway,
    captured: &Arc<Mutex<Vec<u8>>>,
    key_id: &str,
    model: &str,
    request: AiRequest,
) -> serde_json::Value {
    let turn = gateway
        .model_turn
        .execute(TurnInput::new(Principal::new(key_id.to_owned()), request))
        .await
        .unwrap_or_else(|error| panic!("Model Turn for {model}: {error}"));
    let events = turn.output.collect::<Vec<_>>().await;
    assert!(
        events.iter().any(|event| matches!(
            event,
            Ok(CanonicalEvent::Completed(response)) if response.error.is_none()
        )),
        "Model Turn must complete successfully: {events:?}"
    );
    let (_, body) = captured_http(&captured.lock());
    body
}

#[tokio::test]
async fn route_default_thinking_level_applies_when_reasoning_is_unspecified() {
    let (_data_dir, gateway, captured, key) = gateway_with_captured_thinking(
        "default-thinking-model",
        true,
        "ok",
        Some(ThinkingLevel::High),
    )
    .await;

    let body = captured_reasoning_effort(
        &gateway,
        &captured,
        &key.id,
        "default-thinking-model",
        AiRequest::new("default-thinking-model", Vec::new()),
    )
    .await;

    assert_eq!(
        body.get("reasoning_effort")
            .and_then(|value| value.as_str()),
        Some("high")
    );
}

#[tokio::test]
async fn route_default_thinking_level_yields_to_explicit_client_level() {
    let (_data_dir, gateway, captured, key) = gateway_with_captured_thinking(
        "explicit-thinking-model",
        true,
        "ok",
        Some(ThinkingLevel::High),
    )
    .await;
    let mut request = AiRequest::new("explicit-thinking-model", Vec::new());
    request.reasoning.level = Some(ThinkingLevel::Low);

    let body = captured_reasoning_effort(
        &gateway,
        &captured,
        &key.id,
        "explicit-thinking-model",
        request,
    )
    .await;

    assert_eq!(
        body.get("reasoning_effort")
            .and_then(|value| value.as_str()),
        Some("low")
    );
}

#[tokio::test]
async fn route_default_thinking_level_yields_to_other_reasoning_directives() {
    let (_data_dir, gateway, captured, key) = gateway_with_captured_thinking(
        "directive-thinking-model",
        true,
        "ok",
        Some(ThinkingLevel::High),
    )
    .await;
    let mut request = AiRequest::new("directive-thinking-model", Vec::new());
    request.reasoning.summary =
        Some(stravia_runtime_contract::protocol::ir::ReasoningSummary::Detailed);

    let body = captured_reasoning_effort(
        &gateway,
        &captured,
        &key.id,
        "directive-thinking-model",
        request,
    )
    .await;

    assert!(
        body.get("reasoning_effort").is_none(),
        "a client-side reasoning directive without level must not trigger the Route default"
    );

    for reset in [
        stravia_runtime_contract::protocol::ir::ParameterReset::Reasoning,
        stravia_runtime_contract::protocol::ir::ParameterReset::ReasoningLevel,
    ] {
        let (_data_dir, gateway, captured, key) = gateway_with_captured_thinking(
            "directive-thinking-model",
            true,
            "ok",
            Some(ThinkingLevel::High),
        )
        .await;
        let mut reset_request = AiRequest::new("directive-thinking-model", Vec::new());
        reset_request.parameters.reset(reset);
        let body = captured_reasoning_effort(
            &gateway,
            &captured,
            &key.id,
            "directive-thinking-model",
            reset_request,
        )
        .await;
        assert!(
            body.get("reasoning_effort").is_none(),
            "an explicit reasoning reset ({reset:?}) must not trigger the Route default"
        );
    }
}

#[tokio::test]
async fn route_default_thinking_level_clamps_to_the_nearest_supported_level() {
    let (_data_dir, gateway, captured, key) = gateway_with_captured_thinking(
        "clamped-thinking-model",
        true,
        "ok",
        Some(ThinkingLevel::Xhigh),
    )
    .await;

    let body = captured_reasoning_effort(
        &gateway,
        &captured,
        &key.id,
        "clamped-thinking-model",
        AiRequest::new("clamped-thinking-model", Vec::new()),
    )
    .await;

    assert_eq!(
        body.get("reasoning_effort")
            .and_then(|value| value.as_str()),
        Some("high")
    );
}

#[tokio::test]
async fn target_thinking_uses_selected_mapping_instead_of_route_intersection() {
    // 没有共同档位、共同档位低于请求：都应使用选中 Target 自己的映射。
    for (first_levels, second_levels, requested, expected) in [
        (
            vec![ThinkingLevel::Low],
            vec![ThinkingLevel::High],
            ThinkingLevel::Low,
            "low",
        ),
        (
            vec![ThinkingLevel::Low, ThinkingLevel::High],
            vec![ThinkingLevel::Low],
            ThinkingLevel::High,
            "high",
        ),
    ] {
        let (_data_dir, gateway, first_capture, key) =
            gateway_with_captured_thinking("target-thinking-model", true, "ok", None).await;
        let first_provider = gateway
            .admin()
            .get_model("target-thinking-model")
            .await
            .expect("Route")
            .targets[0]
            .provider_id()
            .unwrap()
            .to_string();
        let (second_url, second_capture) = serve_openai_capture_text("ok").await;
        let second_provider = add_captured_thinking_provider(&gateway, second_url).await;
        set_thinking_targets(
            &gateway,
            "target-thinking-model",
            vec![
                thinking_target(&first_provider, &first_levels, 20),
                thinking_target(&second_provider, &second_levels, 10),
            ],
        )
        .await;
        let mut request = AiRequest::new("target-thinking-model", Vec::new());
        request.reasoning.level = Some(requested);
        let body = captured_reasoning_effort(
            &gateway,
            &first_capture,
            &key.id,
            "target-thinking-model",
            request,
        )
        .await;
        assert_eq!(body["reasoning_effort"], expected, "request {requested:?}");
        assert!(
            second_capture.lock().is_empty(),
            "unselected Target must not receive an upstream request"
        );
    }
}

#[tokio::test]
async fn target_thinking_prefers_upward_then_falls_back_downward() {
    for (requested, expected) in [
        (ThinkingLevel::Medium, "high"),
        (ThinkingLevel::Xhigh, "high"),
    ] {
        let (_data_dir, gateway, captured, key) =
            gateway_with_captured_thinking("nearest-thinking-model", true, "ok", None).await;
        let provider = gateway
            .admin()
            .get_model("nearest-thinking-model")
            .await
            .expect("Route")
            .targets[0]
            .provider_id()
            .unwrap()
            .to_string();
        set_thinking_targets(
            &gateway,
            "nearest-thinking-model",
            vec![thinking_target(
                &provider,
                &[ThinkingLevel::Low, ThinkingLevel::High],
                10,
            )],
        )
        .await;
        let mut request = AiRequest::new("nearest-thinking-model", Vec::new());
        request.reasoning.level = Some(requested);
        let body = captured_reasoning_effort(
            &gateway,
            &captured,
            &key.id,
            "nearest-thinking-model",
            request,
        )
        .await;
        assert_eq!(body["reasoning_effort"], expected, "request {requested:?}");
    }
}

#[tokio::test]
async fn target_thinking_filters_model_efforts_before_selecting_nearest_mapping() {
    for (declared, requested, expected) in [
        (vec!["low", "high"], ThinkingLevel::Medium, "high"),
        (vec!["low"], ThinkingLevel::Medium, "low"),
    ] {
        let model = "model-effort-whitelist";
        let (_directory, gateway, captured, key) =
            gateway_with_captured_thinking(model, true, "ok", None).await;
        let provider = gateway.admin().get_model(model).await.unwrap().targets[0]
            .provider_id()
            .unwrap()
            .to_owned();
        set_thinking_metadata(&gateway, &provider, Some(&declared)).await;
        // 持久映射刻意保留 Medium：运行时模型授权比管理面的协议可写性校验更严格。
        set_thinking_targets(
            &gateway,
            model,
            vec![thinking_target(
                &provider,
                &[
                    ThinkingLevel::Low,
                    ThinkingLevel::Medium,
                    ThinkingLevel::High,
                ],
                10,
            )],
        )
        .await;
        let mut request = AiRequest::new(model, Vec::new());
        request.reasoning.level = Some(requested);
        let body = captured_reasoning_effort(&gateway, &captured, &key.id, model, request).await;
        assert_eq!(body["reasoning_effort"], expected, "{declared:?}");
    }
}

#[tokio::test]
async fn target_thinking_distinguishes_unknown_efforts_from_explicit_empty_support() {
    for (declared, expected) in [(None, Some("high")), (Some(&[][..]), None)] {
        let model = "model-effort-three-state";
        let (_directory, gateway, captured, key) =
            gateway_with_captured_protocol(model, true, "ok", None, "open-responses").await;
        let provider = gateway.admin().get_model(model).await.unwrap().targets[0]
            .provider_id()
            .unwrap()
            .to_owned();
        set_thinking_metadata(&gateway, &provider, declared).await;
        set_thinking_targets(
            &gateway,
            model,
            vec![thinking_target(&provider, &[ThinkingLevel::High], 10)],
        )
        .await;
        let request = stravia_protocol_codec::codec::open_responses::decoder::ResponsesDecoder
            .decode_request(serde_json::json!({
                "model": model,
                "input": "Keep the model default when effort is unavailable",
                "reasoning": {"effort": "high", "summary": "auto"}
            }))
            .expect("decode reasoning request");
        let body = captured_reasoning_effort(&gateway, &captured, &key.id, model, request).await;
        assert_eq!(body["reasoning"]["effort"].as_str(), expected);
        assert_eq!(
            body["reasoning"]["summary"], "auto",
            "dropping unavailable effort must preserve other reasoning directives"
        );
    }
}

#[tokio::test]
async fn target_thinking_sends_model_declared_future_native_effort() {
    let model = "future-native-effort";
    let (_directory, gateway, captured, key) =
        gateway_with_captured_protocol(model, true, "ok", None, "anthropic-messages").await;
    let provider = gateway.admin().get_model(model).await.unwrap().targets[0]
        .provider_id()
        .unwrap()
        .to_owned();
    set_thinking_metadata(&gateway, &provider, Some(&["future-native"])).await;
    let mut target = thinking_target(&provider, &[ThinkingLevel::High], 10);
    target
        .thinking_level_map
        .iter_mut()
        .find(|row| row.level == ThinkingLevel::High)
        .unwrap()
        .control = stravia_runtime_contract::thinking::TargetThinkingControl::Effort {
        value: "future-native".into(),
    };
    set_thinking_targets(&gateway, model, vec![target]).await;
    let mut request = AiRequest::new(model, Vec::new());
    request.reasoning.level = Some(ThinkingLevel::High);
    let body = captured_reasoning_effort(&gateway, &captured, &key.id, model, request).await;
    assert_eq!(body["thinking"]["type"], "adaptive");
    assert_eq!(body["output_config"]["effort"], "future-native");
}

#[tokio::test]
async fn target_thinking_failover_restarts_from_original_level() {
    let (_data_dir, gateway, captured, key) =
        gateway_with_captured_thinking("failover-thinking-model", true, "ok", None).await;
    let success_provider = gateway
        .admin()
        .get_model("failover-thinking-model")
        .await
        .expect("Route")
        .targets[0]
        .provider_id()
        .unwrap()
        .to_string();
    let (failure_url, failure_calls) = serve_openai_status(
        429,
        serde_json::json!({
            "error": {"message": "quota exhausted", "type": "insufficient_quota"}
        }),
    )
    .await;
    let failure_provider = add_captured_thinking_provider(&gateway, failure_url).await;
    set_thinking_targets(
        &gateway,
        "failover-thinking-model",
        vec![
            thinking_target(&failure_provider, &[ThinkingLevel::Low], 20),
            thinking_target(
                &success_provider,
                &[ThinkingLevel::Low, ThinkingLevel::High],
                10,
            ),
        ],
    )
    .await;
    let mut request = AiRequest::new("failover-thinking-model", Vec::new());
    request.reasoning.level = Some(ThinkingLevel::High);
    let body = captured_reasoning_effort(
        &gateway,
        &captured,
        &key.id,
        "failover-thinking-model",
        request,
    )
    .await;
    assert_eq!(failure_calls.load(Ordering::SeqCst), 1);
    assert_eq!(body["reasoning_effort"], "high");
}

#[tokio::test]
async fn target_thinking_unconfigured_target_sends_without_effort_instead_of_failing_over() {
    let (_data_dir, gateway, captured, key) =
        gateway_with_captured_thinking("hidden-thinking-model", true, "ok", None).await;
    let provider = gateway
        .admin()
        .get_model("hidden-thinking-model")
        .await
        .expect("Route")
        .targets[0]
        .provider_id()
        .unwrap()
        .to_string();
    let (second_url, second_capture) = serve_openai_capture_text("ok").await;
    let second_provider = add_captured_thinking_provider(&gateway, second_url).await;
    set_thinking_targets(
        &gateway,
        "hidden-thinking-model",
        vec![
            thinking_target(&provider, &[], 20),
            thinking_target(&second_provider, &[ThinkingLevel::High], 10),
        ],
    )
    .await;
    let request = stravia_protocol_codec::codec::open_responses::decoder::ResponsesDecoder
        .decode_request(serde_json::json!({
            "model": "hidden-thinking-model",
            "input": "Keep the preferred Target",
            "reasoning": {"effort": "high", "summary": "auto"}
        }))
        .expect("decode explicit client effort");
    let body = captured_reasoning_effort(
        &gateway,
        &captured,
        &key.id,
        "hidden-thinking-model",
        request,
    )
    .await;
    assert_eq!(body["model"], "upstream-model");
    assert_eq!(body["messages"][0]["content"], "Keep the preferred Target");
    assert!(body.get("reasoning_effort").is_none());
    assert!(
        body.get("reasoning")
            .and_then(|value| value.get("effort"))
            .is_none()
    );
    assert!(
        second_capture.lock().is_empty(),
        "missing effort mappings must not skip the preferred Target"
    );
}

#[tokio::test]
async fn route_default_thinking_level_is_dropped_when_no_level_is_supported() {
    let (_data_dir, gateway, captured, key) = gateway_with_captured_thinking(
        "empty-support-model",
        true,
        "ok",
        Some(ThinkingLevel::High),
    )
    .await;
    let route = gateway
        .admin()
        .get_model("empty-support-model")
        .await
        .expect("Route");
    let target = route.targets.first().expect("Route Target").clone();
    let hidden_map = ThinkingLevel::ALL
        .into_iter()
        .map(|level| crate::thinking::ThinkingLevelMapping {
            level,
            control: stravia_runtime_contract::thinking::TargetThinkingControl::Hidden,
            source: crate::thinking::ThinkingMappingSource::Overridden,
        })
        .collect();
    gateway
        .admin()
        .update_model(
            "empty-support-model",
            crate::db::models::UpdateRoute {
                targets: Some(vec![crate::db::models::CreateTarget::from_target_config(
                    &crate::db::models::TargetConfig {
                        thinking_level_map: hidden_map,
                        ..target
                    },
                )]),
                ..Default::default()
            },
        )
        .await
        .expect("hide every Thinking Level");

    let body = captured_reasoning_effort(
        &gateway,
        &captured,
        &key.id,
        "empty-support-model",
        AiRequest::new("empty-support-model", Vec::new()),
    )
    .await;

    assert!(
        body.get("reasoning_effort").is_none(),
        "an empty Supported Thinking Level set must degrade the Route default to unspecified"
    );
}

#[tokio::test]
async fn execute_capability_grant_preserves_internal_binding_after_rename_and_collision() {
    let (_data_dir, gateway, captured, key) =
        gateway_with_captured_model("grant-model", false).await;
    let admin = gateway.admin();
    let model = admin.get_model("grant-model").await.expect("Model");
    let bound = gateway
        .model_turn
        .execute(TurnInput::new(
            Principal::new(key.id.clone()),
            AiRequest::new("grant-model", Vec::new()),
        ))
        .await;
    assert!(
        bound.is_err(),
        "RouteBinding must fail without a bound Model"
    );

    admin
        .update_model(
            "grant-model",
            crate::db::models::UpdateRoute {
                model_id: Some("grant-model-renamed".into()),
                ..Default::default()
            },
        )
        .await
        .expect("rename the bound Model");
    let provider_id = model.targets[0].provider_id().unwrap().as_str();
    admin
        .create_manual_provider_model(
            provider_id,
            "shadow-upstream",
            CreateManualProviderModel {
                metadata: serde_json::json!({
                    "id": "shadow-upstream",
                    "modalities": {"input": ["text"], "output": ["text"]},
                }),
                template_id: None,
            },
        )
        .await
        .expect("shadow Provider Model");
    admin
        .create_model(CreateRoute {
            purpose: crate::db::models::RoutePurpose::Inference,
            model_id: model.id.as_str().into(),
            display_name: None,
            balance: None,
            targets: vec![CreateTarget {
                provider_id: provider_id.into(),
                worker_id: None,
                worker_engine_id: None,
                model: "shadow-upstream".into(),
                enabled: true,
                priority: None,
                first_token_timeout_ms: None,
                target_retry_budget: Some(0),
                target_cooldown_ms: None,
                max_queue_wait_ms: None,
                config_mode: None,
                thinking_level_map: Vec::new(),
            }],
            default_thinking_level: None,
            billing: None,
        })
        .await
        .expect("a different Model whose public name matches the internal binding");

    let turn = gateway
        .model_turn
        .execute(
            TurnInput::new(
                Principal::new(key.id),
                AiRequest::new(model.id.as_str(), Vec::new()),
            )
            .with_authorization(ModelTurnAuthorization::CapabilityGrant),
        )
        .await
        .expect("CapabilityGrant Model Turn");
    let events = turn.output.collect::<Vec<_>>().await;
    assert!(matches!(
        events.last(),
        Some(Ok(CanonicalEvent::Completed(response))) if response.output_text() == "ok"
    ));
    assert_eq!(captured_http(&captured.lock()).1["model"], "upstream-model");
}

mod compaction;
mod publication;
mod recovery;
