use super::*;
use crate::{
    config::GatewayConfig,
    db::models::{CreateProviderRecord, UpsertOAuthCredential},
    provider_models::*,
    storage::SqliteStorage,
};
use axum::{
    Router,
    extract::ws::{Message, WebSocketUpgrade},
    routing::{get, post},
};
use serde_json::{Value, json};

async fn mock_codex(ws: WebSocketUpgrade) -> impl axum::response::IntoResponse {
    use stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot as response;
    ws.on_upgrade(|mut socket| async move {
        let Some(Ok(Message::Text(_))) = socket.recv().await else {
            panic!("missing Codex request")
        };
        let item = json!({
            "type":"message", "id":"reply", "role":"assistant", "status":"completed",
            "content":[{"type":"output_text", "text":"done", "annotations":[]}]
        });
        let created = response("resp_probe", "gpt-5", "in_progress", vec![], Value::Null, Value::Null, Value::Null);
        let usage = json!({
            "input_tokens":3, "output_tokens":1, "total_tokens":4,
            "input_tokens_details":{"cached_tokens":0}, "output_tokens_details":{"reasoning_tokens":0}
        });
        let completed = response("resp_probe", "gpt-5", "completed", vec![item.clone()], Value::Null, Value::Null, usage);
        for event in [
            json!({"type":"response.created", "response":created}),
            json!({"type":"response.output_item.added", "output_index":0, "item":item}),
            json!({"type":"response.output_item.done", "output_index":0, "item":item}),
            json!({"type":"response.completed", "response":completed}),
        ] {
            socket.send(Message::Text(event.to_string().into())).await.unwrap();
        }
    })
}

#[tokio::test]
async fn dedicated_vendors_use_isolated_conversations() -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let sessions = Arc::new(Mutex::new(Vec::new()));
    let captured = sessions.clone();
    let codex = move |headers: axum::http::HeaderMap, ws: WebSocketUpgrade| async move {
        captured.lock().unwrap().push(headers["session-id"].clone());
        mock_codex(ws).await
    };
    let command = concat!(
        "{\"type\":\"text-delta\",\"text\":\"done\"}\n",
        "{\"type\":\"finish\",\"finishReason\":\"stop\"}\n"
    );
    let app = Router::new()
        .route("/responses", get(codex))
        .route("/v1/chat/completions", post(|headers: axum::http::HeaderMap| async move {
            assert_eq!(headers["x-opencode-client"], "cli");
            assert!(headers.contains_key("traceparent"));
            let chunk = json!({
                "id":"chatcmpl-probe", "object":"chat.completion.chunk", "created":1,
                "model":"big-pickle", "choices":[{"index":0, "delta":{"role":"assistant", "content":"done"}, "finish_reason":"stop"}]
            });
            ([("content-type", "text/event-stream")], format!("data: {chunk}\n\ndata: [DONE]\n\n"))
        }))
        .route("/v1/generate", post(move || async move { command }))
        .route("/v1/fingerprint/record", post(|| async { "{}" }))
        .route("/v1/lifecycle-events", post(|| async { "{}" }))
        // 仅插件通过会话校验后的出站请求才返回 502，用于验证失败路径清理。
        .fallback(post(|uri: axum::http::Uri| async move {
            assert!(
                matches!(
                    uri.path(),
                    "/v1/messages"
                        | "/v1internal:streamGenerateContent"
                        | "/exa.api_server_pb.ApiServerService/AssignModel"
                        | "/exa.api_server_pb.ApiServerService/GetChatMessage"
                ),
                "unexpected path: {}",
                uri.path()
            );
            (axum::http::StatusCode::BAD_GATEWAY, "{}")
        }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let dir = tempfile::tempdir()?;
    let pool = crate::test_support::migrated_sqlite_file_pool(dir.path()).await?;
    let gw = Gateway::from_storage(
        GatewayConfig {
            data_dir: dir.path().into(),
            ..Default::default()
        },
        Arc::new(SqliteStorage::from_pool(pool.clone())),
    )
    .await?;
    for (vendor, channel, protocol, id) in [
        (
            "opencode-free",
            "default",
            "openai-compatible",
            "big-pickle",
        ),
        ("openai-codex", "codex", "open-responses", "gpt-5"),
        ("command-code", "default", "command-code", "command-r-plus"),
        ("devin", "devin", "devin", "gpt-5"),
        (
            "claude-code",
            "oauth",
            "anthropic-messages",
            "claude-sonnet-4-5",
        ),
        ("antigravity", "oauth", "google-gemini", "gemini-2.5-pro"),
    ] {
        crate::plugin::test_support::install_distributed_vendor(&gw, vendor).await?;
        let codex = channel == "codex";
        let oauth = codex || channel == "oauth";
        let base = format!("http://{address}");
        let p = gw
            .storage
            .providers()
            .create(CreateProviderRecord {
                name: vendor.into(),
                vendor: Some(vendor.into()),
                channel: Some(channel.into()),
                protocol: protocol.into(),
                base_url: base.clone(),
                preset_key: None,
                models_source: None,
                static_models: None,
                api_key: if oauth {
                    String::new()
                } else {
                    uuid::Uuid::new_v4().to_string()
                },
                adapter_credentials: "{}".into(),
                vendor_options: if codex {
                    json!({"websocket_url":format!("ws://{address}/responses")}).to_string()
                } else {
                    "{}".into()
                },
                auth_mode: if oauth { "oauth" } else { "apikey" }.into(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            })
            .await?;
        if oauth {
            gw.storage
                .oauth_credentials()
                .upsert(
                    &p.id,
                    UpsertOAuthCredential {
                        driver_key: vendor.into(),
                        scheme: "oauth_auth_code_pkce".into(),
                        access_token: uuid::Uuid::new_v4().to_string(),
                        expires_at: Some("2099-01-01T00:00:00Z".into()),
                        resource_url: Some(base),
                        subject_id: Some("probe".into()),
                        meta: (vendor == "antigravity")
                            .then(|| json!({"project_id":"test-project"}).to_string()),
                        ..Default::default()
                    },
                )
                .await?;
        }
        let ProviderModelMutation::Applied(model) = gw
            .storage
            .provider_models()
            .create(
                NewProviderModelRecord {
                    provider_id: p.id,
                    model_id: id.into(),
                    source_kind: ProviderModelSourceKind::Manual,
                    snapshot_state: SnapshotState::Unregistered,
                    source_metadata: None,
                    metadata_source_provider_id: None,
                    presence: ProviderModelPresence::Present,
                    selection_policy: ProviderModelSelectionPolicy::Auto,
                    metadata: ProviderModelMetadata {
                        modalities: Some(ModelModalities::text_only()),
                        ..ProviderModelMetadata::bare(id)
                    },
                },
                None,
            )
            .await?
        else {
            anyhow::bail!("model not created")
        };
        for _ in 0..if codex { 2 } else { 1 } {
            let mut sample = FingerprintSample {
                state: FingerprintSampleState::Skipped,
                finish_reason: None,
                http_status: None,
                valid: false,
            };
            let output = gw
                .sample(
                    &model,
                    "test".into(),
                    FingerprintEffort::Low,
                    &mut sample,
                    &gw.lifecycle.cancellation.child_token(),
                )
                .await;
            if matches!(vendor, "devin" | "claude-code" | "antigravity") {
                assert!(output.is_err());
                assert_eq!(sample.http_status, Some(502), "{vendor}: {output:?}");
            } else {
                assert_eq!(output, Ok("done".into()), "{vendor}: {sample:?}");
            }
            let count: i64 = sqlx::query_scalar(
                "SELECT (SELECT COUNT(*) FROM vendor_atomic_leases)
                      + (SELECT COUNT(*) FROM vendor_atomic_lineages)
                      + (SELECT COUNT(*) FROM vendor_atomic_cells WHERE principal <> '')
                      + (SELECT COUNT(*) FROM vendor_atomic_journal_pins)
                      + (SELECT COUNT(*) FROM vendor_atomic_journal_nodes)
                      + (SELECT COUNT(*) FROM turn_nodes)
                      + (SELECT COUNT(*) FROM interaction_observations)
                      + (SELECT COUNT(*) FROM project_spend)
                      + (SELECT COUNT(*) FROM api_key_spend)",
            )
            .fetch_one(&pool)
            .await?;
            assert_eq!(count, 0, "{vendor} left conversation or business records");
        }
    }
    server.abort();
    gw.shutdown().await;
    let ids = sessions.lock().unwrap();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);
    Ok(())
}
