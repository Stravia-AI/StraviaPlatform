use std::collections::BTreeMap;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use stravia_admin::GatewayAdminExt;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use stravia_core::Gateway;
use stravia_core::config::GatewayConfig;
use stravia_core::db::models::{
    CreateApiKey, CreateProvider, CreateRoute, ProviderCredentialInput, ProviderSourceInput,
};
use stravia_core::provider_models::CreateManualProviderModel;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tower::ServiceExt;

use crate::vendor_plugin_artifacts::install_distributed_vendor_plugin;

#[path = "../../crates/stravia-vendor-base/tests/gateway/vendor_builtin_contract.rs"]
mod base;
#[path = "../../crates/stravia-vendor-command-code/tests/gateway/vendor_builtin_contract.rs"]
mod command_code;
#[path = "../../crates/stravia-vendor-devin/tests/gateway/vendor_builtin_contract.rs"]
mod devin;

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
            spend_reset_policy: None,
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
    assert!(
        openai
            .channels
            .iter()
            .all(|channel| channel.id != "codex" && channel.id != "siwc")
    );
    let xai = profile("xai");
    assert_eq!(xai.catalog_id.as_deref(), Some("xai"));
    assert!(xai.channels.iter().any(|channel| channel.id == "default"));
    assert!(xai.channels.iter().all(|channel| channel.id != "grok"));
    for (provider_id, catalog_id, channel_ids) in [
        ("openai-codex", "openai", &["codex", "siwc"][..]),
        ("xai-grok", "xai", &["grok"][..]),
        ("command-code", "commandcode", &["default"][..]),
        ("devin", "devin", &["devin"][..]),
    ] {
        let dedicated = profile(provider_id);
        assert_eq!(dedicated.catalog_id.as_deref(), Some(catalog_id));
        assert_eq!(
            dedicated
                .channels
                .iter()
                .map(|channel| channel.id.as_str())
                .collect::<Vec<_>>(),
            channel_ids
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
    for (api, dedicated, api_channel, dedicated_channels) in [
        (openai, codex, "default", &["codex", "siwc"][..]),
        (xai, grok, "default", &["grok"][..]),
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
            dedicated_channels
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
