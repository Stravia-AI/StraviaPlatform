use std::collections::BTreeMap;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use parking_lot::Mutex;
use serde_json::{Value, json};
use stravia_core::Gateway;
use stravia_core::admin::provider_allowance::{
    AllowanceCondition, AllowanceKind, ProviderAllowanceErrorCategory, ProviderAllowanceStatus,
};
use stravia_core::auth::types::{
    AuthSessionCandidate, OAuthCallbackMode, OAuthSessionStartOptions,
};
use stravia_core::config::GatewayConfig;
use stravia_core::db::models::{
    CreateApiKey, CreateProvider, CreateProviderRecord, CreateRoute, ProviderCredentialInput,
    ProviderSourceInput, UpsertOAuthCredential,
};
use stravia_core::provider_models::CreateManualProviderModel;
use stravia_core::storage::MemoryStorage;
use stravia_vendor_sdk::{Capability, DefaultModelsSource};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tower::ServiceExt;

use crate::vendor_observation::{
    finished_observation, observation_bundle_records, wire_payload_bytes,
};
use crate::vendor_plugin_artifacts::install_distributed_vendor_plugin;

#[derive(Clone, Debug)]
struct ObservedRequest {
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

#[derive(Clone)]
struct MockResponse {
    status: &'static str,
    content_type: &'static str,
    body: Vec<u8>,
}

impl MockResponse {
    fn json(body: Value) -> Self {
        Self::status_json("200 OK", body)
    }

    fn status_json(status: &'static str, body: Value) -> Self {
        Self {
            status,
            content_type: "application/json",
            body: serde_json::to_vec(&body).expect("fixture JSON"),
        }
    }

    fn bytes(content_type: &'static str, body: Vec<u8>) -> Self {
        Self {
            status: "200 OK",
            content_type,
            body,
        }
    }
}

async fn read_http_request(socket: &mut TcpStream) -> anyhow::Result<ObservedRequest> {
    let mut bytes = Vec::new();
    let mut scratch = [0_u8; 4096];
    let (header_end, content_length) = loop {
        let read = socket.read(&mut scratch).await?;
        anyhow::ensure!(read != 0, "local upstream closed before request headers");
        bytes.extend_from_slice(&scratch[..read]);
        if let Some(header_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            let header_text = std::str::from_utf8(&bytes[..header_end])?;
            let content_length = header_text
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            break (header_end + 4, content_length);
        }
        anyhow::ensure!(
            bytes.len() <= 4 * 1024 * 1024,
            "local upstream request headers too large"
        );
    };
    while bytes.len() < header_end + content_length {
        let read = socket.read(&mut scratch).await?;
        anyhow::ensure!(read != 0, "local upstream closed before request body");
        bytes.extend_from_slice(&scratch[..read]);
    }

    let header_text = std::str::from_utf8(&bytes[..header_end - 4])?;
    let mut lines = header_text.lines();
    let path = lines
        .next()
        .and_then(|line| line.split_ascii_whitespace().nth(1))
        .unwrap_or_default()
        .to_string();
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    Ok(ObservedRequest {
        path,
        headers,
        body: bytes[header_end..header_end + content_length].to_vec(),
    })
}

async fn local_upstream(
    request_count: usize,
    response: impl Fn(&ObservedRequest) -> MockResponse + Send + Sync + 'static,
) -> anyhow::Result<(
    String,
    tokio::task::JoinHandle<anyhow::Result<Vec<ObservedRequest>>>,
)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let response = Arc::new(response);
    let server = tokio::spawn(async move {
        let mut observed = Vec::with_capacity(request_count);
        for _ in 0..request_count {
            let (mut socket, _) = listener.accept().await?;
            let request = read_http_request(&mut socket).await?;
            let reply = response(&request);
            let head = format!(
                "HTTP/1.1 {}\r\ncontent-type: {}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                reply.status,
                reply.content_type,
                reply.body.len()
            );
            socket.write_all(head.as_bytes()).await?;
            socket.write_all(&reply.body).await?;
            observed.push(request);
        }
        Ok(observed)
    });
    Ok((format!("http://{address}"), server))
}

async fn gateway() -> anyhow::Result<(tempfile::TempDir, Gateway)> {
    let directory = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_path_buf(),
        ..Default::default()
    })
    .await?;
    Ok((directory, gateway))
}

struct CloudCatalogSource;

#[async_trait::async_trait]
impl stravia_core::provider_catalog::CatalogSource for CloudCatalogSource {
    async fn fetch_version(
        &self,
    ) -> anyhow::Result<stravia_core::provider_catalog::CatalogVersion> {
        Ok(stravia_core::provider_catalog::CatalogVersion {
            revision: "bootstrap".into(),
            generated_at: "test".into(),
        })
    }

    async fn fetch_canonical_models(&self) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("unexpected canonical catalog refresh")
    }

    async fn fetch_logo(&self, _provider_id: &str) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("unexpected catalog logo request")
    }

    async fn fetch_favicon(&self, _origin: &str) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("unexpected catalog favicon request")
    }
}

/// Provider scopes arrive through the base plugin's `sync-catalog` export and
/// land in the on-disk cache; tests seed the bootstrap revision directly so
/// cloud catalog enrichment stays offline.
fn seed_cloud_catalog_scopes(data_dir: &std::path::Path) -> anyhow::Result<()> {
    let body = serde_json::to_vec(&json!({
        "catalog-only-model": {
            "id": "catalog-only-model",
            "name": "Catalog-only cloud model",
            "modalities": {"input":["text"],"output":["text"]}
        }
    }))?;
    let directory = stravia_core::data_paths::DataPaths::new(data_dir)
        .catalog_root()
        .join("catalog/scopes/bootstrap");
    for provider_id in ["amazon-bedrock", "watsonx", "google-vertex"] {
        std::fs::create_dir_all(&directory)?;
        std::fs::write(directory.join(format!("{provider_id}.json")), &body)?;
    }
    Ok(())
}

async fn provider_route_and_key(
    gateway: &Gateway,
    name: &str,
    source: ProviderSourceInput,
    upstream_model: &str,
    credential: ProviderCredentialInput,
    vendor_options: serde_json::Map<String, Value>,
    mut model_metadata: Value,
) -> anyhow::Result<(String, String)> {
    model_metadata
        .as_object_mut()
        .expect("fixture model specification")
        .entry("modalities")
        .or_insert_with(|| json!({"input": ["text"], "output": ["text"]}));
    let provider = gateway
        .admin()
        .create_provider(CreateProvider {
            name: Some(format!("{name} provider")),
            source,
            credential,
            vendor_options,
            proxy_mode: "none".to_string(),
        })
        .await?;
    gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            upstream_model,
            CreateManualProviderModel {
                metadata: model_metadata,
                template_id: None,
            },
        )
        .await?;
    let route = gateway
        .admin()
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: format!("{name}-route"),
            display_name: None,
            balance: None,
            targets: vec![stravia_core::db::models::CreateTarget {
                provider_id: provider.id.clone(),
                worker_id: None,
                worker_engine_id: None,
                model: upstream_model.to_string(),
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
        .await?;
    let project = gateway
        .admin()
        .create_project(stravia_core::db::models::CreateProject {
            name: format!("{name} project"),
            model_ids: vec![route.id.clone().into()],
            ..Default::default()
        })
        .await?;
    let key = gateway
        .admin()
        .create_api_key(CreateApiKey {
            key: None,
            name: format!("{name} key"),
            project_id: Some(project.id),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: false,
            spend_limit: None,
        })
        .await?;
    Ok((route.model_id.into(), key.token))
}

async fn chat(gateway: Gateway, token: &str, body: Value) -> anyhow::Result<(StatusCode, Value)> {
    chat_with_headers(gateway, token, body, &[]).await
}

async fn chat_with_headers(
    gateway: Gateway,
    token: &str,
    body: Value,
    headers: &[(String, String)],
) -> anyhow::Result<(StatusCode, Value)> {
    let mut request = Request::post("/v1/chat/completions")
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json");
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let response = stravia_core::proxy::server::create_router(gateway)
        .oneshot(request.body(Body::from(serde_json::to_vec(&body)?))?)
        .await?;
    let status = response.status();
    let body = to_bytes(response.into_body(), 16 * 1024 * 1024).await?;
    let value = serde_json::from_slice(&body)
        .unwrap_or_else(|_| json!({"non_json_body": String::from_utf8_lossy(&body).into_owned()}));
    Ok((status, value))
}

fn standard_client_request(model: &str) -> Value {
    json!({
        "model": model,
        "stream": false,
        "messages": [{"role": "user", "content": "Use the lookup tool."}],
        "reasoning_effort": "high",
        "tools": [{
            "type": "function",
            "function": {
                "name": "lookup",
                "description": "look up a value",
                "parameters": {
                    "type": "object",
                    "properties": {"key": {"type": "string"}},
                    "required": ["key"]
                }
            }
        }],
        "tool_choice": "auto"
    })
}

#[tokio::test]
async fn builtin_api_credentials_preserve_existing_connection_field_names() -> anyhow::Result<()> {
    for (vendor, protocol, header) in [
        ("openai", "openai-compatible", "authorization"),
        ("anthropic", "anthropic-messages", "x-api-key"),
    ] {
        let (base_url, server) = local_upstream(1, move |_| {
            MockResponse::json(if vendor == "anthropic" {
                json!({"id":"msg-auth","type":"message","role":"assistant","model":"upstream-model",
                    "content":[{"type":"text","text":"authenticated"}],"stop_reason":"end_turn",
                    "usage":{"input_tokens":1,"output_tokens":1}})
            } else {
                stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot(
                    "resp-auth", "upstream-model", "completed",
                    vec![json!({"id":"msg-auth","type":"message","role":"assistant","status":"completed",
                        "content":[{"type":"output_text","text":"authenticated","annotations":[]}]})],
                    Value::Null, Value::Null, Value::Null,
                )
            })
        }).await?;
        let (_directory, gateway) = gateway().await?;
        let (route, token) = provider_route_and_key(
            &gateway,
            vendor,
            ProviderSourceInput::Custom {
                vendor: vendor.into(),
                channel: "default".into(),
                protocol: Some(protocol.into()),
                base_url,
                models_source: None,
                static_models: None,
            },
            "upstream-model",
            ProviderCredentialInput::ApiKey {
                value: "legacy-contract-key".into(),
            },
            Default::default(),
            json!({"id":"upstream-model","name":"upstream-model"}),
        )
        .await?;
        let (status, response) = chat(
            gateway,
            &token,
            json!({"model":route,"messages":[{"role":"user","content":"hello"}]}),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{vendor}: {response}");
        assert_eq!(
            response["choices"][0]["message"]["content"],
            "authenticated"
        );
        let requests = server.await??;
        assert_eq!(
            requests[0].headers.get(header).map(String::as_str),
            Some(if vendor == "openai" {
                "Bearer legacy-contract-key"
            } else {
                "legacy-contract-key"
            }),
        );
    }
    Ok(())
}

#[tokio::test]
async fn openai_responses_preserves_inline_and_file_audio_in_real_wasm() -> anyhow::Result<()> {
    let (base_url, server) = local_upstream(2, |_| {
        MockResponse::json(
            stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot(
                "resp-audio",
                "audio-model",
                "completed",
                vec![json!({
                    "id":"msg-audio","type":"message","role":"assistant","status":"completed",
                    "content":[{"type":"output_text","text":"ok","annotations":[]}]
                })],
                Value::Null,
                Value::Null,
                Value::Null,
            ),
        )
    })
    .await?;
    let (_directory, gateway) = gateway().await?;
    let (route, token) = provider_route_and_key(
        &gateway,
        "openai",
        ProviderSourceInput::Custom {
            vendor: "openai".into(),
            channel: "default".into(),
            protocol: Some("openai-compatible".into()),
            base_url,
            models_source: None,
            static_models: None,
        },
        "audio-model",
        ProviderCredentialInput::ApiKey {
            value: "local-contract-token".into(),
        },
        Default::default(),
        json!({
            "id": "audio-model", "name": "audio-model",
            "modalities": {"input": ["text", "audio"], "output": ["text"]}
        }),
    )
    .await?;
    let content = json!([
        {"type":"input_audio","audio_url":"data:audio/wav;base64,UklGRiYAAABXQVZFZm10IBAAAAABAAEAQB8AAEAfAAABAAgAZGF0YQIAAACAgA=="},
        {"type":"input_text","text":"Compare these recordings."},
        {"type":"input_audio","file_id":"file-Audio42"}
    ]);
    let inputs = [
        content,
        json!([{"type":"input_audio","audio_url":"data:audio/ogg;base64,T2dnUwAC"}]),
    ];
    let router = stravia_core::proxy::server::create_router(gateway);
    for content in &inputs {
        let body = json!({
            "model": route, "stream": false,
            "input": [{"role": "user", "content": content}]
        });
        let response = router
            .clone()
            .oneshot(
                Request::post("/v1/responses")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&body)?))?,
            )
            .await?;
        let status = response.status();
        let body = to_bytes(response.into_body(), 16 * 1024 * 1024).await?;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    }
    for (request, content) in server.await??.into_iter().zip(inputs) {
        assert_eq!(request.path, "/v1/responses");
        let upstream: Value = serde_json::from_slice(&request.body)?;
        assert_eq!(upstream["input"][0]["role"], "user");
        assert_eq!(upstream["input"][0]["content"], content);
    }
    Ok(())
}

#[tokio::test]
async fn openrouter_session_identity_is_host_owned_and_not_sent_to_other_profiles()
-> anyhow::Result<()> {
    for vendor in ["openrouter", "custom"] {
        let (base_url, server) = local_upstream(1, |_| {
            MockResponse::json(json!({
                "id":"chat-session","object":"chat.completion","model":"upstream-model",
                "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}
            }))
        }).await?;
        let (_directory, gateway) = gateway().await?;
        let (route, token) = provider_route_and_key(
            &gateway,
            vendor,
            ProviderSourceInput::Custom {
                vendor: vendor.into(),
                channel: "default".into(),
                protocol: Some("openai-compatible".into()),
                base_url,
                models_source: None,
                static_models: None,
            },
            "upstream-model",
            ProviderCredentialInput::ApiKey {
                value: "synthetic-key".into(),
            },
            Default::default(),
            json!({"id":"upstream-model","name":"upstream-model"}),
        )
        .await?;
        let (status, response) = chat_with_headers(
            gateway,
            &token,
            json!({"model":route,"messages":[{"role":"user","content":"hello"}],
                "session_id":"forged-body-session","request_id":"forged-request"}),
            &[("x-session-id".into(), "forged-header-session".into())],
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{vendor}: {response}");
        let requests = server.await??;
        let session = requests[0].headers.get("x-session-id");
        if vendor == "openrouter" {
            let session = session.expect("host session");
            assert_eq!(session.len(), 64);
            assert!(
                session
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
            );
        } else {
            assert!(session.is_none());
        }
        let body: Value = serde_json::from_slice(&requests[0].body)?;
        assert!(body.get("session_id").is_none());
        assert!(body.get("request_id").is_none());
    }
    Ok(())
}

#[tokio::test]
async fn custom_compatible_connection_can_call_an_explicit_local_upstream_without_credentials()
-> anyhow::Result<()> {
    let (base_url, server) = local_upstream(1, |_| MockResponse::json(json!({
        "id":"chat-local","object":"chat.completion","model":"local-model",
        "choices":[{"index":0,"message":{"role":"assistant","content":"local answer"},"finish_reason":"stop"}]
    }))).await?;
    let (_directory, gateway) = gateway().await?;
    let (route, token) = provider_route_and_key(
        &gateway,
        "local-compatible",
        ProviderSourceInput::Custom {
            vendor: "custom".into(),
            channel: "default".into(),
            protocol: Some("openai-compatible".into()),
            base_url,
            models_source: None,
            static_models: None,
        },
        "local-model",
        ProviderCredentialInput::None,
        Default::default(),
        json!({"id":"local-model","name":"local-model"}),
    )
    .await?;
    install_distributed_vendor_plugin(&gateway, "openai-codex").await?;
    let codex_headers = [
        "x-codex-beta-features",
        "x-codex-installation-id",
        "x-codex-turn-metadata",
        "x-codex-turn-state",
        "x-codex-window-id",
        "x-openai-subagent",
    ];
    let mut client_headers: Vec<_> = codex_headers
        .iter()
        .map(|name| (name.to_ascii_uppercase(), "other-channel-context".into()))
        .collect();
    client_headers.push(("cookie".into(), "client-session=never-upstream".into()));
    let (status, response) = chat_with_headers(
        gateway,
        &token,
        json!({"model":route,"messages":[{"role":"user","content":"hello"}]}),
        &client_headers,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["choices"][0]["message"]["content"], "local answer");
    let requests = server.await??;
    assert!(!requests[0].headers.contains_key("authorization"));
    assert!(!requests[0].headers.contains_key("cookie"));
    for name in codex_headers {
        assert!(
            !requests[0].headers.contains_key(name),
            "custom target forwarded {name}"
        );
    }
    Ok(())
}

struct StandardCase {
    name: &'static str,
    vendor: &'static str,
    protocol: &'static str,
    response: Value,
    request_assertion: fn(&Value),
}

#[tokio::test]
async fn supplemental_discovery_discards_legacy_flags_and_preserves_modalities()
-> anyhow::Result<()> {
    let (base_url, server) = local_upstream(1, |_| MockResponse::json(json!({"data":[
        {"id":"generic-model","tool_call":true,"reasoning":true,"attachment":true,"structured_output":true},
        {"id":"minimax-m3","tool_call":true,"reasoning":true,"attachment":true,"structured_output":true},
        {"id":"explicitly-disabled","tool_call":false,"reasoning":false,
            "capabilities":["tools","reasoning"]},
        {"id":"capabilities-only","capabilities":["image_input","structured_output"],"context_window":16384}
    ]}))).await?;
    let (_directory, gateway) = gateway().await?;
    let provider = gateway
        .admin()
        .create_provider(CreateProvider {
            name: Some("Discovery specifications".into()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".into(),
                channel: "default".into(),
                protocol: Some("openai-compatible".into()),
                base_url,
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::ApiKey {
                value: "fixture-key".into(),
            },
            vendor_options: Default::default(),
            proxy_mode: "none".to_string(),
        })
        .await?;
    gateway.admin().sync_provider_models(&provider.id).await?;
    let generic = gateway
        .admin()
        .get_provider_model(&provider.id, "generic-model")
        .await?;
    assert!(generic.metadata.reasoning_efforts.is_none());
    assert!(!generic.metadata.extensions.contains_key("tool_call"));
    assert!(!generic.metadata.extensions.contains_key("reasoning"));
    let minimax = gateway
        .admin()
        .get_provider_model(&provider.id, "minimax-m3")
        .await?;
    assert_eq!(
        minimax.metadata.reasoning_efforts.as_deref(),
        Some(&["none".to_string(), "high".to_string()][..])
    );
    assert!(!minimax.metadata.extensions.contains_key("tool_call"));
    let disabled = gateway
        .admin()
        .get_provider_model(&provider.id, "explicitly-disabled")
        .await?;
    assert!(!disabled.metadata.extensions.contains_key("reasoning"));
    let inferred = gateway
        .admin()
        .get_provider_model(&provider.id, "capabilities-only")
        .await?;
    assert_eq!(
        inferred
            .metadata
            .limit
            .as_ref()
            .and_then(|limit| limit.context),
        Some(16384)
    );
    assert_eq!(
        inferred
            .metadata
            .modalities
            .as_ref()
            .expect("discovered input")
            .input,
        ["image"]
    );
    server.await??;
    Ok(())
}

#[tokio::test]
async fn discovery_declared_context_window_overrides_catalog_defaults() -> anyhow::Result<()> {
    // Canonical `openai/gpt-5.2-codex` 声明 limit {context:400000,input:272000,
    // output:128000}；上游直接声明的 context_window 覆盖 context，上游未声明
    // 的 input/output 默认配额随旧窗口一并失效。第二次上游声明值变化时，
    // 未被用户接管的记录持续跟随刷新。
    let calls = AtomicUsize::new(0);
    let (base_url, server) = local_upstream(2, move |_| {
        let context = if calls.fetch_add(1, Ordering::SeqCst) == 0 {
            272000
        } else {
            305000
        };
        MockResponse::json(json!({"data":[
            {"id":"gpt-5.2-codex","context_window":context}
        ]}))
    })
    .await?;
    let (_directory, gateway) = gateway().await?;
    let provider = gateway
        .admin()
        .create_provider(CreateProvider {
            name: Some("Discovery declared specifications".into()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".into(),
                channel: "default".into(),
                protocol: Some("openai-compatible".into()),
                base_url,
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::ApiKey {
                value: "fixture-key".into(),
            },
            vendor_options: Default::default(),
            proxy_mode: "none".to_string(),
        })
        .await?;
    gateway.admin().sync_provider_models(&provider.id).await?;

    let overridden = gateway
        .admin()
        .get_provider_model(&provider.id, "gpt-5.2-codex")
        .await?;
    let limit = overridden.metadata.limit.expect("canonical limit");
    assert_eq!(limit.context, Some(272_000));

    // 未被用户接管的已同步记录跟随上游声明值刷新。
    gateway.admin().sync_provider_models(&provider.id).await?;
    let refreshed = gateway
        .admin()
        .get_provider_model(&provider.id, "gpt-5.2-codex")
        .await?;
    assert_eq!(
        refreshed.metadata.limit.and_then(|limit| limit.context),
        Some(305_000)
    );
    server.await??;
    Ok(())
}

#[tokio::test]
async fn google_protocol_alias_preserves_query_authentication() -> anyhow::Result<()> {
    let (base_url, server) = local_upstream(1, |_| MockResponse::json(json!({
        "responseId":"google-auth","modelVersion":"gemini-fixture",
        "candidates":[{"content":{"role":"model","parts":[{"text":"authenticated"}]},"finishReason":"STOP"}]
    }))).await?;
    let (_directory, gateway) = gateway().await?;
    let (route, token) = provider_route_and_key(
        &gateway,
        "google-auth",
        ProviderSourceInput::Custom {
            vendor: "google".into(),
            channel: "default".into(),
            protocol: Some("google-gemini".into()),
            base_url,
            models_source: None,
            static_models: None,
        },
        "gemini-fixture",
        ProviderCredentialInput::ApiKey {
            value: "google-fixture-key".into(),
        },
        Default::default(),
        json!({"id":"gemini-fixture","name":"Gemini fixture"}),
    )
    .await?;
    let (status, response) = chat(
        gateway,
        &token,
        json!({"model":route,"messages":[{"role":"user","content":"hello"}]}),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{response}");
    let requests = server.await??;
    let target = url::Url::parse(&format!("http://localhost{}", requests[0].path))?;
    assert!(
        target
            .query_pairs()
            .any(|(key, value)| key == "key" && value == "google-fixture-key")
    );
    assert!(!requests[0].headers.contains_key("authorization"));
    Ok(())
}

#[tokio::test]
async fn new_supplier_installation_does_not_report_an_incompatible_update() -> anyhow::Result<()> {
    let (_directory, gateway) = gateway().await?;
    let component = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../target/vendor-test-fixtures/lifecycle-v1.wasm"),
    )?;
    let preview = gateway.admin().preview_vendor_plugin(component).await?;
    assert!(!preview.cancels_active_operations);
    assert!(preview.discarded_data.is_empty());
    Ok(())
}

#[tokio::test]
async fn removed_base_profile_keeps_its_unavailable_route_visible_after_update_and_restart()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..Default::default()
    })
    .await?;
    let mut routes = Vec::new();
    for name in ["removed-deepseek-a", "removed-deepseek-b"] {
        let (route, _token) = provider_route_and_key(
            &gateway,
            name,
            ProviderSourceInput::Custom {
                vendor: "deepseek".into(),
                channel: "default".into(),
                protocol: Some("openai-compatible".into()),
                base_url: "http://127.0.0.1:9".into(),
                models_source: Some("http://127.0.0.1:10/models?region=test".into()),
                static_models: None,
            },
            "deepseek-chat",
            ProviderCredentialInput::ApiKey {
                value: "local-fixture-key".into(),
            },
            Default::default(),
            json!({"id":"deepseek-chat","name":"DeepSeek"}),
        )
        .await?;
        routes.push(route);
    }
    let component = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../target/vendor-test-fixtures/lifecycle-base-local.wasm"),
    )?;
    let preview = gateway.admin().preview_vendor_plugin(component).await?;
    assert_eq!(
        preview
            .removed_network_permissions
            .iter()
            .filter(|origin| origin.as_str() == "http://127.0.0.1:9")
            .count(),
        1
    );
    assert_eq!(
        preview
            .removed_network_permissions
            .iter()
            .filter(|origin| origin.as_str() == "http://127.0.0.1:10")
            .count(),
        1
    );
    assert!(routes.iter().all(|route| {
        preview
            .affected_bindings
            .iter()
            .any(|impact| impact.route_id == *route)
    }));
    let updated = gateway
        .admin()
        .confirm_vendor_plugin(stravia_core::plugin::ConfirmPluginUpdate {
            preview_id: preview.id,
            allow_data_discard: true,
        })
        .await?;
    assert!(routes.iter().all(|route| {
        updated
            .affected_bindings
            .iter()
            .any(|impact| impact.route_id == *route)
    }));
    drop(gateway);
    let restarted = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..Default::default()
    })
    .await?;
    let installed = restarted.admin().list_vendor_plugins().await?;
    let base = installed
        .iter()
        .find(|plugin| plugin.vendor_id == "base")
        .unwrap();
    assert!(routes.iter().all(|route| {
        base.affected_bindings
            .iter()
            .any(|impact| impact.route_id == *route)
    }));
    Ok(())
}

fn assert_openai_standard_request(body: &Value) {
    assert_eq!(body["reasoning_effort"], "high");
    assert_eq!(body["tools"][0]["function"]["name"], "lookup");
}

fn assert_responses_standard_request(body: &Value) {
    assert_eq!(body["reasoning"]["effort"], "high");
    assert_eq!(body["tools"][0]["name"], "lookup");
    assert_eq!(body["tools"][0]["strict"], false);
}

fn assert_anthropic_standard_request(body: &Value) {
    assert!(body.get("thinking").is_some() || body.pointer("/output_config/effort").is_some());
    assert_eq!(body["tools"][0]["name"], "lookup");
}

fn assert_native_anthropic_summary_request(body: &Value) {
    assert_anthropic_standard_request(body);
    assert_eq!(body["thinking"]["display"], "summarized");
    assert_eq!(body["output_config"]["effort"], "high");
}

fn assert_gemini_standard_request(body: &Value) {
    assert_eq!(
        body.pointer("/generationConfig/thinkingConfig/thinkingLevel"),
        Some(&json!("HIGH"))
    );
    assert_eq!(
        body["tools"][0]["functionDeclarations"][0]["name"],
        "lookup"
    );
}

#[tokio::test]
async fn fresh_inventory_persists_only_the_bundled_base_artifact() -> anyhow::Result<()> {
    let (directory, gateway) = gateway().await?;
    let packages = gateway.admin().list_vendor_plugins().await?;
    assert_eq!(packages.len(), 1);
    assert_eq!(packages[0].vendor_id, "base");
    assert_eq!(packages[0].status, "ready");
    let artifact_directory = stravia_core::data_paths::DataPaths::new(directory.path())
        .plugins()
        .join("artifacts");
    use stravia_runtime_contract::protocol::ir::canonical::{hash_bytes, hash_hex};
    let expected = artifact_directory.join(format!("{}.wasm", packages[0].digest));
    for entry in std::fs::read_dir(&artifact_directory)? {
        let path = entry?.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "wasm")
        {
            assert_eq!(path, expected, "unexpected plugin artifact");
        }
    }
    let bytes = std::fs::read(expected)?;
    assert_eq!(hash_hex(&hash_bytes(&bytes)), packages[0].digest);
    let metadata = gateway.admin().list_vendor_metadata().await?;
    let profiles: Vec<_> = metadata.iter().map(|card| &card.descriptor).collect();
    for provider_id in ["command-code", "devin", "openai-codex", "xai-grok"] {
        assert!(
            profiles
                .iter()
                .all(|profile| profile.provider_id != provider_id),
            "fresh Gateway unexpectedly exposes dedicated provider profile {provider_id}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn manually_installed_dedicated_packages_keep_complete_profiles() -> anyhow::Result<()> {
    let (_directory, gateway) = gateway().await?;
    for vendor_id in ["command-code", "devin", "openai-codex", "xai-grok"] {
        let installed = install_distributed_vendor_plugin(&gateway, vendor_id).await?;
        assert_eq!(installed.vendor_id, vendor_id);
        assert_eq!(installed.source, stravia_core::plugin::PluginSource::Local);
        assert_eq!(installed.status, "ready");
    }

    let metadata = gateway.admin().list_vendor_metadata().await?;
    let profiles: Vec<_> = metadata.iter().map(|card| &card.descriptor).collect();
    let profile = |provider_id: &str| {
        profiles
            .iter()
            .find(|profile| profile.provider_id == provider_id)
            .unwrap_or_else(|| panic!("missing effective provider profile {provider_id}"))
    };
    let openai = profile("openai");
    assert_eq!(openai.catalog_id.as_deref(), Some("openai"));
    assert!(
        openai
            .channels
            .iter()
            .any(|channel| channel.id == "default")
    );
    assert!(openai.channels.iter().all(|channel| channel.id != "codex"));
    let xai = profile("xai");
    assert_eq!(xai.catalog_id.as_deref(), Some("xai"));
    assert!(xai.channels.iter().any(|channel| channel.id == "default"));
    assert!(xai.channels.iter().all(|channel| channel.id != "grok"));
    for (provider_id, catalog_id, channel_id) in [
        ("openai-codex", "openai", "codex"),
        ("xai-grok", "xai", "grok"),
        ("command-code", "commandcode", "default"),
        ("devin", "devin", "devin"),
    ] {
        let dedicated = profile(provider_id);
        assert_eq!(dedicated.catalog_id.as_deref(), Some(catalog_id));
        assert_eq!(
            dedicated
                .channels
                .iter()
                .map(|channel| channel.id.as_str())
                .collect::<Vec<_>>(),
            [channel_id]
        );
    }

    Ok(())
}

#[tokio::test]
async fn management_metadata_reports_each_cards_loaded_plugin_and_keeps_runtime_identity()
-> anyhow::Result<()> {
    let (catalog_url, catalog_server) = local_upstream(6, |request| {
        if request.path.ends_with("/version.json") {
            MockResponse::json(json!({"revision":"picker-cards","generated_at":"2026-10-22"}))
        } else if request.path.ends_with("/providers.json") {
            MockResponse::json(json!({
                "commandcode":{
                    "id":"commandcode","name":"CommandCode","npm":"@ai-sdk/openai-compatible",
                    "api":"https://api.commandcode.ai/provider/v1"
                },
                "openai":{
                    "id":"openai","name":"OpenAI","npm":"@ai-sdk/openai",
                    "api":"https://api.openai.com/v1"
                },
                "xai":{
                    "id":"xai","name":"xAI","npm":"@ai-sdk/xai",
                    "api":"https://api.x.ai/v1"
                }
            }))
        } else if request.path.ends_with("/models.json") {
            MockResponse::json(json!({"openai/test":{"id":"openai/test","name":"Catalog model"}}))
        } else {
            panic!("unexpected catalog request {}", request.path);
        }
    })
    .await?;
    let directory = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_path_buf(),
        catalog_base_url: Some(catalog_url),
        ..Default::default()
    })
    .await?;
    gateway.catalog_sync.refresh().await?;
    catalog_server.await??;
    let base_command = gateway.admin().vendor_metadata("commandcode")?;
    for vendor_id in ["command-code", "openai-codex", "xai-grok"] {
        install_distributed_vendor_plugin(&gateway, vendor_id).await?;
    }
    let plugins = gateway.admin().list_vendor_plugins().await?;
    let cards = gateway.admin().list_selectable_vendor_metadata().await?;
    assert!(
        cards
            .iter()
            .all(|card| card.descriptor.provider_id != "commandcode"),
        "the external card replaces the matching base choice"
    );
    let metadata = gateway.admin().list_vendor_metadata().await?;
    let retained_base = metadata
        .iter()
        .find(|card| card.descriptor.provider_id == "commandcode")
        .expect("saved base connections still need their complete configuration descriptor");
    assert_eq!(retained_base.plugin.id, "base");
    assert_eq!(retained_base.descriptor, base_command);

    let provider_ids = cards
        .iter()
        .map(|card| card.descriptor.provider_id.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        provider_ids.len(),
        cards.len(),
        "no base card may duplicate an external one"
    );
    for card in &cards {
        let plugin = plugins
            .iter()
            .find(|plugin| plugin.vendor_id == card.plugin.id)
            .unwrap_or_else(|| panic!("card {} names an uninstalled plugin", card.plugin.id));
        assert_eq!(plugin.status, "ready");
        assert_eq!(plugin.name, card.plugin.name);
    }

    let card = |provider_id: &str| {
        cards
            .iter()
            .find(|card| card.descriptor.provider_id == provider_id)
            .unwrap_or_else(|| panic!("missing provider card {provider_id}"))
    };
    let command_code = card("command-code");
    assert_eq!(command_code.plugin.id, "command-code");
    assert_eq!(command_code.plugin.name, "Command Code");
    assert_eq!(
        command_code.descriptor.catalog_id.as_deref(),
        Some("commandcode")
    );
    assert_eq!(command_code.descriptor.display_name, "CommandCode");

    let openai = card("openai");
    assert_eq!(openai.plugin.id, "base");
    assert_eq!(openai.plugin.name, "Stravia Base Providers");
    let codex = card("openai-codex");
    assert_eq!(codex.plugin.id, "openai-codex");
    assert_eq!(codex.descriptor.catalog_id.as_deref(), Some("openai"));
    assert_eq!(codex.descriptor.display_name, "OpenAI Codex");
    let xai = card("xai");
    assert_eq!(xai.plugin.id, "base");
    let grok = card("xai-grok");
    assert_eq!(grok.plugin.id, "xai-grok");
    assert_eq!(grok.descriptor.display_name, "xAI Grok");

    // API-key and OAuth entries of one directory identity are different
    // channels, so neither replaces the other.
    for (api, dedicated, api_channel, dedicated_channel) in [
        (openai, codex, "default", "codex"),
        (xai, grok, "default", "grok"),
    ] {
        assert_eq!(api.descriptor.catalog_id, dedicated.descriptor.catalog_id);
        assert!(
            api.descriptor
                .channels
                .iter()
                .any(|channel| channel.id == api_channel)
        );
        assert_eq!(
            dedicated
                .descriptor
                .channels
                .iter()
                .map(|channel| channel.id.as_str())
                .collect::<Vec<_>>(),
            [dedicated_channel]
        );
    }

    // The overlay is management-only: runtime profiles stay the raw ones.
    for provider_id in ["command-code", "openai", "openai-codex", "xai", "xai-grok"] {
        assert_eq!(
            card(provider_id).descriptor,
            gateway.admin().vendor_metadata(provider_id)?,
            "runtime profile {provider_id} must not carry the picker overlay"
        );
    }
    Ok(())
}

/// Exercise the embedded component so an omitted allowance capability or
/// network declaration cannot pass through parser-only tests.
#[tokio::test]
async fn base_cline_pass_allowance_reads_usage_limits_and_reports_window_quotas()
-> anyhow::Result<()> {
    let (_directory, gateway) = gateway().await?;
    let served = AtomicUsize::new(0);
    // 每次刷新先读 usage-limits，成功后再读 /users/me/plan；第二次刷新在
    // usage-limits 就失败，不会发出套餐请求，共 3 个请求。
    let (base_url, server) = local_upstream(3, {
        move |request: &ObservedRequest| {
            if request.path == "/api/v1/users/me/plan" {
                return MockResponse::json(json!({
                    "success": true,
                    "data": {"plan": {"id": "plan-1", "displayName": "ClinePass Monthly"}}
                }));
            }
            if served.fetch_add(1, Ordering::SeqCst) == 0 {
                MockResponse::json(json!({
                    "success": true,
                    "data": {
                        "limits": [
                            {
                                "type": "five_hour",
                                "percentUsed": 12.5,
                                "resetsAt": "2026-09-27T20:00:00Z"
                            },
                            {
                                "type": "weekly",
                                "percentUsed": 95,
                                "resetsAt": "2026-10-01T00:00:00Z"
                            }
                        ]
                    }
                }))
            } else {
                MockResponse::json(json!({
                    "success": false,
                    "error": {"message": "quota backend offline"}
                }))
            }
        }
    })
    .await?;
    let provider = gateway
        .admin()
        .create_provider(CreateProvider {
            name: Some("Cline Pass allowance".into()),
            source: ProviderSourceInput::Custom {
                vendor: "cline-pass".into(),
                channel: "default".into(),
                protocol: Some("openai-compatible".into()),
                base_url: format!("{base_url}/api/v1"),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::ApiKey {
                value: "cline-pass-contract-key".into(),
            },
            vendor_options: Default::default(),
            proxy_mode: "none".to_string(),
        })
        .await?;

    let snapshot = gateway
        .admin()
        .refresh_provider_allowance(&provider.id)
        .await?
        .expect("base cline-pass profile must answer allowance refreshes");
    assert_eq!(snapshot.status, ProviderAllowanceStatus::Fresh);
    assert_eq!(snapshot.error, None);
    assert_eq!(snapshot.plan_label.as_deref(), Some("ClinePass Monthly"));
    let five_hour = snapshot
        .allowances
        .iter()
        .find(|allowance| allowance.key == "five_hour")
        .expect("five-hour quota window");
    assert_eq!(five_hour.kind, AllowanceKind::QuotaWindow);
    assert_eq!(five_hour.used_percent, Some(12.5));
    assert_eq!(five_hour.window_seconds, Some(18_000));
    assert_eq!(five_hour.reset_at, Some(1_790_539_200_000));
    assert_eq!(five_hour.condition, Some(AllowanceCondition::Normal));
    let weekly = snapshot
        .allowances
        .iter()
        .find(|allowance| allowance.key == "weekly")
        .expect("weekly quota window");
    assert_eq!(weekly.kind, AllowanceKind::QuotaWindow);
    assert_eq!(weekly.used_percent, Some(95.0));
    assert_eq!(weekly.window_seconds, Some(604_800));
    assert_eq!(weekly.reset_at, Some(1_790_812_800_000));
    assert_eq!(weekly.condition, Some(AllowanceCondition::Tight));

    // A rejected envelope must surface as a stale snapshot with a classified
    // error and keep the last-good windows, never as a fabricated success.
    let stale = gateway
        .admin()
        .refresh_provider_allowance(&provider.id)
        .await?
        .expect("upstream rejection still returns the last-good snapshot");
    assert_eq!(stale.status, ProviderAllowanceStatus::Stale);
    assert_eq!(
        stale.error.map(|error| error.category),
        Some(ProviderAllowanceErrorCategory::UpstreamUnavailable)
    );
    assert_eq!(
        stale
            .allowances
            .iter()
            .map(|allowance| allowance.key.as_str())
            .collect::<Vec<_>>(),
        ["five_hour", "weekly"]
    );

    let observed = server.await??;
    assert_eq!(
        observed
            .iter()
            .map(|request| request.path.as_str())
            .collect::<Vec<_>>(),
        [
            "/api/v1/users/me/plan/usage-limits",
            "/api/v1/users/me/plan",
            "/api/v1/users/me/plan/usage-limits",
        ]
    );
    for request in &observed {
        assert_eq!(
            request.headers.get("authorization").map(String::as_str),
            Some("Bearer cline-pass-contract-key")
        );
    }
    Ok(())
}

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Mutex as MiniMaxMutex;
use std::time::Duration;

use stravia_runtime_contract::{CancellationToken, Deadline};
use stravia_vendor_runtime::{
    HostFailure, HostHttpResponse, HostServices, HostWebSocket, LoadedPlugin, LogLevel,
    OperationScope, RuntimeError, RuntimeEvent, VendorRuntime,
};
use stravia_vendor_sdk::net::{self, ConnectRequest, Field, Options, Request as HttpRequest};
use stravia_vendor_sdk::{
    AllowanceItem, AllowanceResponse, ErrorKind, OperationInput, OperationOutput, ProviderSnapshot,
};

const MINIMAX_INTERVAL_RESET: i64 = 4_102_444_800_000;
const MINIMAX_WEEKLY_RESET: i64 = 4_102_963_200_000;
const MINIMAX_PROFILES: [(&str, &str); 2] = [
    (
        "minimax-coding-plan",
        "https://api.minimax.io/backend/account/token_plan/remains_percent",
    ),
    (
        "minimax-cn-coding-plan",
        "https://api.minimax.cn/backend/account/token_plan/remains_percent",
    ),
];

fn minimax_artifact() -> PathBuf {
    if let Some(path) = std::env::var_os("STRAVIA_BASE_COMPONENT_PATH") {
        return path.into();
    }
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .join("target/vendor-plugins");
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(directory.join("manifest.json"))
            .expect("build the bundled base component with stravia-build-vendors first"),
    )
    .expect("vendor plugin manifest JSON");
    let record = manifest
        .as_array()
        .expect("vendor plugin manifest records")
        .iter()
        .find(|record| record["vendor_id"] == "base")
        .expect("base component in vendor plugin manifest");
    directory.join(record["file"].as_str().expect("base component filename"))
}

async fn load_minimax_plugin() -> (VendorRuntime, LoadedPlugin) {
    let cache = std::env::var_os("STRAVIA_TEST_CACHE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../target/test-runtime-cache")
        })
        .join("wasmtime-images");
    let runtime = VendorRuntime::with_cache(cache).expect("component runtime cache");
    let plugin = runtime
        .load(&std::fs::read(minimax_artifact()).expect("base component minimax_artifact"))
        .await
        .expect("base component loads");
    (runtime, plugin)
}

struct MiniMaxMockResponse {
    status: u16,
    body: MiniMaxMutex<Option<Vec<u8>>>,
}

#[async_trait::async_trait]
impl HostHttpResponse for MiniMaxMockResponse {
    async fn status(&self) -> Result<u16, HostFailure> {
        Ok(self.status)
    }

    async fn headers(&self) -> Result<Vec<Field>, HostFailure> {
        Ok(vec![Field {
            name: "content-type".into(),
            bytes: b"application/json".to_vec(),
        }])
    }

    async fn read_body(&self) -> Result<Option<Vec<u8>>, HostFailure> {
        Ok(self.body.lock().unwrap().take())
    }
}

struct MiniMaxMockUpstream {
    url: &'static str,
    responses: MiniMaxMutex<VecDeque<(u16, Value)>>,
    requests: MiniMaxMutex<Vec<HttpRequest>>,
}

impl MiniMaxMockUpstream {
    fn new(url: &'static str, responses: impl IntoIterator<Item = (u16, Value)>) -> Self {
        Self {
            url,
            responses: MiniMaxMutex::new(responses.into_iter().collect()),
            requests: MiniMaxMutex::new(Vec::new()),
        }
    }

    fn assert_requests(&self, count: usize) {
        let requests = self.requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            count,
            "one official request per refresh_minimax_allowance"
        );
        for request in requests.iter() {
            assert_eq!(request.method, "GET");
            assert_eq!(request.url, self.url);
            assert_eq!(
                request.headers.get("authorization"),
                Some(b"Bearer minimax-contract-key".as_slice())
            );
            assert!(request.body.is_empty());
        }
        assert!(self.responses.lock().unwrap().is_empty());
    }
}

#[async_trait::async_trait]
impl HostServices for MiniMaxMockUpstream {
    fn http_start(
        &self,
        request: HttpRequest,
        _options: Options,
    ) -> Result<Arc<dyn HostHttpResponse>, HostFailure> {
        let expected = request.url == self.url;
        self.requests.lock().unwrap().push(request);
        if !expected {
            return Err(HostFailure::new(
                ErrorKind::Trapped,
                "unexpected HTTP endpoint",
            ));
        }
        let (status, body) =
            self.responses.lock().unwrap().pop_front().ok_or_else(|| {
                HostFailure::new(ErrorKind::Trapped, "unexpected extra HTTP request")
            })?;
        Ok(Arc::new(MiniMaxMockResponse {
            status,
            body: MiniMaxMutex::new(Some(serde_json::to_vec(&body).unwrap())),
        }))
    }

    fn validate_net_option(&self, key: &str, value: &str) -> Result<(), net::OptionError> {
        net::validate_host_option(key, value)
    }

    async fn ws_connect(
        &self,
        _request: ConnectRequest,
        _options: Options,
    ) -> Result<Arc<dyn HostWebSocket>, HostFailure> {
        Err(HostFailure::new(ErrorKind::Trapped, "unexpected websocket"))
    }

    async fn read_private_state(&self) -> Result<Option<Vec<u8>>, HostFailure> {
        Err(HostFailure::new(
            ErrorKind::Trapped,
            "unexpected state read",
        ))
    }

    async fn write_private_state(&self, _bytes: Vec<u8>) -> Result<(), HostFailure> {
        Err(HostFailure::new(
            ErrorKind::Trapped,
            "unexpected state write",
        ))
    }

    async fn emit_event(&self, _event: RuntimeEvent) -> Result<(), HostFailure> {
        Err(HostFailure::new(
            ErrorKind::Trapped,
            "allowance must not generate",
        ))
    }

    fn log(&self, _level: LogLevel, _message: &str) {}

    fn generation_is_current(&self, _generation: u64) -> bool {
        true
    }
}

fn minimax_provider(vendor: &str) -> ProviderSnapshot {
    ProviderSnapshot {
        provider_id: vendor.into(),
        channel: "default".into(),
        base_url: if vendor == "minimax-cn-coding-plan" {
            "https://api.minimaxi.com/anthropic".into()
        } else {
            "https://api.minimax.io/anthropic".into()
        },
        protocol: "anthropic-messages".into(),
        options: BTreeMap::new(),
        credentials: BTreeMap::from([("apiKey".into(), json!("minimax-contract-key"))]),
        model: Some("MiniMax-M4".into()),
        model_metadata: None,
        client_headers: Vec::new(),
        operation_metadata: BTreeMap::new(),
    }
}

async fn refresh_minimax_allowance(
    runtime: &VendorRuntime,
    plugin: &LoadedPlugin,
    vendor: &str,
    services: &Arc<MiniMaxMockUpstream>,
) -> Result<AllowanceResponse, RuntimeError> {
    let (operation, input) = OperationInput::Allowance {
        provider: minimax_provider(vendor),
        request: Default::default(),
    }
    .encode_for_host()
    .unwrap();
    let scope = OperationScope::new(
        services.clone(),
        CancellationToken::new(),
        Deadline::from_now(Duration::from_secs(60)),
        0,
    );
    match runtime
        .execute(plugin, "default", operation, input, scope)
        .await?
    {
        OperationOutput::Allowance(response) => Ok(response),
        other => panic!("expected allowance output, got {other:?}"),
    }
}

fn minimax_general_pool() -> Value {
    json!({
        "base_resp": {"status_code": 0, "status_msg": "success"},
        "model_remains": [{
            "model_name": "general",
            "current_interval_used_percent": "8%",
            "current_interval_total_percent": "100%",
            "current_interval_status": 1,
            "end_time": MINIMAX_INTERVAL_RESET,
            "remains_time": 18_000_000,
            "current_weekly_used_percent": "19%",
            "current_weekly_total_percent": "100%",
            "current_weekly_status": 1,
            "weekly_end_time": MINIMAX_WEEKLY_RESET,
            "weekly_remains_time": 604_800_000
        }]
    })
}

fn assert_minimax_window(item: &AllowanceItem, key: &str, percent: &str, condition: &str) {
    assert_eq!(item.key, key);
    assert_eq!(item.kind, "quota_window");
    assert_eq!(item.used_percent.as_deref(), Some(percent));
    assert_eq!(item.condition.as_deref(), Some(condition));
    assert_eq!(
        item.window_seconds,
        Some(if key == "5h" { 18_000 } else { 604_800 })
    );
    assert_eq!(
        item.resets_at_unix_ms,
        Some(if key == "5h" {
            MINIMAX_INTERVAL_RESET
        } else {
            MINIMAX_WEEKLY_RESET
        })
    );
    assert!(
        item.used.is_none(),
        "percentages do not establish used counts"
    );
    assert!(
        item.remaining.is_none(),
        "percentages do not establish remaining counts"
    );
    assert!(
        item.limit.is_none(),
        "percentages do not establish count limits"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn minimax_profiles_read_official_token_plan_percentages_and_resets() {
    let (runtime, plugin) = load_minimax_plugin().await;
    for (vendor, url) in MINIMAX_PROFILES {
        let services = Arc::new(MiniMaxMockUpstream::new(
            url,
            [(200, minimax_general_pool())],
        ));
        let result = refresh_minimax_allowance(&runtime, &plugin, vendor, &services)
            .await
            .unwrap();
        let [five_hour, weekly] = result.allowances.as_slice() else {
            panic!("general pool must expose exactly its two account windows")
        };
        assert_minimax_window(five_hour, "5h", "8", "normal");
        assert_minimax_window(weekly, "weekly", "19", "normal");
        assert!(
            result.models.is_empty(),
            "general is an account pool, not a model"
        );
        services.assert_requests(1);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn minimax_unlimited_five_hour_window_reports_only_weekly_allowance() {
    let (runtime, plugin) = load_minimax_plugin().await;
    for (vendor, url) in MINIMAX_PROFILES {
        let mut body = minimax_general_pool();
        let general = &mut body["model_remains"][0];
        general["current_interval_status"] = json!(3);
        // A disabled limit can retain exhausted-looking values; none is quota evidence.
        general["current_interval_used_percent"] = json!("100%");
        general["current_interval_total_count"] = json!(100);
        general["current_interval_usage_count"] = json!(0);
        let services = Arc::new(MiniMaxMockUpstream::new(url, [(200, body)]));
        let result = refresh_minimax_allowance(&runtime, &plugin, vendor, &services)
            .await
            .unwrap();
        let [weekly] = result.allowances.as_slice() else {
            panic!("status 3 must omit the five-hour limit, not fabricate exhaustion")
        };
        assert_minimax_window(weekly, "weekly", "19", "normal");
        services.assert_requests(1);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn minimax_exhaustion_tightness_and_recovery_are_visible_on_refresh() {
    let (runtime, plugin) = load_minimax_plugin().await;
    for (vendor, url) in MINIMAX_PROFILES {
        let mut exhausted = minimax_general_pool();
        exhausted["model_remains"][0]["current_interval_status"] = json!(2);
        exhausted["model_remains"][0]["current_weekly_status"] = json!(2);
        let mut tight = minimax_general_pool();
        tight["model_remains"][0]["current_interval_used_percent"] = json!("99%");
        tight["model_remains"][0]["current_weekly_used_percent"] = json!("99%");
        // A one-point count mismatch must not turn a tight quota into exhaustion.
        tight["model_remains"][0]["current_interval_total_count"] = json!(100);
        tight["model_remains"][0]["current_interval_usage_count"] = json!(100);
        tight["model_remains"][0]["current_weekly_total_count"] = json!(100);
        tight["model_remains"][0]["current_weekly_usage_count"] = json!(100);
        let mut recovered = minimax_general_pool();
        // Inconsistent counts must not override fresh explicit percentages.
        recovered["model_remains"][0]["current_interval_total_count"] = json!(100);
        recovered["model_remains"][0]["current_interval_usage_count"] = json!(0);
        recovered["model_remains"][0]["current_weekly_total_count"] = json!(100);
        recovered["model_remains"][0]["current_weekly_usage_count"] = json!(0);
        let services = Arc::new(MiniMaxMockUpstream::new(
            url,
            [(200, exhausted), (200, tight), (200, recovered)],
        ));
        for (five_hour_percent, weekly_percent, condition) in [
            ("100", "100", "exhausted"),
            ("99", "99", "tight"),
            ("8", "19", "normal"),
        ] {
            let result = refresh_minimax_allowance(&runtime, &plugin, vendor, &services)
                .await
                .unwrap();
            let [five_hour, weekly] = result.allowances.as_slice() else {
                panic!("both quota windows must remain observable across refreshes")
            };
            assert_minimax_window(five_hour, "5h", five_hour_percent, condition);
            assert_minimax_window(weekly, "weekly", weekly_percent, condition);
        }
        services.assert_requests(3);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn minimax_rejected_official_endpoint_does_not_request_legacy_fallback() {
    let (runtime, plugin) = load_minimax_plugin().await;
    for (vendor, url) in MINIMAX_PROFILES {
        let services = Arc::new(MiniMaxMockUpstream::new(
            url,
            [(404, json!({"error": "not found"}))],
        ));
        assert!(
            refresh_minimax_allowance(&runtime, &plugin, vendor, &services)
                .await
                .is_err()
        );
        services.assert_requests(1);
    }
}

#[tokio::test]
async fn custom_profile_standard_protocols_preserve_tools_thinking_usage_and_terminal_state()
-> anyhow::Result<()> {
    let cases = [
        StandardCase {
            name: "openai-chat",
            vendor: "custom",
            protocol: "openai-compatible",
            response: json!({
                "id": "chatcmpl-contract", "model": "upstream-model",
                "choices": [{"index": 0, "message": {
                    "role": "assistant", "content": "", "reasoning_content": "because",
                    "tool_calls": [{"id": "call-1", "type": "function", "function": {"name": "lookup", "arguments": "{\"key\":\"answer\"}"}}]
                }, "finish_reason": "tool_calls"}],
                "usage": {"prompt_tokens": 3, "completion_tokens": 4, "total_tokens": 7, "completion_tokens_details": {"reasoning_tokens": 2}}
            }),
            request_assertion: assert_openai_standard_request,
        },
        StandardCase {
            name: "responses",
            vendor: "custom",
            protocol: "open-responses",
            response:
                stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot(
                    "resp-contract",
                    "upstream-model",
                    "completed",
                    vec![
                        json!({"id": "reason-1", "type": "reasoning", "status": "completed", "summary": [{"type": "summary_text", "text": "because"}], "content": null, "encrypted_content": null}),
                        json!({"id": "fc-1", "type": "function_call", "status": "completed", "call_id": "call-1", "name": "lookup", "arguments": "{\"key\":\"answer\"}"}),
                    ],
                    Value::Null,
                    Value::Null,
                    json!({"input_tokens": 3, "output_tokens": 4, "total_tokens": 7, "input_tokens_details": {"cached_tokens": 0}, "output_tokens_details": {"reasoning_tokens": 2}}),
                ),
            request_assertion: assert_responses_standard_request,
        },
        StandardCase {
            name: "anthropic",
            vendor: "custom",
            protocol: "anthropic-messages",
            response: json!({
                "id": "msg-contract", "model": "upstream-model", "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "because", "signature": "test-signature"},
                    {"type": "tool_use", "id": "call-1", "name": "lookup", "input": {"key": "answer"}}
                ],
                "stop_reason": "tool_use",
                "usage": {"input_tokens": 3, "output_tokens": 4}
            }),
            request_assertion: assert_anthropic_standard_request,
        },
        StandardCase {
            name: "gemini",
            vendor: "custom",
            protocol: "google-gemini",
            response: json!({
                "responseId": "gemini-contract", "modelVersion": "upstream-model",
                "candidates": [{"content": {"role": "model", "parts": [
                    {"text": "because", "thought": true},
                    {"functionCall": {"name": "lookup", "args": {"key": "answer"}}}
                ]}, "finishReason": "STOP"}],
                "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 4, "thoughtsTokenCount": 2, "totalTokenCount": 7}
            }),
            request_assertion: assert_gemini_standard_request,
        },
        StandardCase {
            name: "native-anthropic-summary",
            vendor: "anthropic",
            protocol: "anthropic-messages",
            response: json!({
                "id": "msg-native-summary", "model": "upstream-model", "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "because", "signature": "test-signature"},
                    {"type": "tool_use", "id": "call-1", "name": "lookup", "input": {"key": "answer"}}
                ],
                "stop_reason": "tool_use",
                "usage": {"input_tokens": 3, "output_tokens": 4}
            }),
            request_assertion: assert_native_anthropic_summary_request,
        },
    ];

    for case in cases {
        let response_fixture = case.response.clone();
        let (base_url, server) =
            local_upstream(1, move |_| MockResponse::json(response_fixture.clone())).await?;
        let (_directory, gateway) = gateway().await?;
        let profile = gateway.admin().vendor_metadata(case.vendor)?;
        if case.vendor == "custom" {
            assert!(
                profile.channels[0]
                    .protocols
                    .iter()
                    .any(|option| option.value == case.protocol),
                "{} must offer {} through the merged Custom profile",
                case.vendor,
                case.protocol
            );
        } else {
            assert_eq!(profile.channels[0].protocol.as_deref(), Some(case.protocol));
        }
        let (route, token) = provider_route_and_key(&gateway, case.name, ProviderSourceInput::Custom { vendor: case.vendor.to_string(), channel: "default".to_string(), protocol: Some(case.protocol.to_string()), base_url, models_source: None, static_models: None }, "upstream-model", ProviderCredentialInput::ApiKey {
            value: "test-standard-key".into(),
        }, Default::default(), json!({"id": "upstream-model", "name": "upstream-model", "reasoning_efforts": ["none", "low", "medium", "high", "xhigh", "max"]}))
        .await?;

        let (status, response) = chat(gateway, &token, standard_client_request(&route)).await?;
        assert_eq!(status, StatusCode::OK, "{}: {response}", case.name);
        assert_eq!(
            response["choices"][0]["finish_reason"], "tool_calls",
            "{}",
            case.name
        );
        assert!(
            response["choices"][0]["message"]["reasoning_content"]
                .as_str()
                .is_some_and(|text| text.contains("because")),
            "{}: {response}",
            case.name
        );
        assert_eq!(
            response["choices"][0]["message"]["tool_calls"][0]["function"]["name"], "lookup",
            "{}",
            case.name
        );
        assert_eq!(response["usage"]["prompt_tokens"], 3, "{}", case.name);
        assert_eq!(response["usage"]["completion_tokens"], 4, "{}", case.name);

        let requests = server.await??;
        assert_eq!(requests.len(), 1);
        let upstream_body: Value = serde_json::from_slice(&requests[0].body)?;
        (case.request_assertion)(&upstream_body);
    }
    Ok(())
}

#[tokio::test]
async fn base_owned_private_protocols_select_and_round_trip_inside_real_wasm() -> anyhow::Result<()>
{
    struct Case {
        vendor: &'static str,
        protocol: &'static str,
        expected_path: &'static str,
        expected_text: &'static str,
        response: Value,
        options: serde_json::Map<String, Value>,
    }
    let cases = [
        Case {
            vendor: "amazon-bedrock",
            protocol: "bedrock-converse",
            expected_path: "/model/private-model/converse",
            expected_text: "bedrock private codec",
            response: json!({
                "output":{"message":{"role":"assistant","content":[{"text":"bedrock private codec"}]}},
                "stopReason":"end_turn",
                "usage":{"inputTokens":2,"outputTokens":3,"totalTokens":5}
            }),
            options: serde_json::Map::from_iter([("region".into(), json!("us-east-1"))]),
        },
        Case {
            vendor: "cohere",
            protocol: "cohere-chat",
            expected_path: "/chat",
            expected_text: "cohere private codec",
            response: json!({
                "id":"cohere-contract",
                "message":{"role":"assistant","content":[{"type":"text","text":"cohere private codec"}]},
                "finish_reason":"COMPLETE",
                "usage":{"tokens":{"input_tokens":2,"output_tokens":3}}
            }),
            options: Default::default(),
        },
        Case {
            vendor: "gateway",
            protocol: "gateway-language-model",
            expected_path: "/language-model",
            expected_text: "gateway private codec",
            response: json!({
                "content":[{"type":"text","text":"gateway private codec"}],
                "finishReason":{"unified":"stop"},
                "usage":{"inputTokens":{"total":2},"outputTokens":{"total":3}},
                "response":{"id":"gateway-contract","modelId":"private-model"}
            }),
            options: Default::default(),
        },
    ];

    for case in cases {
        let fixture = case.response.clone();
        let (base_url, server) =
            local_upstream(1, move |_| MockResponse::json(fixture.clone())).await?;
        let (_directory, gateway) = gateway().await?;
        let profile = gateway.admin().vendor_metadata(case.vendor)?;
        assert!(profile.capabilities.contains(&Capability::Infer));
        assert_eq!(
            profile.channels[0].protocol.as_deref(),
            Some(case.protocol),
            "{} must advertise its opaque guest-selected protocol",
            case.vendor
        );
        let (route, token) = provider_route_and_key(
            &gateway,
            case.vendor,
            ProviderSourceInput::Custom {
                vendor: case.vendor.into(),
                channel: "default".into(),
                protocol: Some(case.protocol.into()),
                base_url,
                models_source: None,
                static_models: None,
            },
            "private-model",
            ProviderCredentialInput::ApiKey {
                value: "private-codec-test-key".into(),
            },
            case.options,
            json!({"id":"private-model","name":"private-model","reasoning_efforts":["none","low","medium","high","xhigh","max"]}),
        )
        .await?;
        let (status, body) = chat(
            gateway,
            &token,
            json!({
                "model":route,
                "stream":false,
                "messages":[{"role":"user","content":"exercise the guest-owned wire"}]
            }),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{}: {body}", case.vendor);
        assert_eq!(
            body["choices"][0]["message"]["content"], case.expected_text,
            "{}",
            case.vendor
        );
        let requests = server.await??;
        assert_eq!(requests[0].path, case.expected_path, "{}", case.vendor);
        let wire: Value = serde_json::from_slice(&requests[0].body)?;
        assert_ne!(wire, Value::Null, "{} request body", case.vendor);
    }

    let (_directory, gateway) = gateway().await?;
    let watsonx = gateway.admin().vendor_metadata("watsonx")?;
    assert!(watsonx.capabilities.contains(&Capability::Infer));
    assert_eq!(
        watsonx.channels[0].protocol.as_deref(),
        Some("watsonx-text-chat")
    );
    Ok(())
}

#[tokio::test]
async fn explicit_model_sources_keep_vendor_auth_through_real_wasm() -> anyhow::Result<()> {
    let (_directory, gateway) = gateway().await?;
    for vendor in ["azure", "sap-ai-core", "gitlab", "custom"] {
        let expected_calls = if matches!(vendor, "sap-ai-core" | "gitlab") {
            2
        } else {
            1
        };
        let (origin, server) = local_upstream(expected_calls, |request| {
            if request.path == "/oauth/token" {
                MockResponse::json(json!({"access_token":"sap-directory-token","expires_in":3600}))
            } else if request.path == "/api/v4/ai/third_party_agents/direct_access" {
                MockResponse::json(json!({
                    "token":"gitlab-directory-token",
                    "headers":{"x-gitlab-directory":"enabled"}
                }))
            } else if request.path.starts_with("/directory/models?") {
                MockResponse::json(json!({"data":[{"id":"model-from-directory"}]}))
            } else {
                MockResponse::status_json(
                    "404 Not Found",
                    json!({"error":"unexpected directory path"}),
                )
            }
        })
        .await?;
        let base_url = "http://127.0.0.1:9/inference";
        let mut options = serde_json::Map::new();
        let credential = match vendor {
            "sap-ai-core" => {
                options.insert("deploymentUrl".into(), json!(base_url));
                options.insert("tokenUrl".into(), json!(format!("{origin}/oauth/token")));
                options.insert("resourceGroup".into(), json!("directory-group"));
                ProviderCredentialInput::Fields {
                    values: BTreeMap::from_iter([
                        ("clientId".into(), json!("directory-client")),
                        ("clientSecret".into(), json!("directory-secret")),
                    ]),
                }
            }
            "gitlab" => {
                options.insert("instanceUrl".into(), json!(origin));
                options.insert("aiGatewayUrl".into(), json!("http://127.0.0.1:9"));
                ProviderCredentialInput::ApiKey {
                    value: "directory-api-key".into(),
                }
            }
            "azure" => {
                options.insert("resourceName".into(), json!("unused-proxy-resource"));
                options.insert("apiVersion".into(), json!("2025-04-01-preview"));
                ProviderCredentialInput::ApiKey {
                    value: "directory-api-key".into(),
                }
            }
            _ => ProviderCredentialInput::ApiKey {
                value: "directory-api-key".into(),
            },
        };
        let provider = gateway
            .admin()
            .create_provider(CreateProvider {
                name: Some(format!("{vendor} explicit directory")),
                source: ProviderSourceInput::Custom {
                    vendor: vendor.into(),
                    channel: "default".into(),
                    protocol: Some(
                        if vendor == "custom" {
                            "anthropic-messages"
                        } else {
                            "openai-compatible"
                        }
                        .into(),
                    ),
                    base_url: base_url.into(),
                    models_source: Some(format!("{origin}/directory/models?tenant=local")),
                    static_models: None,
                },
                credential,
                vendor_options: options,
                proxy_mode: "none".to_string(),
            })
            .await?;
        assert_eq!(
            gateway.admin().get_provider_models(&provider.id).await?,
            ["model-from-directory"],
        );
        let requests = server.await??;
        let models = requests.last().expect("directory request");
        let url = reqwest::Url::parse(&format!("http://local{}", models.path))?;
        assert_eq!(url.path(), "/directory/models");
        assert!(
            url.query_pairs()
                .any(|(name, value)| name == "tenant" && value == "local")
        );
        match vendor {
            "azure" => {
                assert_eq!(
                    models.headers.get("api-key").map(String::as_str),
                    Some("directory-api-key")
                );
                assert!(url.query_pairs().any(|(name, value)| name == "api-version" && value == "2025-04-01-preview"));
            }
            "sap-ai-core" => {
                assert_eq!(
                    models.headers.get("authorization").map(String::as_str),
                    Some("Bearer sap-directory-token")
                );
                assert_eq!(
                    models.headers.get("ai-resource-group").map(String::as_str),
                    Some("directory-group")
                );
            }
            "gitlab" => {
                assert_eq!(
                    models.headers.get("authorization").map(String::as_str),
                    Some("Bearer gitlab-directory-token")
                );
                assert_eq!(
                    models.headers.get("x-gitlab-directory").map(String::as_str),
                    Some("enabled")
                );
            }
            _ => {
                assert_eq!(
                    models.headers.get("x-api-key").map(String::as_str),
                    Some("directory-api-key")
                );
                assert_eq!(
                    models.headers.get("anthropic-version").map(String::as_str),
                    Some("2023-06-01")
                );
                assert!(!models.headers.contains_key("authorization"));
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn vertex_curated_inventory_preserves_channel_model_ids_without_network() -> anyhow::Result<()>
{
    let (directory, mut gateway) = gateway().await?;
    gateway.provider_catalog = gateway
        .provider_catalog
        .with_source_override(Arc::new(CloudCatalogSource));
    seed_cloud_catalog_scopes(directory.path())?;
    for (channel, protocol, expected) in [
        (
            "native",
            "google-gemini",
            vec![
                "gemini-1.5-flash-002",
                "gemini-1.5-pro-002",
                "gemini-2.0-flash-001",
                "gemini-2.5-flash",
                "gemini-2.5-pro",
            ],
        ),
        (
            "openai",
            "openai-compatible",
            vec![
                "google/gemini-2.0-flash-001",
                "google/gemini-2.5-flash",
                "google/gemini-2.5-pro",
            ],
        ),
    ] {
        let provider = gateway
            .admin()
            .create_provider(CreateProvider {
                name: Some(format!("Vertex {channel} curated inventory")),
                source: ProviderSourceInput::Custom {
                    vendor: "google-vertex".into(),
                    channel: channel.into(),
                    protocol: Some(protocol.into()),
                    base_url: "http://127.0.0.1:9".into(),
                    models_source: Some("catalog".into()),
                    static_models: None,
                },
                credential: ProviderCredentialInput::ApiKey {
                    value: "local-contract-token".into(),
                },
                vendor_options: serde_json::Map::new(),
                proxy_mode: "none".to_string(),
            })
            .await?;
        let mut models = gateway.admin().get_provider_models(&provider.id).await?;
        models.sort();
        assert_eq!(models, expected);
    }
    Ok(())
}

#[tokio::test]
async fn bedrock_and_watsonx_explicit_and_default_catalog_models_discover_through_real_wasm()
-> anyhow::Result<()> {
    struct Case {
        vendor: &'static str,
        protocol: &'static str,
        model: &'static str,
        options: serde_json::Map<String, Value>,
    }

    let cases = [
        Case {
            vendor: "amazon-bedrock",
            protocol: "bedrock-converse",
            model: "anthropic.claude-explicit",
            options: serde_json::Map::from_iter([("region".into(), json!("us-east-1"))]),
        },
        Case {
            vendor: "watsonx",
            protocol: "watsonx-text-chat",
            model: "ibm/granite-explicit",
            options: serde_json::Map::from_iter([
                ("projectId".into(), json!("local-project")),
                ("baseUrl".into(), json!("http://127.0.0.1:9")),
            ]),
        },
    ];

    let (directory, mut gateway) = gateway().await?;
    gateway.provider_catalog = gateway
        .provider_catalog
        .with_source_override(Arc::new(CloudCatalogSource));
    seed_cloud_catalog_scopes(directory.path())?;
    for case in cases {
        let profile = gateway.admin().vendor_metadata(case.vendor)?;
        assert!(profile.capabilities.contains(&Capability::Infer));
        assert!(profile.capabilities.contains(&Capability::ModelDiscovery));
        assert_eq!(
            profile.channels[0].default_models_source,
            Some(DefaultModelsSource::Catalog)
        );

        let provider = gateway
            .admin()
            .create_provider(CreateProvider {
                name: Some(format!("{} explicit models", case.vendor)),
                source: ProviderSourceInput::Custom {
                    vendor: case.vendor.into(),
                    channel: "default".into(),
                    protocol: Some(case.protocol.into()),
                    base_url: "http://127.0.0.1:9".into(),
                    models_source: None,
                    static_models: Some(format!("{},{}", case.model, case.model)),
                },
                credential: ProviderCredentialInput::ApiKey {
                    value: "local-contract-key".into(),
                },
                vendor_options: case.options.clone(),
                proxy_mode: "none".to_string(),
            })
            .await?;

        assert_eq!(
            gateway.admin().get_provider_models(&provider.id).await?,
            [case.model]
        );
        let summary = gateway.admin().sync_provider_models(&provider.id).await?;
        assert_eq!(summary.added, 1);
        let persisted = gateway.admin().list_provider_models(&provider.id).await?;
        assert_eq!(
            persisted
                .models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            [case.model]
        );
        let capabilities = gateway
            .admin()
            .get_model_capabilities(&provider.id, case.model)
            .await?;
        assert_eq!(capabilities.provider, case.vendor);
        assert_eq!(capabilities.model_id, case.model);

        let catalog_provider = gateway
            .admin()
            .create_provider(CreateProvider {
                name: Some(format!("{} catalog models", case.vendor)),
                source: ProviderSourceInput::Custom {
                    vendor: case.vendor.into(),
                    channel: "default".into(),
                    protocol: Some(case.protocol.into()),
                    base_url: "http://127.0.0.1:9".into(),
                    models_source: None,
                    static_models: None,
                },
                credential: ProviderCredentialInput::ApiKey {
                    value: "local-contract-key".into(),
                },
                vendor_options: case.options,
                proxy_mode: "none".to_string(),
            })
            .await?;
        assert_eq!(catalog_provider.models_source.as_deref(), Some("catalog"));
        assert_eq!(
            gateway
                .admin()
                .get_provider_models(&catalog_provider.id)
                .await?,
            ["catalog-only-model"],
            "{} default discovery must use the catalog rather than the live upstream",
            case.vendor
        );
    }
    Ok(())
}

#[tokio::test]
async fn gitlab_inference_keeps_the_normalized_proxy_prefix_inside_real_wasm() -> anyhow::Result<()>
{
    let (origin, server) = local_upstream(2, |request| match request.path.as_str() {
        "/api/v4/ai/third_party_agents/direct_access" => MockResponse::json(json!({
            "token": "gitlab-direct-token",
            "headers": {"x-gitlab-test": "enabled"}
        })),
        "/ai/v1/proxy/openai/v1/chat/completions" => MockResponse::json(json!({
            "id": "gitlab-contract",
            "model": "duo-model",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "gitlab local answer"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 2, "completion_tokens": 3, "total_tokens": 5}
        })),
        _ => MockResponse {
            status: "404 Not Found",
            content_type: "application/json",
            body: br#"{"error":"unexpected local path"}"#.to_vec(),
        },
    })
    .await?;
    let (_directory, gateway) = gateway().await?;
    let (route, token) = provider_route_and_key(
        &gateway,
        "gitlab-proxy-prefix",
        ProviderSourceInput::Custom {
            vendor: "gitlab".into(),
            channel: "default".into(),
            protocol: Some("openai-compatible".into()),
            base_url: format!("{origin}/ai/v1/proxy/openai/v1"),
            models_source: None,
            static_models: None,
        },
        "duo-model",
        ProviderCredentialInput::ApiKey {
            value: "gitlab-personal-token".into(),
        },
        serde_json::Map::from_iter([
            ("instanceUrl".into(), json!(origin)),
            ("aiGatewayUrl".into(), json!(origin)),
        ]),
        json!({"id":"duo-model","name":"duo-model"}),
    )
    .await?;

    let (status, response) = chat(
        gateway,
        &token,
        json!({
            "model": route,
            "stream": false,
            "messages": [{"role": "user", "content": "exercise GitLab proxy routing"}]
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(
        response["choices"][0]["message"]["content"],
        "gitlab local answer"
    );

    let requests = server.await??;
    assert_eq!(
        requests
            .iter()
            .map(|request| request.path.as_str())
            .collect::<Vec<_>>(),
        [
            "/api/v4/ai/third_party_agents/direct_access",
            "/ai/v1/proxy/openai/v1/chat/completions"
        ]
    );
    assert_eq!(
        requests[0].headers.get("authorization").map(String::as_str),
        Some("Bearer gitlab-personal-token")
    );
    assert_eq!(
        requests[1].headers.get("authorization").map(String::as_str),
        Some("Bearer gitlab-direct-token")
    );
    assert_eq!(
        requests[1].headers.get("x-gitlab-test").map(String::as_str),
        Some("enabled")
    );
    Ok(())
}

#[tokio::test]
async fn gitlab_401_refreshes_direct_access_token_and_retries_once() -> anyhow::Result<()> {
    let direct_access_calls = Arc::new(AtomicUsize::new(0));
    let observed_direct_access_calls = direct_access_calls.clone();
    let (origin, server) = local_upstream(4, move |request| match request.path.as_str() {
        "/api/v4/ai/third_party_agents/direct_access" => {
            let call = direct_access_calls.fetch_add(1, Ordering::SeqCst);
            let token = if call == 0 {
                "expired-gitlab-direct-token"
            } else {
                "refreshed-gitlab-direct-token"
            };
            MockResponse::json(json!({
                "token": token,
                "headers": {"x-gitlab-refresh": call.to_string()}
            }))
        }
        "/ai/v1/proxy/openai/v1/chat/completions"
            if request.headers.get("authorization").map(String::as_str)
                == Some("Bearer expired-gitlab-direct-token") =>
        {
            MockResponse::status_json(
                "401 Unauthorized",
                json!({"error":{"type":"authentication_error","message":"expired direct access token"}}),
            )
        }
        "/ai/v1/proxy/openai/v1/chat/completions" => MockResponse::json(json!({
            "id": "gitlab-refreshed-contract",
            "model": "duo-model",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "gitlab refreshed answer"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 2, "completion_tokens": 3, "total_tokens": 5}
        })),
        _ => MockResponse::status_json(
            "404 Not Found",
            json!({"error":"unexpected local path"}),
        ),
    })
    .await?;
    let (_directory, gateway) = gateway().await?;
    let (route, token) = provider_route_and_key(
        &gateway,
        "gitlab-auth-recovery",
        ProviderSourceInput::Custom {
            vendor: "gitlab".into(),
            channel: "default".into(),
            protocol: Some("openai-compatible".into()),
            base_url: format!("{origin}/ai/v1/proxy/openai/v1"),
            models_source: None,
            static_models: None,
        },
        "duo-model",
        ProviderCredentialInput::ApiKey {
            value: "gitlab-personal-token".into(),
        },
        serde_json::Map::from_iter([
            ("instanceUrl".into(), json!(origin)),
            ("aiGatewayUrl".into(), json!(origin)),
        ]),
        json!({"id":"duo-model","name":"duo-model"}),
    )
    .await?;

    let (status, response) = chat(
        gateway,
        &token,
        json!({
            "model": route,
            "stream": false,
            "messages": [{"role": "user", "content": "recover GitLab authentication"}]
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(
        response["choices"][0]["message"]["content"],
        "gitlab refreshed answer"
    );

    let requests = server.await??;
    assert_eq!(
        requests
            .iter()
            .map(|request| request.path.as_str())
            .collect::<Vec<_>>(),
        [
            "/api/v4/ai/third_party_agents/direct_access",
            "/ai/v1/proxy/openai/v1/chat/completions",
            "/api/v4/ai/third_party_agents/direct_access",
            "/ai/v1/proxy/openai/v1/chat/completions",
        ]
    );
    assert_eq!(observed_direct_access_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        requests[1].headers.get("authorization").map(String::as_str),
        Some("Bearer expired-gitlab-direct-token")
    );
    assert_eq!(
        requests[3].headers.get("authorization").map(String::as_str),
        Some("Bearer refreshed-gitlab-direct-token")
    );
    Ok(())
}

#[tokio::test]
async fn gitlab_403_does_not_refresh_or_replay() -> anyhow::Result<()> {
    let (origin, server) = local_upstream(2, |request| match request.path.as_str() {
        "/api/v4/ai/third_party_agents/direct_access" => MockResponse::json(json!({
            "token": "permission-scoped-direct-token",
            "headers": {}
        })),
        "/ai/v1/proxy/openai/v1/chat/completions" => MockResponse::status_json(
            "403 Forbidden",
            json!({"error":{"type":"permission_denied","message":"model access denied"}}),
        ),
        _ => MockResponse::status_json("404 Not Found", json!({"error":"unexpected local path"})),
    })
    .await?;
    let (_directory, gateway) = gateway().await?;
    let (route, token) = provider_route_and_key(
        &gateway,
        "gitlab-permission-rejection",
        ProviderSourceInput::Custom {
            vendor: "gitlab".into(),
            channel: "default".into(),
            protocol: Some("openai-compatible".into()),
            base_url: format!("{origin}/ai/v1/proxy/openai/v1"),
            models_source: None,
            static_models: None,
        },
        "duo-model",
        ProviderCredentialInput::ApiKey {
            value: "gitlab-personal-token".into(),
        },
        serde_json::Map::from_iter([
            ("instanceUrl".into(), json!(origin)),
            ("aiGatewayUrl".into(), json!(origin)),
        ]),
        json!({"id":"duo-model","name":"duo-model"}),
    )
    .await?;

    let (status, response) = chat(
        gateway,
        &token,
        json!({
            "model": route,
            "stream": false,
            "messages": [{"role": "user", "content": "do not replay a forbidden request"}]
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{response}");

    let requests = server.await??;
    assert_eq!(
        requests
            .iter()
            .map(|request| request.path.as_str())
            .collect::<Vec<_>>(),
        [
            "/api/v4/ai/third_party_agents/direct_access",
            "/ai/v1/proxy/openai/v1/chat/completions",
        ]
    );
    Ok(())
}

#[tokio::test]
async fn standard_plugin_omits_malformed_tool_arguments_and_delivers_representable_history()
-> anyhow::Result<()> {
    let (base_url, server) = local_upstream(1, |_| {
        MockResponse::json(json!({
            "responseId": "gemini-dropped-history",
            "modelVersion": "upstream-model",
            "candidates": [{
                "content": {"role": "model", "parts": [{"text": "History received."}]},
                "finishReason": "STOP"
            }],
            "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 2, "totalTokenCount": 5}
        }))
    })
    .await?;
    let (_directory, gateway) = gateway().await?;
    let (route, token) = provider_route_and_key(&gateway, "gemini-lossy", ProviderSourceInput::Custom { vendor: "custom".to_string(), channel: "default".to_string(), protocol: Some("google-gemini".to_string()), base_url, models_source: None, static_models: None }, "upstream-model", ProviderCredentialInput::ApiKey { value: "test-key".into() }, Default::default(), json!({"id": "upstream-model", "name": "upstream-model", "reasoning_efforts": ["none", "low", "medium", "high", "xhigh", "max"]}))
    .await?;
    let mut request = standard_client_request(&route);
    // Gemini requires object arguments. The malformed call is omitted, not
    // repaired into {}, while valid calls and ordinary history still travel.
    request["messages"] = json!([
        {"role": "user", "content": "Use the lookup tool."},
        {
            "role": "assistant",
            "content": null,
            "tool_calls": [
                {
                    "id": "call-malformed",
                    "type": "function",
                    "function": {"name": "malformed_lookup", "arguments": "{\"key\":\"value\""}
                },
                {
                    "id": "call-lookup",
                    "type": "function",
                    "function": {"name": "lookup", "arguments": "{\"key\":\"answer\"}"}
                }
            ]
        },
        {"role": "tool", "tool_call_id": "call-lookup", "content": "lookup failed"},
        {"role": "user", "content": "Continue."}
    ]);

    let (status, body) = chat(gateway, &token, request).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["choices"][0]["message"]["content"],
        "History received."
    );
    assert_eq!(body["choices"][0]["finish_reason"], "stop");
    assert_eq!(body["usage"]["total_tokens"], 5);
    assert!(body.get("error").is_none());

    let requests = server.await??;
    assert_eq!(requests.len(), 1);
    let upstream: Value = serde_json::from_slice(&requests[0].body)?;
    let parts = upstream["contents"]
        .as_array()
        .expect("Gemini contents")
        .iter()
        .flat_map(|content| content["parts"].as_array().expect("Gemini parts"))
        .collect::<Vec<_>>();
    assert!(
        parts
            .iter()
            .any(|part| part["text"] == "Use the lookup tool.")
    );
    assert!(parts.iter().any(|part| part["text"] == "Continue."));
    let calls = parts
        .iter()
        .filter_map(|part| part.get("functionCall"))
        .collect::<Vec<_>>();
    assert_eq!(
        calls.len(),
        1,
        "malformed calls must be omitted: {upstream}"
    );
    assert_eq!(calls[0]["name"], "lookup");
    assert_eq!(calls[0]["args"], json!({"key": "answer"}));
    assert!(
        parts
            .iter()
            .any(|part| part["functionResponse"]["name"] == "lookup")
    );
    assert!(!std::str::from_utf8(&requests[0].body)?.contains("malformed_lookup"));
    Ok(())
}

async fn assert_native_compaction_omitted(
    gateway: &Gateway,
    token: &str,
    model: &str,
) -> anyhow::Result<()> {
    // Inline controls and opaque state may be omitted for these protocols;
    // a compaction_trigger instead selects a standalone compaction operation.
    for control in [
        json!({
            "input": "hello",
            "context_management": [{"type": "compaction", "compact_threshold": 2000}]
        }),
        json!({"input": [
            {"role": "user", "content": "hello"},
            {"type": "compaction", "encrypted_content": "opaque-compaction-state"}
        ]}),
    ] {
        let mut body = control;
        body["model"] = json!(model);
        body["stream"] = json!(false);
        let response = stravia_core::proxy::server::create_router(gateway.clone())
            .oneshot(
                Request::post("/v1/responses")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&body)?))?,
            )
            .await?;
        let status = response.status();
        let body = to_bytes(response.into_body(), 16 * 1024 * 1024).await?;
        let body: Value = serde_json::from_slice(&body)?;
        assert_eq!(status, StatusCode::OK, "{model}: {body}");
        assert_eq!(body["status"], "completed", "{model}: {body}");
        assert!(
            body.get("error").is_none_or(Value::is_null),
            "{model}: {body}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn non_responses_plugins_omit_native_compaction_and_deliver_inference() -> anyhow::Result<()>
{
    let (_directory, gateway) = gateway().await?;
    install_distributed_vendor_plugin(&gateway, "command-code").await?;
    for (vendor, protocol, path, fixture) in [
        (
            "custom",
            "openai-compatible",
            "/v1/chat/completions",
            json!({
                "id": "compaction-drop-chat", "model": "upstream-model",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "done"}, "finish_reason": "stop"}]
            }),
        ),
        (
            "cohere",
            "cohere-chat",
            "/chat",
            json!({
                "id": "compaction-drop-cohere",
                "message": {"role": "assistant", "content": [{"type": "text", "text": "done"}]},
                "finish_reason": "COMPLETE"
            }),
        ),
        (
            "gateway",
            "gateway-language-model",
            "/language-model",
            json!({
                "content": [{"type": "text", "text": "done"}],
                "finishReason": {"unified": "stop"},
                "response": {"id": "compaction-drop-gateway", "modelId": "upstream-model"}
            }),
        ),
        (
            "command-code",
            "command-code",
            "/alpha/generate",
            Value::Null,
        ),
    ] {
        let request_count = if vendor == "command-code" { 6 } else { 2 };
        let (base_url, server) = local_upstream(request_count, move |request| {
            if vendor == "command-code" {
                if request.path == "/alpha/generate" {
                    MockResponse::bytes(
                        "text/event-stream",
                        b"{\"type\":\"text-delta\",\"text\":\"done\"}\n{\"type\":\"finish\",\"finishReason\":\"stop\"}\n".to_vec(),
                    )
                } else {
                    MockResponse::json(json!({"ok": true}))
                }
            } else {
                MockResponse::json(fixture.clone())
            }
        })
        .await?;
        let (route, token) = provider_route_and_key(
            &gateway,
            &format!("native-omission-{vendor}"),
            ProviderSourceInput::Custom {
                vendor: vendor.into(),
                channel: "default".into(),
                protocol: Some(protocol.into()),
                base_url,
                models_source: None,
                static_models: None,
            },
            "upstream-model",
            ProviderCredentialInput::ApiKey {
                value: "test-key".into(),
            },
            Default::default(),
            json!({"id": "upstream-model", "name": "upstream-model"}),
        )
        .await?;
        assert_native_compaction_omitted(&gateway, &token, &route).await?;
        let requests = server.await??;
        let inference_requests = requests
            .iter()
            .filter(|request| request.path == path)
            .collect::<Vec<_>>();
        assert_eq!(inference_requests.len(), 2, "{vendor}: {requests:?}");
        for request in inference_requests {
            let upstream: Value = serde_json::from_slice(&request.body)?;
            let wire = serde_json::to_string(&upstream)?;
            assert!(wire.contains("hello"), "{vendor}: {upstream}");
            for omitted in [
                "context_management",
                "compaction",
                "opaque-compaction-state",
            ] {
                assert!(!wire.contains(omitted), "{vendor}: {upstream}");
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn deepseek_builtin_applies_thinking_and_tool_history_on_the_real_wire() -> anyhow::Result<()>
{
    let captured = Arc::new(Mutex::new(None));
    let observed = Arc::clone(&captured);
    let (base_url, server) = local_upstream(1, move |request| {
        *observed.lock() = Some(request.clone());
        MockResponse::json(json!({
            "id": "deepseek-contract", "model": "deepseek-v4",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "answer", "reasoning_content": "new reasoning"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 11, "completion_tokens": 5, "total_tokens": 16, "completion_tokens_details": {"reasoning_tokens": 3}}
        }))
    })
    .await?;
    let (_directory, gateway) = gateway().await?;
    let (route, token) = provider_route_and_key(
        &gateway,
        "deepseek",
        ProviderSourceInput::Custom {
            vendor: "deepseek".to_string(),
            channel: "default".to_string(),
            protocol: Some("openai-compatible".to_string()),
            base_url,
            models_source: None,
            static_models: None,
        },
        "deepseek-v4",
        ProviderCredentialInput::ApiKey {
            value: "deepseek-test-key".into(),
        },
        Default::default(),
        json!({
            "id": "deepseek-v4",
            "name": "deepseek-v4",
        }),
    )
    .await?;
    let saved = gateway.admin().get_model(&route).await?;
    let target = &saved.targets[0];
    let mut thinking_level_map = target.thinking_level_map.clone();
    // 开关型厂商统一通过 canonical effort 触发，出口翻译为 thinking.type = "enabled"。
    let medium = thinking_level_map
        .iter_mut()
        .find(|row| row.level == stravia_runtime_contract::thinking::ThinkingLevel::Medium)
        .expect("medium mapping");
    medium.control = stravia_runtime_contract::thinking::TargetThinkingControl::Effort {
        value: "high".into(),
    };
    medium.source = stravia_core::thinking::ThinkingMappingSource::Overridden;
    gateway
        .admin()
        .update_model(
            &route,
            stravia_core::db::models::UpdateRoute {
                targets: Some(vec![stravia_core::db::models::CreateTarget {
                    config_mode: None,
                    thinking_level_map,
                    ..stravia_core::db::models::CreateTarget::from_target_config(target)
                }]),
                ..Default::default()
            },
        )
        .await?;
    let request = json!({
        "model": route,
        "stream": false,
        "reasoning_effort": "medium",
        "messages": [
            {"role": "user", "content": "first"},
            {"role": "assistant", "content": "foreign answer"},
            {"role": "user", "content": "second"},
            {"role": "assistant", "content": "native answer", "reasoning_content": "native reasoning"},
            {"role": "user", "content": "continue"}
        ],
        "tools": [{"type": "function", "function": {"name": "lookup", "parameters": {"type": "object"}}}]
    });
    let (status, response) = chat(gateway, &token, request).await?;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert!(
        response["choices"][0]["message"]["reasoning_content"]
            .as_str()
            .is_some_and(|text| text.contains("new reasoning"))
    );
    assert_eq!(
        response["usage"]["completion_tokens_details"]["reasoning_tokens"],
        3
    );
    server.await??;

    let request = captured.lock().clone().expect("wire request");
    let wire: Value = serde_json::from_slice(&request.body)?;
    assert_eq!(wire["thinking"]["type"], "enabled");
    let assistants = wire["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter(|message| message["role"] == "assistant")
        .collect::<Vec<_>>();
    assert_eq!(assistants.len(), 2);
    assert_eq!(assistants[0]["reasoning_content"], "");
    assert_eq!(assistants[1]["reasoning_content"], "native reasoning");
    Ok(())
}

#[tokio::test]
async fn command_code_discovery_returns_subscription_models_with_native_efforts()
-> anyhow::Result<()> {
    let (base_url, server) = local_upstream(3, |request| {
        MockResponse::json(match request.path.as_str() {
            "/alpha/whoami" => json!({"org":{"id":"org-local"}}),
            "/alpha/billing/subscriptions?orgId=org-local" => {
                json!({"success":true,"data":{"planId":"individual-go","status":"active"}})
            }
            "/provider/v1/models?view=client" => json!({"schemaVersion":1,"data":[
                {
                    "id":"deepseek/deepseek-v4.1-flash",
                    "name":"DeepSeek V4.1 Flash (latest)",
                    "category":"opensource",
                    "minimumPlan":"individual-go",
                    "context_length":1000000,
                    "inputModalities":["text","image"],
                    "reasoningEfforts":["off","low","high","max"]
                },
                {"id":"claude-sonnet-5-5","category":"opensource","minimumPlan":"individual-goat"},
                {"id":"claude-opus-5-5","category":"premium","minimumPlan":"individual-provider"}
            ]}),
            _ => json!({"data":[
                {"id":"deepseek/deepseek-v4.1-flash"},
                {"id":"claude-sonnet-5-5"},
                {"id":"claude-opus-5-5"}
            ]}),
        })
    })
    .await?;
    let (_directory, gateway) = gateway().await?;
    install_distributed_vendor_plugin(&gateway, "command-code").await?;
    let provider = gateway
        .admin()
        .create_provider(CreateProvider {
            name: Some("Local Command Code discovery".into()),
            source: ProviderSourceInput::Custom {
                vendor: "command-code".into(),
                channel: "default".into(),
                protocol: Some("command-code".into()),
                base_url,
                models_source: Some("catalog".into()),
                static_models: None,
            },
            credential: ProviderCredentialInput::Fields {
                values: BTreeMap::from([("apiKey".into(), json!("local-command-key"))]),
            },
            vendor_options: Default::default(),
            proxy_mode: "none".to_string(),
        })
        .await?;
    gateway.admin().sync_provider_models(&provider.id).await?;
    let models = gateway.admin().list_provider_models(&provider.id).await?;
    assert_eq!(
        models
            .models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        ["deepseek/deepseek-v4.1-flash"]
    );
    let model = gateway
        .admin()
        .get_provider_model(&provider.id, "deepseek/deepseek-v4.1-flash")
        .await?;
    assert_eq!(
        serde_json::to_value(&model.metadata.reasoning_efforts)?,
        json!(["none", "low", "high", "max"])
    );
    assert_eq!(
        model.metadata.limit.and_then(|limit| limit.context),
        Some(1000000)
    );
    let modalities = model
        .metadata
        .modalities
        .expect("declared model modalities");
    assert_eq!(modalities.input, ["text", "image"]);
    assert_eq!(modalities.output, ["text"]);
    server.await??;
    Ok(())
}

#[tokio::test]
async fn command_code_replays_unmatched_responses_reasoning_before_tool_continuation()
-> anyhow::Result<()> {
    let (base_url, server) = local_upstream(3, |request| {
        if request.path == "/alpha/generate" {
            MockResponse::bytes(
                "text/event-stream",
                b"{\"type\":\"text-delta\",\"text\":\"continued\"}\n{\"type\":\"finish\",\"finishReason\":\"stop\"}\n".to_vec(),
            )
        } else {
            MockResponse::json(json!({"ok": true}))
        }
    })
    .await?;
    let (_directory, gateway) = gateway().await?;
    install_distributed_vendor_plugin(&gateway, "command-code").await?;
    let (route, token) = provider_route_and_key(
        &gateway,
        "command-code-replay",
        ProviderSourceInput::Custom {
            vendor: "command-code".into(),
            channel: "default".into(),
            protocol: Some("command-code".into()),
            base_url,
            models_source: None,
            static_models: None,
        },
        "deepseek/deepseek-v4.1-flash",
        ProviderCredentialInput::Fields {
            values: BTreeMap::from([("apiKey".into(), json!("local-replay-key"))]),
        },
        Default::default(),
        json!({"id": "deepseek/deepseek-v4.1-flash", "reasoning_efforts": ["none", "low", "medium", "high", "xhigh", "max"]}),
    )
    .await?;
    // 压缩或编辑后的历史没有可复用父链；可读思考仍须以原生推理进入后续工具轮的上下文。
    let request = json!({
        "model": route,
        "stream": false,
        "store": false,
        "input": [
            {"role": "user", "content": "Continue the repository investigation."},
            {"type": "reasoning",
             "summary": [{"type": "summary_text", "text": "Check the selected branch."}],
             "content": [{"type": "reasoning_text", "text": "Read its build configuration first."}],
             "encrypted_content": "foreign-reasoning-state"},
            {"type": "function_call", "call_id": "call_read", "name": "read",
             "arguments": "{\"path\":\"build.conf\"}"},
            {"type": "function_call_output", "call_id": "call_read", "output": "KERNEL_BRANCH=6.18"}
        ],
        "tools": [{"type": "function", "name": "read", "parameters": {
            "type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]
        }}]
    });
    let response = stravia_core::proxy::server::create_router(gateway)
        .oneshot(
            Request::post("/v1/responses")
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&request)?))?,
        )
        .await?;
    let status = response.status();
    let response: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 16 * 1024 * 1024).await?)?;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["status"], "completed");
    assert_eq!(response["output"][0]["content"][0]["text"], "continued");

    let requests = server.await??;
    let generated = requests
        .iter()
        .find(|request| request.path == "/alpha/generate")
        .expect("continuation reached the local upstream");
    let body: Value = serde_json::from_slice(&generated.body)?;
    let messages = body["params"]["messages"].as_array().expect("messages");
    let parts = messages
        .iter()
        .flat_map(|message| message["content"].as_array().unwrap())
        .collect::<Vec<_>>();
    for text in [
        "Check the selected branch.",
        "Read its build configuration first.",
    ] {
        assert!(
            parts
                .iter()
                .any(|part| part["type"] == "reasoning" && part["text"] == text)
        );
        assert!(
            !parts
                .iter()
                .any(|part| part["type"] == "text" && part["text"] == text)
        );
    }
    assert!(
        parts
            .iter()
            .any(|part| part["type"] == "tool-call" && part["toolCallId"] == "call_read")
    );
    assert!(parts.iter().any(|part| part["type"] == "tool-result"
        && part["toolCallId"] == "call_read"
        && part["output"]["value"] == "KERNEL_BRANCH=6.18"));
    assert!(!String::from_utf8_lossy(&generated.body).contains("foreign-reasoning-state"));
    Ok(())
}

#[tokio::test]
async fn command_code_admin_option_reaches_initialization_and_inference_headers()
-> anyhow::Result<()> {
    let (base_url, server) = local_upstream(6, |request| {
        if request.path.contains("generate") {
            // The real upstream labels its NDJSON stream `text/event-stream`.
            MockResponse::bytes(
                "text/event-stream",
                b"{\"type\":\"reasoning-delta\",\"text\":\"because\"}\n{\"type\":\"text-delta\",\"text\":\"done\"}\n{\"type\":\"finish\",\"finishReason\":\"stop\",\"totalUsage\":{\"inputTokens\":7,\"outputTokens\":3}}\n".to_vec(),
            )
        } else {
            MockResponse::bytes(
                "application/json; charset=utf-8",
                b"{\n  \"ok\": true\n}\n".to_vec(),
            )
        }
    })
    .await?;
    let (_directory, gateway) = gateway().await?;
    install_distributed_vendor_plugin(&gateway, "command-code").await?;
    let (route, token) = provider_route_and_key(&gateway, "command-code", ProviderSourceInput::Custom { vendor: "command-code".to_string(), channel: "default".to_string(), protocol: Some("command-code".to_string()), base_url, models_source: None, static_models: None }, "command-r-plus", ProviderCredentialInput::Fields {
        values: BTreeMap::from([("apiKey".into(), json!("command-test-key"))]),
    }, serde_json::Map::from_iter([("zdr".into(), json!(true))]), json!({"id": "command-r-plus", "name": "command-r-plus", "reasoning_efforts": ["none", "low", "medium", "high", "xhigh", "max"]}))
    .await?;
    let provider = gateway
        .admin()
        .list_providers()
        .await?
        .into_iter()
        .find(|provider| provider.name == "command-code provider")
        .expect("Command Code provider");
    assert_eq!(provider.vendor_options, r#"{"zdr":true}"#);

    let mut observations = gateway.admin().observation_subscribe(0);
    let (status, response) = chat(
        gateway.clone(),
        &token,
        json!({"model": route, "stream": false, "messages": [{"role": "user", "content": "work"}]}),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["choices"][0]["message"]["content"], "done");
    assert!(
        response["choices"][0]["message"]["reasoning_content"]
            .as_str()
            .is_some_and(|text| text.contains("because"))
    );

    let (status, response) = chat(
        gateway.clone(),
        &token,
        json!({"model": route, "messages": [{"role": "user", "content": "work"}],
            "response_format": {"type":"json_object"}}),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["choices"][0]["message"]["content"], "done");

    let requests = server.await??;
    assert_eq!(requests.len(), 6);
    for path in [
        "/alpha/fingerprint/record",
        "/alpha/lifecycle-events",
        "/alpha/generate",
    ] {
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.path == path)
                .count(),
            2,
            "{path}"
        );
    }
    for request in requests
        .iter()
        .filter(|request| request.path.contains("generate"))
    {
        let body: Value = serde_json::from_slice(&request.body)?;
        assert!(body["params"].get("response_format").is_none());
        assert_eq!(body["params"]["messages"][0]["content"][0]["text"], "work");
    }
    assert!(
        requests
            .iter()
            .all(|request| request.headers.get("x-cmd-zdr").map(String::as_str) == Some("1"))
    );
    assert!(
        requests
            .iter()
            .any(|request| request.path == "/alpha/fingerprint/record")
    );
    assert!(
        requests
            .iter()
            .any(|request| request.path == "/alpha/lifecycle-events")
    );
    assert!(
        requests
            .iter()
            .any(|request| request.path.contains("generate"))
    );
    let (interaction_id, _) = finished_observation(&gateway, &mut observations).await?;
    let records = observation_bundle_records(&gateway, &interaction_id).await?;
    let generated_records = records
        .iter()
        .filter(|record| {
            record["direction"] == "upstream_response"
                && record["message_type"] == "body_chunk"
                && record["url"]
                    .as_str()
                    .is_some_and(|url| url.contains("generate"))
        })
        .collect::<Vec<_>>();
    assert!(
        !generated_records.is_empty(),
        "builtin Wasm response Wire is missing"
    );
    assert!(generated_records.iter().all(|record| {
        record["layer"] == "wire"
            && record["stage"].is_null()
            && record["model_turn_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
            && record["attempt_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
    }));
    let generated = generated_records
        .iter()
        .try_fold(Vec::new(), |mut body, record| {
            body.extend(wire_payload_bytes(record)?);
            Ok::<_, anyhow::Error>(body)
        })?;
    assert_eq!(
        generated.as_slice(),
        b"{\"type\":\"reasoning-delta\",\"text\":\"because\"}\n{\"type\":\"text-delta\",\"text\":\"done\"}\n{\"type\":\"finish\",\"finishReason\":\"stop\",\"totalUsage\":{\"inputTokens\":7,\"outputTokens\":3}}\n",
        "the actual builtin Wasm transport must retain raw NDJSON response bytes"
    );
    for path in ["/alpha/fingerprint/record", "/alpha/lifecycle-events"] {
        let response = records
            .iter()
            .filter(|record| {
                record["direction"] == "upstream_response"
                    && record["message_type"] == "body_chunk"
                    && record["url"]
                        .as_str()
                        .is_some_and(|url| url.ends_with(path))
            })
            .try_fold(Vec::new(), |mut body, record| {
                body.extend(wire_payload_bytes(record)?);
                Ok::<_, anyhow::Error>(body)
            })?;
        let payload: Value = serde_json::from_slice(&response)?;
        assert_eq!(payload, json!({"ok": true}), "{path}");
    }
    Ok(())
}

fn proto_varint(mut value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            return out;
        }
    }
}

fn proto_key(field: u32, wire: u8) -> Vec<u8> {
    proto_varint(((field as u64) << 3) | u64::from(wire))
}

fn proto_len(field: u32, bytes: &[u8]) -> Vec<u8> {
    let mut out = proto_key(field, 2);
    out.extend(proto_varint(bytes.len() as u64));
    out.extend_from_slice(bytes);
    out
}

fn proto_string(field: u32, value: &str) -> Vec<u8> {
    proto_len(field, value.as_bytes())
}

fn proto_u64(field: u32, value: u64) -> Vec<u8> {
    let mut out = proto_key(field, 0);
    out.extend(proto_varint(value));
    out
}

fn proto_f64(field: u32, price: f64) -> Vec<u8> {
    let mut out = proto_key(field, 1);
    out.extend_from_slice(&price.to_le_bytes());
    out
}

fn devin_model_entry(selector: &str, label: &str, alias: &str, router: bool) -> Vec<u8> {
    let mut info = Vec::new();
    info.extend(proto_string(23, alias));
    if selector.ends_with("medium") {
        info.extend(proto_string(20, "opus48"));
    }
    if router {
        info.extend(proto_u64(25, 1));
    }
    let mut entry = Vec::new();
    entry.extend(proto_string(1, label));
    entry.extend(proto_u64(5, 1));
    entry.extend(proto_u64(10, 3));
    entry.extend(proto_u64(18, 200_000));
    entry.extend(proto_string(22, selector));
    entry.extend(proto_len(23, &info));
    for (component, price) in [("Input", 5.0), ("Cached input", 0.5), ("Output", 25.0)] {
        let mut row = proto_string(1, component);
        row.extend(proto_f64(2, price));
        entry.extend(proto_len(32, &row));
    }
    entry
}

fn devin_catalog_fixture() -> Vec<u8> {
    let mut out = Vec::new();
    out.extend(proto_len(
        1,
        &devin_model_entry(
            "claude-opus-4.8-medium",
            "Claude Opus 4.8 Medium",
            "claude-opus-4.8",
            true,
        ),
    ));
    out.extend(proto_len(
        1,
        &devin_model_entry(
            "claude-opus-4.8-high",
            "Claude Opus 4.8 High",
            "claude-opus-4.8",
            false,
        ),
    ));
    out
}

fn devin_assignment_fixture() -> Vec<u8> {
    let mut assignment = Vec::new();
    assignment.extend(proto_string(1, "assignment-jwt"));
    assignment.extend(proto_string(2, "resolved-model-uid"));
    proto_len(1, &assignment)
}

fn connect_frame(flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![flags];
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn devin_chat_fixture() -> Vec<u8> {
    let mut metadata = Vec::new();
    metadata.extend(proto_u64(2, 13));
    metadata.extend(proto_u64(3, 5));
    metadata.extend(proto_string(9, "resolved-model-uid"));
    let mut payload = Vec::new();
    payload.extend(proto_string(3, "devin answer"));
    payload.extend(proto_len(7, &metadata));
    payload.extend(proto_u64(5, 2));
    let mut out = Vec::new();
    // 同时覆盖重复标识去重与宿主独立接收超过旧上限的有效元数据更新。
    for index in 0..64 {
        let model = proto_string(9, &format!("resolved-model-{index}"));
        let frame = connect_frame(0, &proto_len(7, &model));
        for _ in 0..4 {
            out.extend_from_slice(&frame);
        }
    }
    out.extend(connect_frame(0, &payload));
    out.extend(connect_frame(2, b"{}"));
    out
}

#[tokio::test]
async fn manually_installed_devin_discovers_families_assigns_a_router_and_streams_real_protobuf()
-> anyhow::Result<()> {
    // These independent requests have no scoped transport affinity: each needs
    // its own cascade-bound assignment, even when the user text is identical.
    let (base_url, server) = local_upstream(7, |request| {
        if request.path.ends_with("/GetCliModelConfigs") {
            MockResponse::bytes("application/proto", devin_catalog_fixture())
        } else if request.path.ends_with("/AssignModel") {
            MockResponse::bytes("application/proto", devin_assignment_fixture())
        } else if request.path.ends_with("/GetChatMessage") {
            MockResponse::bytes("application/connect+proto", devin_chat_fixture())
        } else {
            MockResponse {
                status: "404 Not Found",
                content_type: "application/json",
                body: br#"{"error":"unexpected Devin path"}"#.to_vec(),
            }
        }
    })
    .await?;
    let (_directory, gateway) = gateway().await?;
    install_distributed_vendor_plugin(&gateway, "devin").await?;
    // 授权码兑换只发往固定的 server.codeium.com；这里不经过真实登录，直接写入已授权的凭据。
    let provider = gateway
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: "Devin contract provider".into(),
            vendor: Some("devin".into()),
            protocol: "devin-connect".into(),
            base_url,
            preset_key: None,
            channel: Some("devin".into()),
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
                driver_key: "devin".into(),
                scheme: "oauth_auth_code_pkce".into(),
                access_token: "devin-test-token".into(),
                ..UpsertOAuthCredential::default()
            },
        )
        .await?;
    let summary = gateway.admin().sync_provider_models(&provider.id).await?;
    assert!(summary.added >= 1);
    let models = gateway.admin().list_provider_models(&provider.id).await?;
    assert!(
        models
            .models
            .iter()
            .any(|model| model.id == "claude-opus-4.8")
    );
    let family = gateway
        .admin()
        .get_provider_model(&provider.id, "claude-opus-4.8")
        .await?;
    assert_eq!(family.metadata.family.as_deref(), Some("claude-opus-4.8"));
    assert_eq!(
        family.metadata.extensions["selector"],
        "claude-opus-4.8-medium"
    );
    assert_eq!(
        family.metadata.extensions["devin"]["routers"],
        json!(["claude-opus-4.8-medium"])
    );
    assert_eq!(family.metadata.extensions["upstream_provider"], "anthropic");
    assert_eq!(family.metadata.extensions["context_window"], 200_000);
    // 渠道协议报价优先于目录与官方参考价，按美元／百万 Token 原样进入标准 cost。
    let cost = family.metadata.cost.as_ref().expect("Devin quote");
    assert_eq!(cost.prices.input, Some(rust_decimal::Decimal::from(5)));
    assert_eq!(cost.prices.output, Some(rust_decimal::Decimal::from(25)));
    assert_eq!(
        cost.prices.cache_read,
        Some(rust_decimal::Decimal::new(5, 1))
    );
    let modalities = family.metadata.modalities.as_ref().unwrap();
    assert_eq!(modalities.input, ["text", "image"]);
    assert_eq!(modalities.output, ["text"]);
    assert_eq!(
        serde_json::to_value(&family.metadata.reasoning_efforts)?,
        json!(["medium", "high"])
    );

    let route = gateway
        .admin()
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "devin-contract-route".into(),
            display_name: None,
            balance: None,
            targets: vec![stravia_core::db::models::CreateTarget {
                provider_id: provider.id,
                worker_id: None,
                worker_engine_id: None,
                model: "claude-opus-4.8".into(),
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
        .await?;
    let project = gateway
        .admin()
        .create_project(stravia_core::db::models::CreateProject {
            name: "Devin contract project".into(),
            model_ids: vec![route.id.clone().into()],
            ..Default::default()
        })
        .await?;
    let key = gateway
        .admin()
        .create_api_key(CreateApiKey {
            key: None,
            name: "Devin contract key".into(),
            project_id: Some(project.id),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: false,
            spend_limit: None,
        })
        .await?;
    let request = json!({
        "model": route.model_id,
        "stream": false,
        "messages": [{"role": "user", "content": "hello"}],
        "tools": [{"type": "function", "function": {"name": "lookup", "parameters": {"type": "object"}}}],
        "tool_choice": "required",
        "parallel_tool_calls": false,
        "seed": 7,
        "presence_penalty": 0.5,
        "frequency_penalty": 0.5,
        "stop": ["END"],
        "response_format": {"type": "json_object"},
        "n": 2,
        "logprobs": true,
        "top_logprobs": 2,
        "logit_bias": {"1": 1},
        "prediction": {"type": "content", "content": "draft"},
        "prompt_cache_retention": "24h",
        "verbosity": "low"
    });
    let response = stravia_core::proxy::server::create_router(gateway.clone())
        .oneshot(
            Request::post("/v1/responses")
                .header("authorization", format!("Bearer {}", key.token))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&json!({
                    "model": route.model_id,
                    "stream": false,
                    "input": [
                        {"role": "user", "content": "hello"},
                        {"type": "compaction", "encrypted_content": "opaque-compaction-state"}
                    ]
                }))?))?,
        )
        .await?;
    let status = response.status();
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 16 * 1024 * 1024).await?)?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "completed");
    assert_eq!(body["output"][0]["content"][0]["text"], "devin answer");
    // Metadata provides known token totals without a UsageStats breakdown;
    // Responses fills required cached/reasoning details with 0.
    assert_eq!(
        body["usage"],
        json!({
            "input_tokens": 13,
            "input_tokens_details": {"cached_tokens": 0},
            "output_tokens": 5,
            "output_tokens_details": {"reasoning_tokens": 0},
            "total_tokens": 18
        })
    );
    let (status, response) = chat(gateway.clone(), &key.token, request).await?;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["choices"][0]["message"]["content"], "devin answer");
    assert_eq!(
        response["usage"],
        json!({"prompt_tokens": 13, "completion_tokens": 5, "total_tokens": 18})
    );

    let response = stravia_core::proxy::server::create_router(gateway)
        .oneshot(
            Request::post("/v1/responses")
                .header("authorization", format!("Bearer {}", key.token))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&json!({
                    "model": route.model_id,
                    "input": "hello",
                    "stream": false,
                    "tools": [{"type": "function", "name": "lookup", "parameters": {"type": "object"}}],
                    "tool_choice": {
                        "type": "allowed_tools",
                        "mode": "required",
                        "tools": [{"type": "function", "name": "lookup"}]
                    },
                    "parallel_tool_calls": true,
                    "max_tool_calls": 1,
                    "truncation": "auto",
                    "context_management": [{"type": "compaction", "compact_threshold": 2000}],
                    "text": {"format": {"type": "json_schema", "name": "answer", "schema": {"type": "object"}}}
                }))?))?,
        )
        .await?;
    let status = response.status();
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 16 * 1024 * 1024).await?)?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["output"][0]["content"][0]["text"], "devin answer");
    assert_eq!(
        body["usage"],
        json!({
            "input_tokens": 13,
            "input_tokens_details": {"cached_tokens": 0},
            "output_tokens": 5,
            "output_tokens_details": {"reasoning_tokens": 0},
            "total_tokens": 18
        })
    );

    let requests = server.await??;
    assert_eq!(
        requests
            .iter()
            .map(|request| request.path.rsplit('/').next().unwrap())
            .collect::<Vec<_>>(),
        [
            "GetCliModelConfigs",
            "AssignModel",
            "GetChatMessage",
            "AssignModel",
            "GetChatMessage",
            "AssignModel",
            "GetChatMessage",
        ]
    );
    let mut cascades = Vec::new();
    let (pairs, rest) = requests[1..].as_chunks::<2>();
    assert!(rest.is_empty(), "unpaired Devin request");
    for [assignment, inference] in pairs {
        // AssignModel ends with field #3 (a 36-byte cascade UUID); the same
        // identity must be carried in GetChatMessage field #16.
        assert!(assignment.body.len() >= 38, "missing AssignModel cascade");
        let cascade = std::str::from_utf8(&assignment.body[assignment.body.len() - 36..])?;
        assert!(assignment.body.ends_with(&proto_string(3, cascade)));
        assert!(
            !cascades.contains(&cascade),
            "independent requests must not reuse a native cascade"
        );
        cascades.push(cascade);
        let cascade_field = proto_string(16, cascade);
        assert!(
            inference
                .body
                .windows(cascade_field.len())
                .any(|window| window == cascade_field),
            "each inference must use its own AssignModel cascade"
        );
        let jwt_field = proto_string(26, "assignment-jwt");
        assert!(
            inference
                .body
                .windows(jwt_field.len())
                .any(|window| window == jwt_field),
            "each inference must carry the assignment JWT"
        );
    }
    for request in requests
        .iter()
        .filter(|request| request.path.ends_with("/GetChatMessage"))
    {
        assert!(
            request
                .body
                .windows(b"hello".len())
                .any(|window| window == b"hello"),
            "omission must preserve the original user text"
        );
        assert!(
            !request
                .body
                .windows(b"opaque-compaction-state".len())
                .any(|window| window == b"opaque-compaction-state"),
            "unsupported compaction state must not be sent upstream"
        );
    }
    let catalog = requests
        .iter()
        .find(|request| request.path.ends_with("/GetCliModelConfigs"))
        .expect("catalog request");
    let assign = requests
        .iter()
        .find(|request| request.path.ends_with("/AssignModel"))
        .expect("AssignModel request");
    let chat = requests
        .iter()
        .find(|request| request.path.ends_with("/GetChatMessage"))
        .expect("GetChatMessage request");
    assert_eq!(
        catalog.headers.get("content-type").map(String::as_str),
        Some("application/proto")
    );
    assert!(
        catalog
            .body
            .windows("devin-test-token".len())
            .any(|window| window == b"devin-test-token")
    );
    assert!(
        assign
            .body
            .windows("claude-opus-4.8-medium".len())
            .any(|window| window == b"claude-opus-4.8-medium")
    );
    assert!(
        chat.body
            .windows("resolved-model-uid".len())
            .any(|window| window == b"resolved-model-uid")
    );
    assert!(
        chat.body
            .windows("assignment-jwt".len())
            .any(|window| window == b"assignment-jwt")
    );
    Ok(())
}

type ParsedConnectImages = (bool, Vec<(String, Vec<u8>)>);

fn parse_connect_request_images(body: &[u8]) -> anyhow::Result<ParsedConnectImages> {
    use base64::Engine as _;
    use std::io::Read as _;

    anyhow::ensure!(body.len() >= 5, "Connect frame shorter than 5 bytes");
    let flags = body[0];
    let declared_len = u32::from_be_bytes(body[1..5].try_into().unwrap()) as usize;
    let payload = &body[5..];
    anyhow::ensure!(
        declared_len == payload.len(),
        "Connect frame length mismatch: header={declared_len}, actual={}",
        payload.len()
    );
    let compressed = (flags & 0x01) != 0;
    let proto_bytes = if compressed {
        let mut decoder = flate2::read::GzDecoder::new(payload);
        let mut out = Vec::new();
        decoder.read_to_end(&mut out)?;
        out
    } else {
        payload.to_vec()
    };

    fn read_varint(buf: &[u8], pos: &mut usize) -> anyhow::Result<u64> {
        let mut shift = 0u32;
        let mut val = 0u64;
        loop {
            let byte = *buf
                .get(*pos)
                .ok_or_else(|| anyhow::anyhow!("truncated protobuf varint"))?;
            *pos += 1;
            val |= u64::from(byte & 0x7f) << shift;
            if (byte & 0x80) == 0 {
                return Ok(val);
            }
            shift += 7;
            anyhow::ensure!(shift < 64, "protobuf varint overflow");
        }
    }

    fn parse_fields(buf: &[u8]) -> anyhow::Result<Vec<(u32, u8, &[u8])>> {
        let mut out: Vec<(u32, u8, &[u8])> = Vec::new();
        let mut pos = 0usize;
        while pos < buf.len() {
            let tag = read_varint(buf, &mut pos)?;
            let number = (tag >> 3) as u32;
            let wire = (tag & 0x07) as u8;
            anyhow::ensure!(number > 0, "invalid protobuf field 0");
            match wire {
                0 => {
                    let _ = read_varint(buf, &mut pos)?;
                    out.push((number, wire, &[]));
                }
                1 => {
                    anyhow::ensure!(pos + 8 <= buf.len(), "truncated fixed64");
                    pos += 8;
                    out.push((number, wire, &[]));
                }
                2 => {
                    let len = usize::try_from(read_varint(buf, &mut pos)?)?;
                    let slice = buf
                        .get(pos..pos + len)
                        .ok_or_else(|| anyhow::anyhow!("truncated length-delimited field"))?;
                    pos += len;
                    out.push((number, wire, slice));
                }
                5 => {
                    anyhow::ensure!(pos + 4 <= buf.len(), "truncated fixed32");
                    pos += 4;
                    out.push((number, wire, &[]));
                }
                other => anyhow::bail!("unsupported wire type {other}"),
            }
        }
        Ok(out)
    }

    let mut images = Vec::new();
    for (num, wire, bytes) in parse_fields(&proto_bytes)? {
        if num == 3 && wire == 2 {
            for (mnum, mwire, mbytes) in parse_fields(bytes)? {
                if mnum == 10 && mwire == 2 {
                    let mut b64 = None;
                    let mut mime = None;
                    for (inum, iwire, ibytes) in parse_fields(mbytes)? {
                        if inum == 1 && iwire == 2 {
                            b64 = Some(std::str::from_utf8(ibytes)?.to_owned());
                        } else if inum == 2 && iwire == 2 {
                            mime = Some(std::str::from_utf8(ibytes)?.to_owned());
                        }
                    }
                    let b64 = b64.ok_or_else(|| anyhow::anyhow!("ImageData missing #1 base64"))?;
                    anyhow::ensure!(
                        !b64.starts_with("stravia_b64_"),
                        "unexpanded deferred media token leaked into protobuf: {b64}"
                    );
                    let decoded = base64::engine::general_purpose::STANDARD.decode(&b64)?;
                    images.push((mime.unwrap_or_default(), decoded));
                }
            }
        }
    }
    Ok((compressed, images))
}

#[tokio::test]
async fn manually_installed_devin_sends_valid_connect_protobuf_images_uncompressed_and_gzipped()
-> anyhow::Result<()> {
    use base64::Engine as _;

    // 1x1 PNG (< 8 KiB -> uncompressed Connect frame) and 10 KiB synthetic PNG payload
    // (>= 8 KiB -> gzip-compressed Connect frame).
    let small_png: Vec<u8> = vec![
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xde, 0x00, 0x00, 0x00, 0x0c, 0x49, 0x44, 0x41, 0x54, 0x08, 0xd7, 0x63, 0xf8,
        0xcf, 0xc0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xdd, 0x8d, 0xb0, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];
    let mut large_png = small_png.clone();
    large_png.extend((0..10_000usize).map(|i| (i.wrapping_mul(31) & 0xff) as u8));
    let small_data_url = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&small_png)
    );
    let large_data_url = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&large_png)
    );

    let (base_url, server) = local_upstream(5, |request| {
        if request.path.ends_with("/GetCliModelConfigs") {
            MockResponse::bytes("application/proto", devin_catalog_fixture())
        } else if request.path.ends_with("/AssignModel") {
            MockResponse::bytes("application/proto", devin_assignment_fixture())
        } else if request.path.ends_with("/GetChatMessage") {
            match parse_connect_request_images(&request.body) {
                Ok(_) => MockResponse::bytes("application/connect+proto", devin_chat_fixture()),
                Err(error) => MockResponse {
                    status: "400 Bad Request",
                    content_type: "application/json",
                    body: serde_json::to_vec(&json!({ "error": error.to_string() })).unwrap(),
                },
            }
        } else {
            MockResponse {
                status: "404 Not Found",
                content_type: "application/json",
                body: br#"{"error":"unexpected Devin path"}"#.to_vec(),
            }
        }
    })
    .await?;

    let (_directory, gateway) = gateway().await?;
    install_distributed_vendor_plugin(&gateway, "devin").await?;
    let provider = gateway
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: "Devin image provider".into(),
            vendor: Some("devin".into()),
            protocol: "devin-connect".into(),
            base_url,
            preset_key: None,
            channel: Some("devin".into()),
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
                driver_key: "devin".into(),
                scheme: "oauth_auth_code_pkce".into(),
                access_token: "devin-test-token".into(),
                ..UpsertOAuthCredential::default()
            },
        )
        .await?;
    gateway.admin().sync_provider_models(&provider.id).await?;
    let route = gateway
        .admin()
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "devin-image-route".into(),
            display_name: None,
            balance: None,
            targets: vec![stravia_core::db::models::CreateTarget {
                provider_id: provider.id,
                worker_id: None,
                worker_engine_id: None,
                model: "claude-opus-4.8".into(),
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
        .await?;
    let project = gateway
        .admin()
        .create_project(stravia_core::db::models::CreateProject {
            name: "Devin image project".into(),
            model_ids: vec![route.id.clone().into()],
            ..Default::default()
        })
        .await?;
    let key = gateway
        .admin()
        .create_api_key(CreateApiKey {
            key: None,
            name: "Devin image key".into(),
            project_id: Some(project.id),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: false,
            spend_limit: None,
        })
        .await?;

    for data_url in [&small_data_url, &large_data_url] {
        let (status, response) = chat(
            gateway.clone(),
            &key.token,
            json!({
                "model": route.model_id,
                "stream": false,
                "messages": [{
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "describe image"},
                        {"type": "image_url", "image_url": {"url": data_url}}
                    ]
                }]
            }),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["choices"][0]["message"]["content"], "devin answer");
    }

    let requests = server.await??;
    let chat_requests: Vec<_> = requests
        .iter()
        .filter(|request| request.path.ends_with("/GetChatMessage"))
        .collect();
    assert_eq!(chat_requests.len(), 2);

    let (small_compressed, small_images) = parse_connect_request_images(&chat_requests[0].body)?;
    assert!(
        !small_compressed,
        "small image frame should stay uncompressed"
    );
    assert_eq!(small_images, vec![("image/png".to_string(), small_png)]);

    let (large_compressed, large_images) = parse_connect_request_images(&chat_requests[1].body)?;
    assert!(
        large_compressed,
        "large image frame (>= 8KiB) should be gzip-compressed"
    );
    assert_eq!(large_images, vec![("image/png".to_string(), large_png)]);
    Ok(())
}

#[tokio::test]
async fn devin_oauth_start_is_owned_by_the_manually_installed_component_without_contacting_production()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = Gateway::from_storage(
        GatewayConfig {
            data_dir: directory.path().to_path_buf(),
            ..Default::default()
        },
        Arc::new(MemoryStorage::new(Vec::new(), Vec::new(), Vec::new())),
    )
    .await?;
    install_distributed_vendor_plugin(&gateway, "devin").await?;
    let started = gateway
        .admin()
        .init_oauth_session(
            AuthSessionCandidate {
                vendor_id: "devin".into(),
                channel: "devin".into(),
                provider_id: None,
                base_url: "http://127.0.0.1:9".into(),
                protocol: Some("devin-connect".into()),
                options: Default::default(),
                credentials: Default::default(),
                proxy_mode: "none".to_string(),
            },
            OAuthSessionStartOptions {
                callback_mode: OAuthCallbackMode::Manual,
                redirect_uri: "http://127.0.0.1/callback".into(),
                listener_port: None,
                fallback_reason: Some("contract test uses manual callback capture".into()),
            },
        )
        .await?;
    assert_eq!(started.vendor_id, "devin");
    assert_eq!(started.channel, "devin");
    assert_eq!(started.redirect_uri, "http://127.0.0.1/callback");
    let auth_url = started.auth_url.expect("Devin authorization URL");
    assert!(auth_url.starts_with("https://app.devin.ai/auth/cli/continue?"));
    assert!(auth_url.contains("state="));
    assert!(auth_url.contains("code_challenge="));
    gateway
        .admin()
        .cancel_oauth_session(&started.session_id)
        .await?;
    Ok(())
}

#[tokio::test]
async fn anthropic_adapter_deduplicates_versioned_base_urls_and_scopes_display_default()
-> anyhow::Result<()> {
    let cases = [
        (
            "minimax-cn-coding-plan-with-v1",
            "minimax-cn-coding-plan",
            "/anthropic/v1",
            "/anthropic/v1/messages",
            "/anthropic/v1/models",
            false,
        ),
        (
            "minimax-cn-coding-plan-without-v1",
            "minimax-cn-coding-plan",
            "/anthropic",
            "/anthropic/v1/messages",
            "/anthropic/v1/models",
            false,
        ),
        (
            "anthropic-with-v1",
            "anthropic",
            "/v1",
            "/v1/messages",
            "/v1/models",
            true,
        ),
    ];

    for (name, vendor, base_suffix, expected_messages_path, expected_models_path, expect_display) in
        cases
    {
        let expected_messages = expected_messages_path.to_string();
        let expected_models = expected_models_path.to_string();
        let expected_requests = if vendor == "anthropic" { 3 } else { 2 };
        let (origin, server) = local_upstream(expected_requests, move |request| {
            if request.path == expected_messages {
                MockResponse::json(json!({
                    "id": "msg-dedup",
                    "model": "MiniMax-M4",
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "checked", "signature": "sig"},
                        {"type": "text", "text": "ok"}
                    ],
                    "stop_reason": "end_turn",
                    "usage": {"input_tokens": 2, "output_tokens": 3}
                }))
            } else if request.path == expected_models {
                MockResponse::json(json!({
                    "data": [
                        {"id": "MiniMax-M4", "display_name": "MiniMax-M4"},
                        {"id": "claude-discovered", "display_name": "Claude Discovered"}
                    ]
                }))
            } else {
                MockResponse::status_json(
                    "404 Not Found",
                    json!({"error": {"type": "not_found_error", "message": format!("unexpected path {}", request.path)}}),
                )
            }
        })
        .await?;

        let (_directory, gateway) = gateway().await?;
        let (route, token) = provider_route_and_key(
            &gateway,
            name,
            ProviderSourceInput::Custom {
                vendor: vendor.to_string(),
                channel: "default".to_string(),
                protocol: Some("anthropic-messages".to_string()),
                base_url: format!("{origin}{base_suffix}"),
                models_source: None,
                static_models: None,
            },
            "MiniMax-M4",
            ProviderCredentialInput::ApiKey {
                value: "test-key".into(),
            },
            Default::default(),
            json!({
                "id": "MiniMax-M4",
                "name": "MiniMax-M4",
                "reasoning_efforts": ["low", "medium", "high", "xhigh", "max"]
            }),
        )
        .await?;
        let provider_id = gateway.admin().list_providers().await?[0].id.clone();

        let check = gateway
            .admin()
            .test_provider(
                &provider_id,
                stravia_core::admin::ProviderConnectionCheckInput::default(),
            )
            .await?;
        assert!(
            matches!(
                check,
                stravia_core::db::models::ProviderConnectionCheckResult::Passed { .. }
            ),
            "{name}: connection check failed: {check:?}"
        );

        if vendor == "anthropic" {
            let synced = gateway.admin().sync_provider_models(&provider_id).await?;
            assert!(
                synced.added >= 1,
                "{name}: expected live discovery to sync at least 1 model"
            );
        }

        let (status, response) = chat(
            gateway,
            &token,
            json!({
                "model": route,
                "stream": false,
                "reasoning_effort": "high",
                "messages": [{"role": "user", "content": "你好"}]
            }),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{name}: {response}");
        assert_eq!(response["choices"][0]["message"]["content"], "ok", "{name}");

        let requests = server.await??;
        assert_eq!(requests.len(), expected_requests, "{name}");
        assert_eq!(requests[0].path, expected_models_path, "{name}");
        if vendor == "anthropic" {
            assert_eq!(requests[1].path, expected_models_path, "{name}");
        }
        let infer_request = requests.last().expect("inference request");
        assert_eq!(infer_request.path, expected_messages_path, "{name}");

        let body: Value = serde_json::from_slice(&infer_request.body)?;
        assert_eq!(body["output_config"]["effort"], "high", "{name}");
        if expect_display {
            assert_eq!(body["thinking"]["display"], "summarized", "{name}");
        } else {
            assert!(
                body.pointer("/thinking/display").is_none(),
                "{name}: unexpected thinking.display in {body}"
            );
        }
    }
    Ok(())
}
