use super::*;
use axum::http::HeaderMap;

fn id(response: &Value) -> &str {
    response["id"].as_str().expect("response id")
}
fn user(text: &str) -> Value {
    json!({"type":"message","role":"user","content":[{"type":"input_text","text":text}]})
}

#[derive(Clone, Debug)]
struct CapturedOpenCodeRequest {
    session: String,
    session_id: String,
    session_affinity: String,
    x_session_id: String,
    project: String,
    traceparent: String,
    b3: String,
    has_legacy_request_header: bool,
}

#[derive(Clone, Default)]
struct OpenCodeCapture {
    requests: Arc<Mutex<Vec<CapturedOpenCodeRequest>>>,
}

async fn opencode_upstream(
    State(capture): State<OpenCodeCapture>,
    headers: HeaderMap,
    request: AxumRequest,
) -> Response {
    let header_str = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("missing")
            .to_owned()
    };
    let captured = CapturedOpenCodeRequest {
        session: header_str("x-opencode-session"),
        session_id: header_str("x-opencode-session-id"),
        session_affinity: header_str("x-session-affinity"),
        x_session_id: header_str("x-session-id"),
        project: header_str("x-opencode-project"),
        traceparent: header_str("traceparent"),
        b3: header_str("b3"),
        has_legacy_request_header: headers.contains_key("x-opencode-request"),
    };
    let _ = to_bytes(request.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap();
    let number = {
        let mut requests = capture.requests.lock();
        requests.push(captured);
        requests.len()
    };
    let delta = if number == 1 {
        json!({"role":"assistant","tool_calls":[{"index":0,"id":"call_fixture","type":"function","function":{"name":"lookup","arguments":"{}"}}]})
    } else {
        json!({"role":"assistant","content":"READY"})
    };
    let finish = if number == 1 { "tool_calls" } else { "stop" };
    let first = json!({"id":format!("chatcmpl-{number}"),"object":"chat.completion.chunk","created":1,
        "model":"big-pickle","choices":[{"index":0,"delta":delta,"finish_reason":null}]});
    let last = json!({"id":format!("chatcmpl-{number}"),"object":"chat.completion.chunk","created":1,
        "model":"big-pickle","choices":[{"index":0,"delta":{},"finish_reason":finish}],
        "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}});
    Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .body(Body::from(format!(
            "data: {first}\n\ndata: {last}\n\ndata: [DONE]\n\n"
        )))
        .unwrap()
}

async fn configure_opencode(gateway: &Gateway, url: String) -> anyhow::Result<(String, String)> {
    install_distributed_vendor_plugin(gateway, "opencode-free").await?;
    let provider = gateway
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: "OpenCode identity fixture".into(),
            vendor: Some("opencode-free".into()),
            protocol: "openai-compatible/chat-completions/v1".into(),
            base_url: url,
            preset_key: None,
            channel: Some("default".into()),
            models_source: None,
            static_models: None,
            api_key: String::new(),
            adapter_credentials: "{}".into(),
            vendor_options: "{}".into(),
            auth_mode: "apikey".into(),
            proxy_mode: "none".to_string(),
        })
        .await?;
    gateway.admin().create_manual_provider_model(&provider.id, "big-pickle", CreateManualProviderModel {
        metadata:json!({"id":"big-pickle","name":"big-pickle","modalities":{"input":["text"],"output":["text"]}}),
        template_id:None,
    }).await?;
    let route = gateway.admin().create_model(serde_json::from_value(json!({
        "model_id":"opencode-identity-fixture","purpose":"inference",
        "targets":[{"backend_kind":"provider","provider_id":provider.id,"model":"big-pickle","enabled":true,"target_retry_budget":0}]
    }))?).await?;
    let key = gateway.admin().create_api_key(serde_json::from_value(json!({
        "name":"OpenCode identity owner","model_ids":[route.id],"transparent_injection_enabled":false
    }))?).await?;
    let other = gateway.admin().create_api_key(serde_json::from_value(json!({
        "name":"OpenCode identity other principal","model_ids":[route.id],"transparent_injection_enabled":false
    }))?).await?;
    Ok((key.token, other.token))
}

async fn send_opencode(
    gateway: &Gateway,
    token: &str,
    input: Value,
    parent: Option<&str>,
) -> anyhow::Result<Value> {
    let mut body = json!({"model":"opencode-identity-fixture","store":false,"stream":false,"input":input,
        "tools":[{"type":"function","name":"lookup","description":"fixture lookup","parameters":{"type":"object","properties":{}}}]});
    if let Some(parent) = parent {
        body["previous_response_id"] = json!(parent);
    }
    let response = create_router(gateway.clone())
        .oneshot(
            Request::post("/v1/responses")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(body.to_string()))?,
        )
        .await?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024).await?;
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(status, StatusCode::OK, "{body}");
    Ok(body)
}

// OpenCode's first 48 bits encode the low 36 timestamp bits and a 12-bit
// counter, with all bits inverted for descending session IDs.
fn native_timestamp(id: &str, prefix: &str, descending: bool) -> u64 {
    assert_eq!(id.len(), 30, "{id}");
    assert!(id.starts_with(prefix), "{id}");
    let mut encoded = u64::from_str_radix(&id[4..16], 16).expect("native timestamp");
    if descending {
        encoded ^= (1u64 << 48) - 1;
    }
    encoded >> 12
}

#[tokio::test]
async fn opencode_native_identity_follows_prompt_and_conversation_across_gateway_restart()
-> anyhow::Result<()> {
    let capture = OpenCodeCapture::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let router = Router::new()
        .route(
            "/v1/chat/completions",
            axum::routing::post(opencode_upstream),
        )
        .route(
            "/models",
            axum::routing::get(|| async { axum::Json(json!({"data":[{"id":"big-pickle"}]})) }),
        )
        .with_state(capture.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("serve OpenCode fixture");
    });
    let directory = tempfile::tempdir()?;
    sqlite_fixture::seed_database(directory.path()).await?;
    let config = GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..Default::default()
    };
    let gateway = Gateway::new(config.clone()).await?;
    let (token, other) = configure_opencode(&gateway, url).await?;
    let before = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis() as u64)
        & ((1 << 36) - 1);
    let first = send_opencode(&gateway, &token, json!([user("first prompt")]), None).await?;
    let tool = send_opencode(
        &gateway,
        &token,
        json!([{"type":"function_call_output","call_id":"call_fixture","output":"found"}]),
        Some(id(&first)),
    )
    .await?;
    let second = send_opencode(
        &gateway,
        &token,
        json!([user("second prompt")]),
        Some(id(&tool)),
    )
    .await?;
    gateway.shutdown().await;
    drop(gateway);
    let gateway = Gateway::new(config).await?;
    let after_restart = send_opencode(
        &gateway,
        &token,
        json!([user("after restart")]),
        Some(id(&second)),
    )
    .await?;
    let (left, right, isolated) = tokio::join!(
        send_opencode(
            &gateway,
            &token,
            json!([user("same branch")]),
            Some(id(&after_restart))
        ),
        send_opencode(
            &gateway,
            &token,
            json!([user("same branch")]),
            Some(id(&after_restart))
        ),
        send_opencode(&gateway, &other, json!([user("first prompt")]), None),
    );
    left?;
    right?;
    isolated?;
    let after = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis() as u64)
        & ((1 << 36) - 1);
    {
        let requests = capture.requests.lock();
        assert_eq!(requests.len(), 7);
        let trace_id = |req: &CapturedOpenCodeRequest| {
            let tp: Vec<&str> = req.traceparent.split('-').collect();
            let b3: Vec<&str> = req.b3.split('-').collect();
            assert_eq!(tp.len(), 4, "{}", req.traceparent);
            assert_eq!(b3.len(), 4, "{}", req.b3);
            assert_eq!(tp[0], "00");
            assert_eq!(tp[3], "01");
            assert_eq!(b3[2], "1");
            assert_eq!(tp[1], b3[0]);
            assert_eq!(tp[2], b3[1]);
            tp[1].to_owned()
        };
        let root_session = &requests[0].session;
        let root_project = &requests[0].project;
        let root_trace = trace_id(&requests[0]);
        assert_eq!(&requests[1].session, root_session);
        assert_eq!(&requests[1].project, root_project);
        assert_eq!(
            trace_id(&requests[1]),
            root_trace,
            "tool continuation retains the user prompt trace identity"
        );
        assert_eq!(&requests[2].session, root_session);
        assert_eq!(&requests[2].project, root_project);
        assert_ne!(
            trace_id(&requests[2]),
            root_trace,
            "a new user prompt gets a new trace identity"
        );
        assert_eq!(
            &requests[3].session, root_session,
            "conversation survives restart"
        );
        assert_eq!(
            &requests[3].project, root_project,
            "project survives restart"
        );
        assert_ne!(trace_id(&requests[3]), trace_id(&requests[2]));
        for req in requests.iter() {
            assert!(!req.has_legacy_request_header);
            assert_eq!(req.session_id, req.session);
            assert_eq!(req.session_affinity, req.session);
            assert_eq!(req.x_session_id, req.session);
            assert_eq!(req.project.len(), 40);
            assert!(
                req.project
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            );
            let session_time = native_timestamp(&req.session, "ses_", true);
            assert!(
                (before..=after).contains(&session_time),
                "session time {session_time} outside {before}..={after}"
            );
        }
        let branches: Vec<_> = requests[4..]
            .iter()
            .filter(|req| req.session == *root_session)
            .collect();
        let isolated: Vec<_> = requests[4..]
            .iter()
            .filter(|req| req.session != *root_session)
            .collect();
        assert_eq!(branches.len(), 2);
        assert_eq!(isolated.len(), 1);
        assert_ne!(
            trace_id(branches[0]),
            trace_id(branches[1]),
            "identical branch admissions get distinct prompt trace IDs"
        );
        assert_ne!(trace_id(isolated[0]), root_trace);
        assert_ne!(isolated[0].project, *root_project);
    }
    gateway.shutdown().await;
    server.abort();
    Ok(())
}

#[derive(Clone, Default)]
struct GrokCapture {
    conversations: Arc<Mutex<Vec<String>>>,
    invocations: Arc<Mutex<std::collections::HashMap<String, Arc<tokio::sync::Notify>>>>,
}

fn proto_len(field: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut tag = ((field as u64) << 3) | 2;
    loop {
        let mut b = (tag & 0x7f) as u8;
        tag >>= 7;
        if tag != 0 {
            b |= 0x80;
        }
        out.push(b);
        if tag == 0 {
            break;
        }
    }
    let mut len = payload.len() as u64;
    loop {
        let mut b = (len & 0x7f) as u8;
        len >>= 7;
        if len != 0 {
            b |= 0x80;
        }
        out.push(b);
        if len == 0 {
            break;
        }
    }
    out.extend_from_slice(payload);
    out
}

fn proto_varint(field: u32, mut val: u64) -> Vec<u8> {
    let mut out = vec![((field as u8) << 3)];
    loop {
        let mut b = (val & 0x7f) as u8;
        val >>= 7;
        if val != 0 {
            b |= 0x80;
        }
        out.push(b);
        if val == 0 {
            break;
        }
    }
    out
}

fn connect_envelope(flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(flags);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn read_proto_varint(data: &[u8], pos: &mut usize) -> Option<u64> {
    let mut out = 0u64;
    let mut shift = 0u32;
    for _ in 0..10 {
        let b = *data.get(*pos)?;
        *pos += 1;
        out |= u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            return Some(out);
        }
        shift += 7;
    }
    None
}

fn proto_field_bytes(data: &[u8], target: u32) -> Option<&[u8]> {
    let mut pos = 0;
    while pos < data.len() {
        let tag = read_proto_varint(data, &mut pos)?;
        let field = (tag >> 3) as u32;
        let wt = (tag & 7) as u8;
        match wt {
            0 => {
                let _ = read_proto_varint(data, &mut pos)?;
            }
            1 => pos += 8,
            2 => {
                let len = read_proto_varint(data, &mut pos)? as usize;
                let slice = data.get(pos..pos + len)?;
                pos += len;
                if field == target {
                    return Some(slice);
                }
            }
            5 => pos += 4,
            _ => return None,
        }
    }
    None
}

fn proto_field_u64(data: &[u8], target: u32) -> Option<u64> {
    let mut pos = 0;
    while pos < data.len() {
        let tag = read_proto_varint(data, &mut pos)?;
        let field = (tag >> 3) as u32;
        let wt = (tag & 7) as u8;
        match wt {
            0 => {
                let v = read_proto_varint(data, &mut pos)?;
                if field == target {
                    return Some(v);
                }
            }
            1 => pos += 8,
            2 => {
                let len = read_proto_varint(data, &mut pos)? as usize;
                pos += len;
            }
            5 => pos += 4,
            _ => return None,
        }
    }
    None
}

async fn grok_upstream(
    State(capture): State<GrokCapture>,
    headers: HeaderMap,
    request: AxumRequest,
) -> Response {
    let path = request.uri().path().to_owned();
    let req_id = headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let body = to_bytes(request.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap();

    if path == "/aiserver.v1.BidiService/BidiAppend" {
        let seqno = proto_field_u64(&body, 3).unwrap_or(0);
        if seqno == 0 {
            let conv_id = proto_field_bytes(&body, 4)
                .and_then(|msg| proto_field_bytes(msg, 1))
                .and_then(|rr| proto_field_bytes(rr, 1))
                .and_then(|b| std::str::from_utf8(b).ok())
                .unwrap_or("missing")
                .to_owned();
            let number = {
                let mut convs = capture.conversations.lock();
                convs.push(conv_id);
                convs.len()
            };
            if number == 4 {
                return Response::builder()
                    .status(400)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"code":"invalid_argument","message":"scripted failure"}"#,
                    ))
                    .unwrap();
            }
        } else if seqno == 1 {
            let notify = {
                let mut map = capture.invocations.lock();
                map.entry(req_id)
                    .or_insert_with(|| Arc::new(tokio::sync::Notify::new()))
                    .clone()
            };
            notify.notify_one();
        }
        return Response::builder()
            .status(200)
            .header("content-type", "application/proto")
            .body(Body::empty())
            .unwrap();
    }

    if path == "/aiserver.v1.InferenceService/RunInferenceSSE" {
        let number = capture.conversations.lock().len();
        let notify = {
            let mut map = capture.invocations.lock();
            map.entry(req_id)
                .or_insert_with(|| Arc::new(tokio::sync::Notify::new()))
                .clone()
        };
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(8);
        tokio::spawn(async move {
            let req_model = proto_len(1, b"grok-4.6");
            let mut run_ready = proto_len(1, &req_model);
            run_ready.extend(proto_len(17, b"fp-1"));
            let ready_frame = connect_envelope(0x00, &proto_len(2, &run_ready));
            let _ = tx.send(Ok(bytes::Bytes::from(ready_frame))).await;
            notify.notified().await;

            let stream_resp = if number == 1 {
                let mut tc = proto_len(1, b"call_fixture");
                tc.extend(proto_len(2, b"lookup"));
                tc.extend(proto_len(3, b"{}"));
                tc.extend(proto_varint(4, 1));
                proto_len(2, &tc)
            } else {
                let txt = proto_len(1, b"READY");
                proto_len(1, &txt)
            };
            let mut inv_resp = proto_len(1, b"inv-1");
            inv_resp.extend(proto_len(2, &stream_resp));
            let mut out = connect_envelope(0x00, &proto_len(3, &inv_resp));
            let inv_end = proto_len(1, b"inv-1");
            out.extend(connect_envelope(0x00, &proto_len(4, &inv_end)));
            out.extend(connect_envelope(0x02, b"{}"));
            let _ = tx.send(Ok(bytes::Bytes::from(out))).await;
        });
        let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
        return Response::builder()
            .status(200)
            .header("content-type", "application/connect+proto")
            .body(Body::from_stream(stream))
            .unwrap();
    }

    Response::builder().status(404).body(Body::empty()).unwrap()
}

async fn create_grok_provider(
    gateway: &Gateway,
    name: String,
    url: String,
) -> anyhow::Result<stravia_core::db::models::Provider> {
    let provider = gateway
        .storage
        .providers()
        .create(CreateProviderRecord {
            name,
            vendor: Some("xai-grok".into()),
            protocol: "cursor-run-inference-v1".into(),
            base_url: url,
            preset_key: None,
            channel: Some("grok".into()),
            models_source: None,
            static_models: None,
            api_key: String::new(),
            adapter_credentials: "{}".into(),
            vendor_options: "{}".into(),
            auth_mode: "oauth".into(),
            proxy_mode: "none".to_string(),
        })
        .await?;
    gateway
        .storage
        .oauth_credentials()
        .upsert(
            &provider.id,
            UpsertOAuthCredential {
                driver_key: "xai-grok".into(),
                scheme: "Bearer".into(),
                access_token: "local-fixture".into(),
                expires_at: Some("2099-01-01T00:00:00Z".into()),
                meta: Some(json!({"user_id":"fixture-user"}).to_string()),
                ..Default::default()
            },
        )
        .await?;
    Ok(provider)
}

#[tokio::test]
async fn grok_discovers_models_from_compressed_json() -> anyhow::Result<()> {
    use anyhow::Context as _;
    use async_compression::tokio::write::{BrotliEncoder, GzipEncoder, ZlibEncoder, ZstdEncoder};
    use tokio::io::AsyncWriteExt;

    let json =
        br#"{"models":[{"name":"grok-discovery-fixture","clientDisplayName":"Grok Discovery Fixture"}]}"#;
    macro_rules! encode {
        ($encoder:ident) => {{
            let mut encoder = $encoder::new(Vec::new());
            encoder.write_all(json).await?;
            encoder.shutdown().await?;
            encoder.into_inner()
        }};
    }
    let responses = [
        ("gzip", encode!(GzipEncoder)),
        ("br", encode!(BrotliEncoder)),
        ("zstd", encode!(ZstdEncoder)),
        ("deflate", encode!(ZlibEncoder)),
        ("identity", json.to_vec()),
    ];
    let encodings = responses.each_ref().map(|(coding, _)| *coding);
    let responses = Arc::new(Mutex::new(VecDeque::from(responses)));
    let upstream = Router::new().route(
        "/aiserver.v1.AiService/AvailableModels",
        axum::routing::post(move |headers: HeaderMap| {
            let responses = Arc::clone(&responses);
            async move {
                let (coding, body) = responses
                    .lock()
                    .pop_front()
                    .expect("extra discovery request");
                if coding != "identity" {
                    let accepted = headers["accept-encoding"]
                        .to_str()
                        .expect("Accept-Encoding");
                    assert!(
                        accepted.split(',').any(|value| value.trim() == coding),
                        "{coding} was not negotiated: {accepted}"
                    );
                }
                Response::builder()
                    .header("content-type", "application/json")
                    .header("content-encoding", coding)
                    .body(Body::from(body))
                    .expect("discovery response")
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await });
    let directory = tempfile::tempdir()?;
    sqlite_fixture::seed_database(directory.path()).await?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..Default::default()
    })
    .await?;
    install_distributed_vendor_plugin(&gateway, "xai-grok").await?;

    for coding in encodings {
        let provider =
            create_grok_provider(&gateway, format!("Grok {coding} fixture"), url.clone()).await?;
        let admin = gateway.admin();
        let sync = admin
            .sync_provider_models(&provider.id)
            .await
            .with_context(|| format!("Grok Discover with {coding}"))?;
        assert_eq!(sync.added, 1, "{coding}: {sync:?}");
        let inventory = admin.list_provider_models(&provider.id).await?;
        let [model] = inventory.models.as_slice() else {
            panic!(
                "{coding}: expected one discovered model, got {:?}",
                inventory.models
            );
        };
        assert_eq!(model.id, "grok-discovery-fixture", "{coding}");
        assert_eq!(model.name, "Grok Discovery Fixture", "{coding}");
    }
    gateway.shutdown().await;
    server.abort();
    Ok(())
}

async fn configure_grok(gateway: &Gateway, url: String) -> anyhow::Result<(String, String)> {
    install_distributed_vendor_plugin(gateway, "xai-grok").await?;
    let provider = create_grok_provider(gateway, "Grok conversation fixture".into(), url).await?;
    gateway.admin().create_manual_provider_model(&provider.id, "grok-4.6", CreateManualProviderModel {
        metadata:json!({"id":"grok-4.6","name":"grok-4.6","modalities":{"input":["text"],"output":["text"]}}), template_id:None,
    }).await?;
    let route = gateway.admin().create_model(serde_json::from_value(json!({"model_id":"grok-ordinal-fixture","purpose":"inference",
        "targets":[{"backend_kind":"provider","provider_id":provider.id,"model":"grok-4.6","enabled":true,"target_retry_budget":0,"target_cooldown_ms":1}]}))?).await?;
    let key = gateway.admin().create_api_key(serde_json::from_value(json!({"name":"Grok owner","model_ids":[route.id],"transparent_injection_enabled":false}))?).await?;
    let other = gateway.admin().create_api_key(serde_json::from_value(json!({"name":"Grok other principal","model_ids":[route.id],"transparent_injection_enabled":false}))?).await?;
    Ok((key.token, other.token))
}

async fn send_grok(
    gateway: &Gateway,
    token: &str,
    input: Value,
    parent: Option<&str>,
) -> anyhow::Result<(StatusCode, Value)> {
    let mut body = json!({"model":"grok-ordinal-fixture","store":false,"stream":false,"input":input,
        "tools":[{"type":"function","name":"lookup","description":"fixture lookup","parameters":{"type":"object","properties":{}}}]});
    if let Some(parent) = parent {
        body["previous_response_id"] = json!(parent);
    }
    let response = create_router(gateway.clone())
        .oneshot(
            Request::post("/v1/responses")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(body.to_string()))?,
        )
        .await?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024).await?;
    Ok((status, serde_json::from_slice(&bytes)?))
}

#[tokio::test]
async fn grok_ordinal_tracks_user_prompts_not_tool_legs_and_survives_restart() -> anyhow::Result<()>
{
    let capture = GrokCapture::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let router = Router::new()
        .fallback(grok_upstream)
        .with_state(capture.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("serve Grok fixture");
    });
    let directory = tempfile::tempdir()?;
    sqlite_fixture::seed_database(directory.path()).await?;
    let config = GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..Default::default()
    };
    let gateway = Gateway::new(config.clone()).await?;
    let (token, other) = configure_grok(&gateway, url).await?;
    let first_input = user("first prompt");
    let (status, first) = send_grok(&gateway, &token, json!([first_input]), None).await?;
    assert_eq!(status, StatusCode::OK, "{first}");
    let tool_result =
        json!({"type":"function_call_output","call_id":"call_fixture","output":"found"});
    let (status, tool) =
        send_grok(&gateway, &token, json!([tool_result]), Some(id(&first))).await?;
    assert_eq!(status, StatusCode::OK, "{tool}");
    let second_input = user("second prompt");
    let (status, second) =
        send_grok(&gateway, &token, json!([second_input]), Some(id(&tool))).await?;
    assert_eq!(status, StatusCode::OK, "{second}");
    let (status, failed) = send_grok(
        &gateway,
        &token,
        json!([user("failed prompt")]),
        Some(id(&second)),
    )
    .await?;
    assert!(!status.is_success(), "{failed}");
    tokio::time::sleep(Duration::from_millis(25)).await;
    let mut history = vec![first_input];
    history.extend(first["output"].as_array().unwrap().iter().cloned());
    history.push(tool_result);
    history.extend(tool["output"].as_array().unwrap().iter().cloned());
    history.push(second_input);
    history.extend(second["output"].as_array().unwrap().iter().cloned());
    history.push(user("failed prompt"));
    history.push(user("new prompt after failure"));
    let (status, third) = send_grok(&gateway, &token, json!(history), None).await?;
    assert_eq!(status, StatusCode::OK, "{third}");
    gateway.shutdown().await;
    drop(gateway);
    let gateway = Gateway::new(config).await?;
    let (status, fourth) = send_grok(
        &gateway,
        &token,
        json!([user("after restart")]),
        Some(id(&third)),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{fourth}");
    let (left, right, isolated) = tokio::join!(
        send_grok(
            &gateway,
            &token,
            json!([user("concurrent branch")]),
            Some(id(&fourth))
        ),
        send_grok(
            &gateway,
            &token,
            json!([user("concurrent branch")]),
            Some(id(&fourth))
        ),
        send_grok(&gateway, &other, json!([user("first prompt")]), None),
    );
    for result in [left?, right?, isolated?] {
        assert_eq!(result.0, StatusCode::OK, "{}", result.1);
    }
    {
        let conversations = capture.conversations.lock();
        assert_eq!(conversations.len(), 9);
        let root = &conversations[0];
        uuid::Uuid::parse_str(root)?;
        for conv in &conversations[..6] {
            assert_eq!(
                conv, root,
                "conversation_id must stay stable across tool legs, replay, and restart"
            );
        }
        let matching = conversations[6..].iter().filter(|c| *c == root).count();
        let distinct = conversations[6..].iter().filter(|c| *c != root).count();
        assert_eq!(
            matching, 2,
            "concurrent owner branches share conversation_id"
        );
        assert_eq!(
            distinct, 1,
            "separate principal gets isolated conversation_id"
        );
    }
    gateway.shutdown().await;
    server.abort();
    Ok(())
}

fn decode_proto_requested_model(bytes: &[u8]) -> (String, bool, Vec<(String, String)>) {
    let mut pos = 0;
    let mut model_id = String::new();
    let mut max_mode = false;
    let mut params = Vec::new();
    while pos < bytes.len() {
        let Some(tag) = read_proto_varint(bytes, &mut pos) else {
            break;
        };
        let field = (tag >> 3) as u32;
        let wt = (tag & 7) as u32;
        match wt {
            0 => {
                let v = read_proto_varint(bytes, &mut pos).unwrap_or(0);
                if field == 2 {
                    max_mode = v != 0;
                }
            }
            1 => pos += 8,
            2 => {
                let len = read_proto_varint(bytes, &mut pos).unwrap_or(0) as usize;
                let slice = &bytes[pos..pos + len];
                pos += len;
                if field == 1 {
                    model_id = String::from_utf8_lossy(slice).into_owned();
                } else if field == 3 {
                    let id = proto_field_bytes(slice, 1)
                        .and_then(|b| std::str::from_utf8(b).ok())
                        .unwrap_or("")
                        .to_owned();
                    let val = proto_field_bytes(slice, 2)
                        .and_then(|b| std::str::from_utf8(b).ok())
                        .unwrap_or("")
                        .to_owned();
                    params.push((id, val));
                }
            }
            5 => pos += 4,
            _ => break,
        }
    }
    (model_id, max_mode, params)
}

#[tokio::test]
async fn grok_discovers_filtered_models_with_parameters_and_forwards_effort() -> anyhow::Result<()>
{
    type RequestedModel = (String, bool, Vec<(String, String)>);

    #[derive(Clone, Default)]
    struct Capture {
        run_requested: Arc<Mutex<Vec<RequestedModel>>>,
        stream_run_scoped_fields: Arc<Mutex<Vec<u32>>>,
        invocations: Arc<Mutex<std::collections::HashMap<String, Arc<tokio::sync::Notify>>>>,
    }

    let capture = Capture::default();
    let upstream = {
        let capture = capture.clone();
        Router::new().fallback(move |headers: HeaderMap, request: AxumRequest| {
            let capture = capture.clone();
            async move {
                let path = request.uri().path().to_owned();
                let req_id = headers
                    .get("x-request-id")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                let body = to_bytes(request.into_body(), 4 * 1024 * 1024)
                    .await
                    .unwrap();
                if path == "/aiserver.v1.AiService/AvailableModels" {
                    let catalog = json!({
                        "models": [
                            { "name": "non-agent", "supportsAgent": false },
                            { "name": "cmdk-only", "onlySupportsCmdK": true },
                            { "name": "disabled-model", "degradationStatus": "DEGRADATION_STATUS_DISABLED" },
                            {
                                "name": "claude-fable-5-2",
                                "requiresDataRetention": true,
                                "reasonForZdrConsentBlock": "individual_settings_blocked"
                            },
                            {
                                "name": "grok-4.6",
                                "clientDisplayName": "Grok 4.6",
                                "supportsAgent": true,
                                "supportsThinking": true,
                                "supportsImages": true,
                                "contextTokenLimit": 500000,
                                "parameterDefinitions": [{
                                    "id": "effort",
                                    "name": "Effort",
                                    "parameterType": {
                                        "enumParameter": {
                                            "values": [
                                                { "value": "default" },
                                                { "value": "low" },
                                                { "value": "medium" },
                                                { "value": "high" },
                                                { "value": "xhigh" }
                                            ]
                                        }
                                    }
                                }],
                                "variants": [
                                    {
                                        "parameterValues": [
                                            { "id": "effort", "value": "medium" },
                                            { "id": "context", "value": "500k" }
                                        ],
                                        "isMaxMode": false,
                                        "isDefaultNonMaxConfig": true
                                    },
                                    {
                                        "parameterValues": [
                                            { "id": "effort", "value": "xhigh" },
                                            { "id": "context", "value": "1m" }
                                        ],
                                        "isMaxMode": true
                                    }
                                ]
                            }
                        ]
                    });
                    return Response::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(Body::from(catalog.to_string()))
                        .unwrap();
                }
                if path == "/aiserver.v1.BidiService/BidiAppend" {
                    let seqno = proto_field_u64(&body, 3).unwrap_or(0);
                    if let Some(client_msg) = proto_field_bytes(&body, 4) {
                        if seqno == 0 {
                            if let Some(rr) = proto_field_bytes(client_msg, 1)
                                && let Some(rm) = proto_field_bytes(rr, 3)
                            {
                                capture
                                    .run_requested
                                    .lock()
                                    .push(decode_proto_requested_model(rm));
                            }
                        } else if seqno == 1 {
                            if let Some(inv) = proto_field_bytes(client_msg, 2)
                                && let Some(stream_req) = proto_field_bytes(inv, 2)
                            {
                                let mut forbidden = Vec::new();
                                for field in [5u32, 6, 7, 8] {
                                    if proto_field_bytes(stream_req, field).is_some() {
                                        forbidden.push(field);
                                    }
                                }
                                if !forbidden.is_empty() {
                                    capture.stream_run_scoped_fields.lock().extend(forbidden);
                                    return Response::builder()
                                        .status(400)
                                        .header("content-type", "application/json")
                                        .body(Body::from(
                                            r#"{"code":"invalid_argument","message":"invoke_model.request must not set run-scoped fields"}"#,
                                        ))
                                        .unwrap();
                                }
                            }
                            let notify = {
                                let mut map = capture.invocations.lock();
                                map.entry(req_id)
                                    .or_insert_with(|| Arc::new(tokio::sync::Notify::new()))
                                    .clone()
                            };
                            notify.notify_one();
                        }
                    }
                    return Response::builder()
                        .status(200)
                        .header("content-type", "application/proto")
                        .body(Body::empty())
                        .unwrap();
                }
                if path == "/aiserver.v1.InferenceService/RunInferenceSSE" {
                    let notify = {
                        let mut map = capture.invocations.lock();
                        map.entry(req_id)
                            .or_insert_with(|| Arc::new(tokio::sync::Notify::new()))
                            .clone()
                    };
                    let (tx, rx) =
                        tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(8);
                    tokio::spawn(async move {
                        let req_model = proto_len(1, b"grok-4.6");
                        let mut run_ready = proto_len(1, &req_model);
                        run_ready.extend(proto_len(17, b"fp-effort"));
                        let _ = tx
                            .send(Ok(bytes::Bytes::from(connect_envelope(
                                0x00,
                                &proto_len(2, &run_ready),
                            ))))
                            .await;
                        notify.notified().await;

                        let txt = proto_len(1, b"EFFORT_OK");
                        let stream_resp = proto_len(1, &txt);
                        let mut inv_resp = proto_len(1, b"inv-1");
                        inv_resp.extend(proto_len(2, &stream_resp));
                        let mut out = connect_envelope(0x00, &proto_len(3, &inv_resp));
                        let inv_end = proto_len(1, b"inv-1");
                        out.extend(connect_envelope(0x00, &proto_len(4, &inv_end)));
                        out.extend(connect_envelope(0x02, b"{}"));
                        let _ = tx.send(Ok(bytes::Bytes::from(out))).await;
                    });
                    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
                    return Response::builder()
                        .status(200)
                        .header("content-type", "application/connect+proto")
                        .body(Body::from_stream(stream))
                        .unwrap();
                }
                Response::builder().status(404).body(Body::empty()).unwrap()
            }
        })
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move {
        axum::serve(listener, upstream)
            .await
            .expect("serve Grok effort fixture");
    });

    let directory = tempfile::tempdir()?;
    sqlite_fixture::seed_database(directory.path()).await?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..Default::default()
    })
    .await?;
    install_distributed_vendor_plugin(&gateway, "xai-grok").await?;
    let provider = create_grok_provider(&gateway, "Grok Effort".into(), url).await?;

    let sync = gateway.admin().sync_provider_models(&provider.id).await?;
    assert_eq!(sync.added, 1, "only runnable model should be discovered");

    let inventory = gateway.admin().list_provider_models(&provider.id).await?;
    let [summary] = inventory.models.as_slice() else {
        panic!("expected one discovered model, got {:?}", inventory.models);
    };
    assert_eq!(summary.id, "grok-4.6");
    let model = gateway
        .admin()
        .get_provider_model(&provider.id, "grok-4.6")
        .await?;
    assert_eq!(
        model.metadata.limit.as_ref().and_then(|l| l.context),
        Some(500_000)
    );
    assert_eq!(
        model.metadata.reasoning_efforts.as_deref(),
        Some(&["low".into(), "medium".into(), "high".into(), "xhigh".into()][..])
    );

    let route = gateway
        .admin()
        .create_model(serde_json::from_value(json!({
            "model_id": "grok-effort-route",
            "purpose": "inference",
            "targets": [{
                "backend_kind": "provider",
                "provider_id": provider.id,
                "model": "grok-4.6",
                "enabled": true,
                "target_retry_budget": 0
            }]
        }))?)
        .await?;
    let key = gateway
        .admin()
        .create_api_key(serde_json::from_value(json!({
            "name": "Grok effort key",
            "model_ids": [route.id],
            "transparent_injection_enabled": false
        }))?)
        .await?;

    let response = create_router(gateway.clone())
        .oneshot(
            Request::post("/v1/responses")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", key.token))
                .body(Body::from(
                    json!({
                        "model": "grok-effort-route",
                        "stream": false,
                        "reasoning": { "effort": "xhigh" },
                        "input": [user("solve with xhigh")]
                    })
                    .to_string(),
                ))?,
        )
        .await?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert!(String::from_utf8_lossy(&bytes).contains("EFFORT_OK"));

    let expected = (
        "grok-4.6".to_owned(),
        true,
        vec![
            ("effort".to_owned(), "xhigh".to_owned()),
            ("context".to_owned(), "1m".to_owned()),
        ],
    );
    assert_eq!(capture.run_requested.lock().as_slice(), &[expected]);
    assert!(
        capture.stream_run_scoped_fields.lock().is_empty(),
        "InferenceStreamRequest must omit run-scoped fields 5/6/7/8"
    );

    gateway.shutdown().await;
    server.abort();
    Ok(())
}

#[tokio::test]
async fn grok_wraps_tool_schema_and_falls_back_on_free_tier_gating() -> anyhow::Result<()> {
    type RequestedModel = (String, bool, Vec<(String, String)>);
    type RequestParamsMap = std::collections::HashMap<String, Vec<(String, String)>>;

    #[derive(Clone, Default)]
    struct Capture {
        run_requested: Arc<Mutex<Vec<RequestedModel>>>,
        req_params: Arc<Mutex<RequestParamsMap>>,
        tool_param_top_keys: Arc<Mutex<Vec<String>>>,
        invocations: Arc<Mutex<std::collections::HashMap<String, Arc<tokio::sync::Notify>>>>,
    }

    let capture = Capture::default();
    let upstream = {
        let capture = capture.clone();
        Router::new().fallback(move |headers: HeaderMap, request: AxumRequest| {
            let capture = capture.clone();
            async move {
                let path = request.uri().path().to_owned();
                let req_id = headers
                    .get("x-request-id")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                let body = to_bytes(request.into_body(), 4 * 1024 * 1024)
                    .await
                    .unwrap();
                if path == "/aiserver.v1.AiService/AvailableModels" {
                    let catalog = json!({
                        "models": [{
                            "name": "grok-4.7",
                            "clientDisplayName": "Grok 4.7",
                            "supportsAgent": true,
                            "supportsThinking": true,
                            "contextTokenLimit": 256000,
                            "parameterDefinitions": [
                                {
                                    "id": "context",
                                    "parameterType": { "enumParameter": { "values": [{ "value": "256k" }] } }
                                },
                                {
                                    "id": "reasoning_effort",
                                    "parameterType": { "enumParameter": { "values": [{ "value": "medium" }, { "value": "high" }] } }
                                }
                            ],
                            "variants": [
                                {
                                    "parameterValues": [
                                        { "id": "context", "value": "256k" },
                                        { "id": "reasoning_effort", "value": "medium" },
                                        { "id": "fast", "value": "false" }
                                    ],
                                    "isMaxMode": false
                                },
                                {
                                    "parameterValues": [
                                        { "id": "context", "value": "256k" },
                                        { "id": "reasoning_effort", "value": "high" },
                                        { "id": "fast", "value": "true" }
                                    ],
                                    "isMaxMode": false,
                                    "isDefaultNonMaxConfig": true
                                }
                            ]
                        }]
                    });
                    return Response::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(Body::from(catalog.to_string()))
                        .unwrap();
                }
                if path == "/aiserver.v1.BidiService/BidiAppend" {
                    let seqno = proto_field_u64(&body, 3).unwrap_or(0);
                    if let Some(client_msg) = proto_field_bytes(&body, 4) {
                        if seqno == 0 {
                            if let Some(rr) = proto_field_bytes(client_msg, 1)
                                && let Some(rm) = proto_field_bytes(rr, 3)
                            {
                                let decoded = decode_proto_requested_model(rm);
                                capture
                                    .req_params
                                    .lock()
                                    .insert(req_id.clone(), decoded.2.clone());
                                capture.run_requested.lock().push(decoded);
                            }
                        } else if seqno == 1 {
                            if let Some(inv) = proto_field_bytes(client_msg, 2)
                                && let Some(stream_req) = proto_field_bytes(inv, 2)
                                && let Some(tool_msg) = proto_field_bytes(stream_req, 2)
                                && let Some(struct_bytes) = proto_field_bytes(tool_msg, 3)
                                && let Some(entry_bytes) = proto_field_bytes(struct_bytes, 1)
                                && let Some(key_bytes) = proto_field_bytes(entry_bytes, 1)
                            {
                                capture
                                    .tool_param_top_keys
                                    .lock()
                                    .push(String::from_utf8_lossy(key_bytes).into_owned());
                            }
                            let notify = {
                                let mut map = capture.invocations.lock();
                                map.entry(req_id)
                                    .or_insert_with(|| Arc::new(tokio::sync::Notify::new()))
                                    .clone()
                            };
                            notify.notify_one();
                        }
                    }
                    return Response::builder()
                        .status(200)
                        .header("content-type", "application/proto")
                        .body(Body::empty())
                        .unwrap();
                }
                if path == "/aiserver.v1.InferenceService/RunInferenceSSE" {
                    let params = capture.req_params.lock().get(&req_id).cloned().unwrap_or_default();
                    let is_free_fixed = params.iter().any(|(k, v)| k == "reasoning_effort" && v == "medium")
                        && params.iter().any(|(k, v)| k == "fast" && v == "false");
                    if !is_free_fixed {
                        let err = json!({
                            "error": {
                                "code": "resource_exhausted",
                                "message": "Error",
                                "details": [{
                                    "type": "aiserver.v1.ErrorDetails",
                                    "debug": {
                                        "error": "ERROR_RATE_LIMITED_CHANGEABLE",
                                        "details": {
                                            "title": "Model unavailable on Free",
                                            "detail": "Free includes Grok 4.7, Grok 4.6, and Auto with fixed settings. Switch to an included model to continue.",
                                            "isRetryable": false
                                        }
                                    }
                                }]
                            }
                        });
                        return Response::builder()
                            .status(200)
                            .header("content-type", "application/connect+proto")
                            .body(Body::from(connect_envelope(0x02, err.to_string().as_bytes())))
                            .unwrap();
                    }
                    let notify = {
                        let mut map = capture.invocations.lock();
                        map.entry(req_id)
                            .or_insert_with(|| Arc::new(tokio::sync::Notify::new()))
                            .clone()
                    };
                    let (tx, rx) =
                        tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(8);
                    tokio::spawn(async move {
                        let req_model = proto_len(1, b"grok-4.7");
                        let mut run_ready = proto_len(1, &req_model);
                        run_ready.extend(proto_len(17, b"fp-free"));
                        let _ = tx
                            .send(Ok(bytes::Bytes::from(connect_envelope(
                                0x00,
                                &proto_len(2, &run_ready),
                            ))))
                            .await;
                        notify.notified().await;

                        let txt = proto_len(1, b"FREE_FALLBACK_OK");
                        let stream_resp = proto_len(1, &txt);
                        let mut inv_resp = proto_len(1, b"inv-free");
                        inv_resp.extend(proto_len(2, &stream_resp));
                        let mut out = connect_envelope(0x00, &proto_len(3, &inv_resp));
                        let inv_end = proto_len(1, b"inv-free");
                        out.extend(connect_envelope(0x00, &proto_len(4, &inv_end)));
                        out.extend(connect_envelope(0x02, b"{}"));
                        let _ = tx.send(Ok(bytes::Bytes::from(out))).await;
                    });
                    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
                    return Response::builder()
                        .status(200)
                        .header("content-type", "application/connect+proto")
                        .body(Body::from_stream(stream))
                        .unwrap();
                }
                Response::builder().status(404).body(Body::empty()).unwrap()
            }
        })
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move {
        axum::serve(listener, upstream)
            .await
            .expect("serve Grok free-tier fixture");
    });

    let directory = tempfile::tempdir()?;
    sqlite_fixture::seed_database(directory.path()).await?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..Default::default()
    })
    .await?;
    install_distributed_vendor_plugin(&gateway, "xai-grok").await?;
    let provider = create_grok_provider(&gateway, "Grok Free".into(), url).await?;
    gateway.admin().sync_provider_models(&provider.id).await?;

    let route = gateway
        .admin()
        .create_model(serde_json::from_value(json!({
            "model_id": "grok-free-route",
            "purpose": "inference",
            "targets": [{
                "backend_kind": "provider",
                "provider_id": provider.id,
                "model": "grok-4.7",
                "enabled": true,
                "target_retry_budget": 0
            }]
        }))?)
        .await?;
    let key = gateway
        .admin()
        .create_api_key(serde_json::from_value(json!({
            "name": "Grok free key",
            "model_ids": [route.id],
            "transparent_injection_enabled": false
        }))?)
        .await?;

    let response = create_router(gateway.clone())
        .oneshot(
            Request::post("/v1/responses")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", key.token))
                .body(Body::from(
                    json!({
                        "model": "grok-free-route",
                        "stream": false,
                        "input": [user("hello free tier")],
                        "tools": [{
                            "type": "function",
                            "name": "Echo",
                            "description": "Echo text",
                            "parameters": {
                                "type": "object",
                                "properties": { "text": { "type": "string" } },
                                "required": ["text"]
                            }
                        }]
                    })
                    .to_string(),
                ))?,
        )
        .await?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert!(String::from_utf8_lossy(&bytes).contains("FREE_FALLBACK_OK"));

    let attempted = capture.run_requested.lock().clone();
    assert_eq!(
        attempted.len(),
        2,
        "expected initial attempt + 1 Free fallback"
    );
    assert_eq!(
        attempted[0].2,
        vec![
            ("context".into(), "256k".into()),
            ("reasoning_effort".into(), "high".into()),
            ("fast".into(), "true".into()),
        ]
    );
    assert_eq!(
        attempted[1].2,
        vec![
            ("context".into(), "256k".into()),
            ("reasoning_effort".into(), "medium".into()),
            ("fast".into(), "false".into()),
        ]
    );
    assert_eq!(
        capture.tool_param_top_keys.lock().as_slice(),
        &["jsonSchema".to_owned()],
        "xai-grok.wasm must wrap InferenceAgentTool.parameters in {{\"jsonSchema\": ...}}"
    );

    gateway.shutdown().await;
    server.abort();
    Ok(())
}
