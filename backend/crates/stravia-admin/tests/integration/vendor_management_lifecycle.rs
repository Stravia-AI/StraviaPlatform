use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use stravia_admin::GatewayAdminExt;

use anyhow::Context;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request as AxumRequest, State};
use axum::http::{HeaderMap, Method, Request, StatusCode, Uri};
use axum::response::Response;

use stravia_admin::{ForestQuery, ProviderConfigurationPreviewInput, ProviderConnectionCheckInput};
use stravia_core::Gateway;
use stravia_core::auth::{
    AuthCompletionInput, AuthCompletionValue, AuthSessionCandidate, AuthSessionStatusData,
    OAuthCallbackMode, OAuthSessionStartOptions,
};
use stravia_core::config::GatewayConfig;
use stravia_core::data_paths::DataPaths;
use stravia_core::db::models::{
    ConnectionCheckStage, CreateApiKey, CreateProvider, CreateRoute, ProviderConnectionCheckResult,
    ProviderCredentialInput, ProviderCredentialVersion, ProviderSourceInput, UpdateProvider,
};
use stravia_core::plugin::ConfirmPluginUpdate;
use stravia_core::proxy::server::create_router;
use stravia_core::storage::{DynStorage, MemoryStorage};
use stravia_runtime_contract::protocol::ir::AiResponse;
use stravia_vendor_sdk::ConnectionCheckVerification;
use tokio::sync::{mpsc, oneshot};
use tower::ServiceExt;

#[path = "vendor_management_lifecycle/reset.rs"]
mod vendor_management_reset;

const MANAGEMENT_VENDOR: &str = "fixture.management";
const OTHER_VENDOR: &str = "fixture.management.other";
const MODEL_ID: &str = "management-model";
const PAGINATED_MODEL_ID: &str = "management-model-paginated";

struct PendingUpstream {
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Vec<u8>,
    response: oneshot::Sender<UpstreamReply>,
}

impl PendingUpstream {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }

    fn operation(&self) -> &str {
        self.header("x-management-operation")
            .expect("management operation header")
    }

    fn reject_expired_inference(self) {
        assert_eq!(self.operation(), "infer");
        assert_eq!(
            self.header("authorization"),
            Some("Bearer expired-access-token")
        );
        self.reply(UpstreamReply {
            status: StatusCode::UNAUTHORIZED,
            body: br#"{"error":{"type":"authentication_error","message":"expired token"}}"#
                .to_vec(),
        });
    }

    fn reply(self, reply: UpstreamReply) {
        let _ = self.response.send(reply);
    }
}

#[derive(Clone)]
struct UpstreamReply {
    status: StatusCode,
    body: Vec<u8>,
}

impl UpstreamReply {
    fn json(value: serde_json::Value) -> Self {
        Self {
            status: StatusCode::OK,
            body: serde_json::to_vec(&value).expect("serialize upstream response"),
        }
    }

    fn token(access_token: &str, refresh_token: &str) -> Self {
        Self::json(serde_json::json!({
            "access_token": access_token,
            "refresh_token": refresh_token,
            "expires_at_unix_ms": 4_102_444_800_000_i64
        }))
    }

    fn models() -> Self {
        Self::model_page(MODEL_ID, "Management Model", None)
    }

    fn model_page(model_id: &str, display_name: &str, next_cursor: Option<&str>) -> Self {
        Self::json(serde_json::json!({
            "models": [{
                "id": model_id,
                "display_name": display_name,
                "family": "management",
                "selector": "management-selector"
            }],
            "next_cursor": next_cursor
        }))
    }

    fn allowance(remaining: &str) -> Self {
        Self::json(serde_json::json!({ "remaining": remaining }))
    }

    fn inference(text: &str) -> Self {
        let mut response = AiResponse::new("management-response", MODEL_ID);
        response.push_output_text(text);
        response.usage.prompt_tokens = 11;
        response.usage.completion_tokens = 7;
        response.usage.total_tokens = 18;
        response.usage.required_components_known = true;
        response.usage.cache_read_tokens = Some(2);
        Self::json(serde_json::to_value(response).expect("serialize canonical response"))
    }
}

struct TestUpstream {
    base_url: String,
    requests: mpsc::UnboundedReceiver<PendingUpstream>,
    task: tokio::task::JoinHandle<()>,
}

impl TestUpstream {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind management fixture upstream");
        let address = listener.local_addr().expect("management upstream address");
        let (sender, requests) = mpsc::unbounded_channel();
        let router = Router::new().fallback(capture_upstream).with_state(sender);
        let task = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("serve management fixture upstream");
        });
        Self {
            base_url: format!("http://{address}"),
            requests,
            task,
        }
    }

    async fn next(&mut self) -> PendingUpstream {
        self.requests
            .recv()
            .await
            .expect("management fixture upstream request")
    }

    async fn take_operations(&mut self, count: usize) -> HashMap<String, PendingUpstream> {
        let mut requests = HashMap::new();
        for _ in 0..count {
            let request = self.next().await;
            let operation = request.operation().to_owned();
            assert!(
                requests.insert(operation.clone(), request).is_none(),
                "duplicate active management operation: {operation}"
            );
        }
        requests
    }

    fn assert_no_request(&mut self) {
        assert!(
            self.requests.try_recv().is_err(),
            "an unavailable Target must not reach the upstream"
        );
    }
}

impl Drop for TestUpstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn capture_upstream(
    State(sender): State<mpsc::UnboundedSender<PendingUpstream>>,
    request: AxumRequest,
) -> Response {
    let (parts, body) = request.into_parts();
    let body = to_bytes(body, 4 * 1024 * 1024)
        .await
        .expect("read management fixture request")
        .to_vec();
    let (response, receiver) = oneshot::channel();
    sender
        .send(PendingUpstream {
            method: parts.method,
            uri: parts.uri,
            headers: parts.headers,
            body,
            response,
        })
        .expect("test receives management fixture request");
    let reply = receiver.await.unwrap_or(UpstreamReply {
        status: StatusCode::GONE,
        body: Vec::new(),
    });
    Response::builder()
        .status(reply.status)
        .header("content-type", "application/json")
        .body(Body::from(reply.body))
        .expect("management upstream response")
}

async fn new_gateway(data_dir: PathBuf) -> anyhow::Result<Gateway> {
    Gateway::builder(GatewayConfig {
        data_dir,
        ..GatewayConfig::default()
    })
    .admin_runtime(stravia_admin::AdminRuntime::shared())
    .build()
    .await
}

async fn new_memory_gateway(data_dir: PathBuf) -> anyhow::Result<(Gateway, DynStorage)> {
    let storage: DynStorage = Arc::new(MemoryStorage::new(Vec::new(), Vec::new(), Vec::new()));
    let gateway = Gateway::from_storage_with_admin(
        GatewayConfig {
            data_dir,
            ..GatewayConfig::default()
        },
        storage.clone(),
        Some(stravia_admin::AdminRuntime::shared()),
    )
    .await?;
    Ok((gateway, storage))
}

fn fixture(name: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .join("target/vendor-test-fixtures")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|error| {
        panic!(
            "missing management fixture {} ({error}); run `task build:vendor-fixtures`",
            path.display()
        )
    })
}

async fn install(
    gateway: &Gateway,
    artifact: &str,
    allow_data_discard: bool,
) -> anyhow::Result<stravia_core::plugin::PluginSummary> {
    let preview = gateway
        .admin()
        .preview_vendor_plugin(fixture(artifact))
        .await?;
    gateway
        .admin()
        .confirm_vendor_plugin(ConfirmPluginUpdate {
            preview_id: preview.id,
            allow_data_discard,
        })
        .await
}

fn options() -> BTreeMap<String, serde_json::Value> {
    BTreeMap::from([("workspace".into(), serde_json::json!("contract-workspace"))])
}

fn provider_input(vendor: &str, name: &str, base_url: &str) -> CreateProvider {
    CreateProvider {
        name: Some(name.into()),
        source: ProviderSourceInput::Custom {
            vendor: vendor.into(),
            channel: "default".into(),
            protocol: Some("fixture-management".into()),
            base_url: base_url.into(),
            models_source: None,
            static_models: None,
        },
        credential: ProviderCredentialInput::None,
        vendor_options: options().into_iter().collect(),
        proxy_mode: "none".to_string(),
    }
}

async fn begin_oauth(
    gateway: &Gateway,
    vendor: &str,
    provider_id: Option<String>,
    base_url: &str,
) -> anyhow::Result<stravia_core::auth::AuthSessionInitData> {
    gateway
        .admin()
        .init_oauth_session(
            AuthSessionCandidate {
                vendor_id: vendor.into(),
                channel: "default".into(),
                provider_id,
                base_url: base_url.into(),
                protocol: Some("fixture-management".into()),
                options: options(),
                credentials: BTreeMap::new(),
                proxy_mode: "none".to_string(),
            },
            OAuthSessionStartOptions {
                callback_mode: OAuthCallbackMode::Manual,
                redirect_uri: "http://127.0.0.1:18765/callback".into(),
                listener_port: None,
                fallback_reason: None,
            },
        )
        .await
}

fn completion(started: &stravia_core::auth::AuthSessionInitData) -> AuthCompletionInput {
    let state = url::Url::parse(started.auth_url.as_deref().expect("fixture auth URL"))
        .expect("parse fixture auth URL")
        .query_pairs()
        .find(|(key, _)| key == "state")
        .map(|(_, value)| value.into_owned())
        .expect("fixture OAuth state");
    AuthCompletionInput {
        input: AuthCompletionValue::CallbackUrl {
            value: format!("{}?code=fixture-code&state={state}", started.redirect_uri),
        },
    }
}

async fn create_oauth_provider(
    gateway: &Gateway,
    upstream: &mut TestUpstream,
    vendor: &str,
    name: &str,
    access_token: &str,
) -> anyhow::Result<stravia_core::db::models::Provider> {
    let started = begin_oauth(gateway, vendor, None, &upstream.base_url).await?;
    let gw = gateway.clone();
    let session_id = started.session_id.clone();
    let input = completion(&started);
    let exchange =
        tokio::spawn(async move { gw.admin().complete_oauth_session(&session_id, input).await });
    let request = upstream.next().await;
    assert_eq!(request.method, Method::POST);
    assert_eq!(request.uri.path(), "/oauth/exchange");
    assert_eq!(request.operation(), "oauth_exchange");
    assert_eq!(request.header("x-management-vendor"), Some(vendor));
    request.reply(UpstreamReply::token(access_token, "fixture-refresh-token"));
    assert!(matches!(
        exchange.await??,
        AuthSessionStatusData::Ready { .. }
    ));
    gateway
        .admin()
        .create_provider_with_oauth_session(
            &started.session_id,
            provider_input(vendor, name, &upstream.base_url),
        )
        .await
}

async fn sync_models(
    gateway: &Gateway,
    upstream: &mut TestUpstream,
    provider_id: &str,
) -> anyhow::Result<()> {
    let gw = gateway.clone();
    let task_provider_id = provider_id.to_owned();
    let sync =
        tokio::spawn(async move { gw.admin().sync_provider_models(&task_provider_id).await });
    let request = upstream.next().await;
    assert_eq!(request.uri.path(), "/models");
    assert_eq!(request.operation(), "model_discovery");
    request.reply(UpstreamReply::models());
    let summary = sync.await??;
    assert_eq!(summary.added + summary.restored, 1);
    Ok(())
}

fn spawn_connection_check(
    gateway: &Gateway,
    provider_id: &str,
    input: ProviderConnectionCheckInput,
) -> tokio::task::JoinHandle<anyhow::Result<ProviderConnectionCheckResult>> {
    let gateway = gateway.clone();
    let provider_id = provider_id.to_owned();
    tokio::spawn(async move { gateway.admin().test_provider(&provider_id, input).await })
}

async fn create_route(
    gateway: &Gateway,
    provider_id: &str,
    route_id: &str,
) -> anyhow::Result<stravia_core::db::models::RouteConfig> {
    gateway
        .admin()
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: route_id.into(),
            display_name: Some("Management Lifecycle Route".into()),
            balance: None,
            targets: vec![stravia_core::db::models::CreateTarget {
                provider_id: provider_id.into(),
                worker_id: None,
                worker_engine_id: None,
                model: MODEL_ID.into(),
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
}

async fn api_key(gateway: &Gateway, route_id: &str) -> anyhow::Result<String> {
    let project = gateway
        .admin()
        .create_project(stravia_core::db::models::CreateProject {
            name: "Management lifecycle project".into(),
            model_ids: vec![route_id.into()],
            ..Default::default()
        })
        .await?;
    Ok(gateway
        .admin()
        .create_api_key(CreateApiKey {
            key: None,
            name: "Management lifecycle key".into(),
            project_id: Some(project.id),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: false,
            spend_limit: None,
            spend_reset_policy: None,
        })
        .await?
        .token)
}

async fn invoke(router: Router, token: String, model: String) -> (StatusCode, serde_json::Value) {
    let response = router
        .oneshot(
            Request::post("/v1/responses")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(
                    serde_json::json!({
                        "model": model,
                        "input": "exercise management lifecycle"
                    })
                    .to_string(),
                ))
                .expect("proxy request"),
        )
        .await
        .expect("proxy response");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("proxy response body");
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| serde_json::json!({ "unparsed": String::from_utf8_lossy(&bytes) }));
    (status, body)
}

async fn allowance_sample_count(data_dir: &Path, provider_id: &str) -> anyhow::Result<i64> {
    let mut connection = sqlx::SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new().filename(DataPaths::new(data_dir).database()),
    )
    .await?;
    Ok(
        sqlx::query_scalar("SELECT COUNT(*) FROM provider_allowance_samples WHERE provider_id = ?")
            .bind(provider_id)
            .fetch_one(&mut connection)
            .await?,
    )
}

async fn mark_credential_invalid(gateway: &Gateway, provider_id: &str) -> anyhow::Result<()> {
    // 夹具也经过存储接口写入，保持凭据代际与当前实例的配置投影一致。
    let provider = gateway
        .storage
        .providers()
        .get(provider_id)
        .await?
        .context("missing test provider")?;
    let oauth = gateway.storage.oauth_credentials().get(provider_id).await?;
    let expected = stravia_core::db::models::ProviderCredentialVersion {
        provider_revision: provider.revision,
        oauth_status_version: oauth.map(|credential| credential.status_version),
    };
    anyhow::ensure!(
        gateway
            .storage
            .providers()
            .mark_credential_invalid(provider_id, expected)
            .await?,
        "test provider credential version changed before invalidation"
    );
    Ok(())
}

async fn set_guards(
    gateway: &Gateway,
    upstream: &mut TestUpstream,
    provider_id: &str,
    keys: &[&str],
    reply: UpstreamReply,
) -> anyhow::Result<stravia_admin::provider_allowance::ProviderAllowanceSnapshot> {
    let keys = keys.iter().map(|key| (*key).to_owned()).collect();
    let confirmed = gateway
        .admin()
        .replace_provider_allowance_guards(provider_id, keys)
        .await?
        .expect("provider guard update");
    assert!(confirmed.target.refreshing);
    let request = tokio::time::timeout(std::time::Duration::from_secs(10), upstream.next()).await?;
    assert_eq!(request.operation(), "allowance");
    request.reply(reply.clone());
    // A failed background read may finish before GET joins it. GET then starts
    // its own read, so serve the same upstream state until that one GET finishes.
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let admin = gateway.admin();
        let read = admin.get_provider_allowance(provider_id);
        tokio::pin!(read);
        loop {
            tokio::select! {
                result = &mut read => {
                    return Ok::<_, anyhow::Error>(result?
                        .expect("provider allowance after background guard refresh"));
                }
                request = upstream.next() => {
                    assert_eq!(request.operation(), "allowance");
                    request.reply(reply.clone());
                }
            }
        }
    })
    .await?
}

async fn refresh_allowance(
    gateway: &Gateway,
    upstream: &mut TestUpstream,
    provider_id: &str,
    reply: UpstreamReply,
) -> anyhow::Result<stravia_admin::provider_allowance::ProviderAllowanceSnapshot> {
    let gw = gateway.clone();
    let id = provider_id.to_owned();
    let work = tokio::spawn(async move { gw.admin().refresh_provider_allowance(&id).await });
    let request = tokio::time::timeout(std::time::Duration::from_secs(10), upstream.next()).await?;
    assert_eq!(request.operation(), "allowance");
    request.reply(reply);
    Ok(work.await??.expect("provider allowance after refresh"))
}

async fn protocol_request(
    router: Router,
    token: &str,
    path: &str,
    body: serde_json::Value,
) -> anyhow::Result<(StatusCode, HeaderMap, serde_json::Value)> {
    let request = Request::post(path).header("content-type", "application/json");
    let request = if path == "/v1/messages" {
        request
            .header("x-api-key", token)
            .header("anthropic-version", "2023-06-01")
    } else if path.starts_with("/v1beta/") {
        request.header("x-goog-api-key", token)
    } else {
        request.header("authorization", format!("Bearer {token}"))
    };
    let response = router
        .oneshot(request.body(Body::from(body.to_string()))?)
        .await?;
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024).await?;
    Ok((status, headers, serde_json::from_slice(&bytes)?))
}

async fn invoke_affinity(
    router: Router,
    token: String,
    model: String,
) -> anyhow::Result<StatusCode> {
    Ok(protocol_request(
        router,
        &token,
        "/v1/responses",
        serde_json::json!({
            "model":model, "input":"the same conversation", "prompt_cache_key":"guard-affinity"
        }),
    )
    .await?
    .0)
}

#[tokio::test]
async fn disabled_saved_provider_explicit_test_validates_and_persists_success_without_enabling()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    let mut upstream = TestUpstream::start().await;
    let provider = gateway
        .admin()
        .create_provider(CreateProvider {
            name: Some("Disabled explicit validation".into()),
            source: ProviderSourceInput::Custom {
                vendor: "openai".into(),
                channel: "default".into(),
                protocol: Some("openai".into()),
                base_url: upstream.base_url.clone(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::ApiKey {
                value: "synthetic-validation-key".into(),
            },
            vendor_options: Default::default(),
            proxy_mode: "none".to_string(),
        })
        .await?;
    let disabled = gateway
        .admin()
        .update_provider(
            &provider.id,
            UpdateProvider {
                is_enabled: Some(false),
                ..Default::default()
            },
        )
        .await?;
    assert!(!disabled.is_enabled);
    assert_eq!(disabled.last_test_success, None);

    let gw = gateway.clone();
    let provider_id = provider.id.clone();
    let check = tokio::spawn(async move {
        gw.admin()
            .test_provider(&provider_id, ProviderConnectionCheckInput::default())
            .await
    });
    let request = upstream.next().await;
    assert_eq!(request.method, Method::GET);
    assert_eq!(request.uri.path(), "/v1/models");
    assert!(
        request
            .header("authorization")
            .is_some_and(|value| value.starts_with("Bearer "))
    );
    request.reply(UpstreamReply::json(serde_json::json!({ "data": [] })));
    let result = check.await??;
    assert!(matches!(
        result,
        stravia_core::db::models::ProviderConnectionCheckResult::Passed { .. }
    ));
    let stored = gateway.admin().get_provider(&provider.id).await?;
    assert_eq!(stored.last_test_success, Some(true));
    assert!(stored.last_test_at.is_some());
    assert!(!stored.is_enabled);
    upstream.assert_no_request();
    Ok(())
}

#[tokio::test]
async fn saved_connection_check_reports_upstream_status_and_parse_failures() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    let mut upstream = TestUpstream::start().await;
    let provider = gateway
        .admin()
        .create_provider(CreateProvider {
            name: Some("Saved check failures".into()),
            source: ProviderSourceInput::Custom {
                vendor: "openai".into(),
                channel: "default".into(),
                protocol: Some("openai".into()),
                base_url: upstream.base_url.clone(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::ApiKey {
                value: "synthetic-check-key".into(),
            },
            vendor_options: Default::default(),
            proxy_mode: "none".to_string(),
        })
        .await?;

    let check = spawn_connection_check(&gateway, &provider.id, Default::default());
    let request = upstream.next().await;
    assert_eq!(request.uri.path(), "/v1/models");
    request.reply(UpstreamReply {
        status: StatusCode::UNAUTHORIZED,
        body: serde_json::to_vec(&serde_json::json!({"error": "upstream-secret"}))?,
    });
    let result = check.await??;
    let serialized = serde_json::to_string(&result)?;
    assert!(!serialized.contains("upstream-secret"));
    match result {
        ProviderConnectionCheckResult::Failed {
            stage: ConnectionCheckStage::Upstream,
            code,
            upstream_status,
            ..
        } => {
            assert_eq!(code, "authentication_failed");
            assert_eq!(upstream_status, Some(401));
        }
        other => panic!("expected upstream failure, got {other:?}"),
    }
    assert_eq!(
        gateway
            .admin()
            .get_provider(&provider.id)
            .await?
            .last_test_success,
        Some(false)
    );
    assert!(
        gateway
            .admin()
            .get_provider(&provider.id)
            .await?
            .credential_invalid()
    );

    let check = spawn_connection_check(&gateway, &provider.id, Default::default());
    let request = upstream.next().await;
    assert_eq!(request.uri.path(), "/v1/models");
    request.reply(UpstreamReply {
        status: StatusCode::OK,
        body: b"<html>upstream-secret</html>".to_vec(),
    });
    let result = check.await??;
    let serialized = serde_json::to_string(&result)?;
    assert!(!serialized.contains("upstream-secret"));
    match result {
        ProviderConnectionCheckResult::Failed {
            stage: ConnectionCheckStage::Response,
            code,
            ..
        } => assert_eq!(code, "invalid_response"),
        other => panic!("expected response failure, got {other:?}"),
    }
    assert_eq!(
        gateway
            .admin()
            .get_provider(&provider.id)
            .await?
            .last_test_success,
        Some(false)
    );

    let check = spawn_connection_check(&gateway, &provider.id, Default::default());
    let request = upstream.next().await;
    assert_eq!(request.uri.path(), "/v1/models");
    request.reply(UpstreamReply {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        body: serde_json::to_vec(&serde_json::json!({"error": "auth-secret"}))?,
    });
    let result = check.await??;
    let serialized = serde_json::to_string(&result)?;
    assert!(!serialized.contains("auth-secret"));
    match result {
        ProviderConnectionCheckResult::Failed {
            stage: ConnectionCheckStage::Upstream,
            code,
            upstream_status,
            ..
        } => {
            assert_eq!(code, "upstream_error");
            assert_eq!(upstream_status, Some(500));
        }
        other => panic!("expected upstream failure, got {other:?}"),
    }
    let stored = gateway.admin().get_provider(&provider.id).await?;
    assert!(stored.credential_invalid());
    upstream.assert_no_request();
    Ok(())
}

#[tokio::test]
async fn draft_connection_check_uses_draft_base_url_and_keeps_saved_provider() -> anyhow::Result<()>
{
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    let mut saved_upstream = TestUpstream::start().await;
    let mut draft_upstream = TestUpstream::start().await;
    let provider = gateway
        .admin()
        .create_provider(CreateProvider {
            name: Some("Saved draft base".into()),
            source: ProviderSourceInput::Custom {
                vendor: "openai".into(),
                channel: "default".into(),
                protocol: Some("openai".into()),
                base_url: saved_upstream.base_url.clone(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::ApiKey {
                value: "saved-secret".into(),
            },
            vendor_options: Default::default(),
            proxy_mode: "none".to_string(),
        })
        .await?;
    let input = ProviderConnectionCheckInput {
        configuration: Some(ProviderConfigurationPreviewInput {
            provider_id: Some(provider.id.clone()),
            vendor_id: "openai".into(),
            channel: "default".into(),
            protocol: Some("openai".into()),
            base_url: draft_upstream.base_url.clone(),
            options: BTreeMap::new(),
            credentials: BTreeMap::new(),
        }),
        proxy_mode: Some("none".to_string()),
        authorization_id: None,
    };
    let check = spawn_connection_check(&gateway, &provider.id, input);
    let request = draft_upstream.next().await;
    assert_eq!(request.uri.path(), "/v1/models");
    assert!(
        request
            .header("authorization")
            .is_some_and(|value| value.contains("saved-secret")),
        "draft check must merge the saved secret"
    );
    request.reply(UpstreamReply::json(serde_json::json!({ "data": [] })));
    let result = check.await??;
    assert!(matches!(
        result,
        ProviderConnectionCheckResult::Passed { .. }
    ));
    saved_upstream.assert_no_request();
    let stored = gateway.admin().get_provider(&provider.id).await?;
    assert_eq!(stored.base_url, saved_upstream.base_url);
    assert_eq!(stored.last_test_success, None);
    assert_eq!(stored.last_test_at, None);
    Ok(())
}

#[tokio::test]
async fn draft_connection_check_uses_saved_or_staged_oauth_without_binding_or_saving()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let (gateway, storage) = new_memory_gateway(directory.path().to_owned()).await?;
    install(&gateway, "management-v2.wasm", false).await?;
    let mut saved_upstream = TestUpstream::start().await;
    let mut draft_upstream = TestUpstream::start().await;
    let provider = create_oauth_provider(
        &gateway,
        &mut saved_upstream,
        MANAGEMENT_VENDOR,
        "Draft staged OAuth",
        "saved-token",
    )
    .await?;
    let mut input = ProviderConnectionCheckInput {
        configuration: Some(ProviderConfigurationPreviewInput {
            provider_id: Some(provider.id.clone()),
            vendor_id: MANAGEMENT_VENDOR.into(),
            channel: "default".into(),
            protocol: Some("fixture-management".into()),
            base_url: draft_upstream.base_url.clone(),
            options: options(),
            credentials: BTreeMap::new(),
        }),
        proxy_mode: Some("none".to_string()),
        authorization_id: None,
    };
    let check = spawn_connection_check(&gateway, &provider.id, input.clone());
    let request = draft_upstream.next().await;
    assert_eq!(request.uri.path(), "/check");
    assert_eq!(request.header("authorization"), Some("Bearer saved-token"));
    request.reply(UpstreamReply::json(serde_json::json!({"accepted": true})));
    assert!(matches!(
        check.await??,
        ProviderConnectionCheckResult::Passed { .. }
    ));
    let started = begin_oauth(
        &gateway,
        MANAGEMENT_VENDOR,
        Some(provider.id.clone()),
        &draft_upstream.base_url,
    )
    .await?;
    let gw = gateway.clone();
    let session_id = started.session_id.clone();
    let completion_input = completion(&started);
    let exchange = tokio::spawn(async move {
        gw.admin()
            .complete_oauth_session(&session_id, completion_input)
            .await
    });
    let request = draft_upstream.next().await;
    assert_eq!(request.uri.path(), "/oauth/exchange");
    let staged_token = "draft-token";
    request.reply(UpstreamReply::token(staged_token, "draft-refresh-token"));
    assert!(matches!(
        exchange.await??,
        AuthSessionStatusData::Ready { .. }
    ));

    input.authorization_id = Some(started.session_id.clone());
    let check = spawn_connection_check(&gateway, &provider.id, input);
    let request = draft_upstream.next().await;
    assert_eq!(request.method, Method::POST);
    assert_eq!(request.uri.path(), "/check");
    assert_eq!(request.operation(), "connection_check");
    assert_eq!(
        request.header("authorization"),
        Some(format!("Bearer {staged_token}").as_str())
    );
    assert_eq!(request.header("x-workspace"), Some("contract-workspace"));
    request.reply(UpstreamReply::json(serde_json::json!({"accepted": true})));
    let result = check.await??;
    assert!(matches!(
        result,
        ProviderConnectionCheckResult::Passed {
            verified: ConnectionCheckVerification::EndpointAndCredentials,
            ..
        }
    ));
    saved_upstream.assert_no_request();
    let stored = gateway.admin().get_provider(&provider.id).await?;
    assert_eq!(stored.last_test_success, None);
    assert_eq!(stored.base_url, saved_upstream.base_url);
    let saved_oauth = storage
        .oauth_credentials()
        .get(&provider.id)
        .await?
        .expect("saved oauth credential");
    assert_eq!(saved_oauth.access_token, "saved-token");
    assert!(matches!(
        gateway
            .admin()
            .get_oauth_session_status(&started.session_id)
            .await?,
        AuthSessionStatusData::Ready { .. }
    ));
    Ok(())
}

#[tokio::test]
async fn verified_saved_connection_check_clears_invalid_credentials() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let (gateway, storage) = new_memory_gateway(directory.path().to_owned()).await?;
    install(&gateway, "management-v2.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let provider = create_oauth_provider(
        &gateway,
        &mut upstream,
        MANAGEMENT_VENDOR,
        "Verified saved check",
        "verified-token",
    )
    .await?;
    let oauth = storage
        .oauth_credentials()
        .get(&provider.id)
        .await?
        .expect("saved oauth credential");
    storage
        .oauth_credentials()
        .upsert(
            &provider.id,
            stravia_core::db::models::UpsertOAuthCredential {
                driver_key: oauth.driver_key,
                scheme: oauth.scheme,
                access_token: oauth.access_token,
                refresh_token: oauth.refresh_token,
                expires_at: Some("2020-01-01T00:00:00Z".into()),
                resource_url: oauth.resource_url,
                subject_id: oauth.subject_id,
                scopes: Some(oauth.scopes),
                meta: Some(oauth.meta),
            },
        )
        .await?;
    let oauth = storage
        .oauth_credentials()
        .get(&provider.id)
        .await?
        .expect("expired credential");
    assert!(
        storage
            .providers()
            .mark_credential_invalid(
                &provider.id,
                ProviderCredentialVersion {
                    provider_revision: provider.revision,
                    oauth_status_version: Some(oauth.status_version),
                },
            )
            .await?
    );
    // 底层存储写入仅用于准备失效证据；展示字段更新经过正式的缓存失效路径。
    let invalid = gateway
        .admin()
        .update_provider(
            &provider.id,
            UpdateProvider {
                name: Some("Verified saved check (invalid)".into()),
                ..Default::default()
            },
        )
        .await?;
    assert!(invalid.credential_invalid());
    // Invalid connections skip proactive refresh. Only verification of the saved
    // credential itself may clear this marker during the check.
    let mut check = spawn_connection_check(&gateway, &provider.id, Default::default());
    let request = tokio::select! {
        request = upstream.next() => request,
        result = &mut check => panic!("check ended before probing saved credentials: {result:?}"),
    };
    assert_eq!(request.uri.path(), "/check");
    assert_eq!(request.operation(), "connection_check");
    assert_eq!(
        request.header("authorization"),
        Some("Bearer verified-token")
    );
    request.reply(UpstreamReply::json(serde_json::json!({"accepted": true})));
    let result = check.await??;
    assert!(
        matches!(
            result,
            ProviderConnectionCheckResult::Passed {
                verified: ConnectionCheckVerification::EndpointAndCredentials,
                ..
            }
        ),
        "{result:?}"
    );
    let stored = gateway.admin().get_provider(&provider.id).await?;
    assert!(!stored.credential_invalid());
    assert!(stored.credential_invalid_at.is_none());
    assert_eq!(stored.last_test_success, Some(true));
    Ok(())
}

#[tokio::test]
async fn static_connection_check_cannot_pass_or_clear_invalid() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let (gateway, storage) = new_memory_gateway(directory.path().to_owned()).await?;
    install(&gateway, "management-v2.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let provider = create_oauth_provider(
        &gateway,
        &mut upstream,
        MANAGEMENT_VENDOR,
        "Static fake success",
        "fixture-static-check",
    )
    .await?;
    let oauth = storage
        .oauth_credentials()
        .get(&provider.id)
        .await?
        .expect("saved oauth credential");
    assert!(
        storage
            .providers()
            .mark_credential_invalid(
                &provider.id,
                ProviderCredentialVersion {
                    provider_revision: provider.revision,
                    oauth_status_version: Some(oauth.status_version),
                },
            )
            .await?
    );
    let invalid = gateway
        .admin()
        .update_provider(
            &provider.id,
            UpdateProvider {
                name: Some("Static fake success (invalid)".into()),
                ..Default::default()
            },
        )
        .await?;
    assert!(invalid.credential_invalid());
    let check = spawn_connection_check(&gateway, &provider.id, Default::default());
    let result = check.await??;
    match result {
        ProviderConnectionCheckResult::Failed {
            stage: ConnectionCheckStage::Response,
            ..
        } => {}
        other => panic!("static fake success must fail in the response stage, got {other:?}"),
    }
    let stored = gateway.admin().get_provider(&provider.id).await?;
    assert!(stored.credential_invalid());
    assert_ne!(stored.last_test_success, Some(true));
    upstream.assert_no_request();
    Ok(())
}

#[tokio::test]
async fn allowance_guards_hold_failed_and_missing_evidence_and_recover_only_on_fresh_evidence()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "management-v2.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let provider = create_oauth_provider(
        &gateway,
        &mut upstream,
        MANAGEMENT_VENDOR,
        "Guard evidence",
        "guard-token",
    )
    .await?;
    let healthy = set_guards(
        &gateway,
        &mut upstream,
        &provider.id,
        &["requests"],
        UpstreamReply::json(serde_json::json!({"remaining":"80","second_remaining":"0"})),
    )
    .await?;
    assert!(
        healthy.suspension.is_none(),
        "unguarded exhausted credits cannot suspend requests"
    );
    assert!(
        healthy
            .allowances
            .iter()
            .find(|item| item.key == "requests")
            .unwrap()
            .guarded
    );
    assert!(
        !healthy
            .allowances
            .iter()
            .find(|item| item.key == "credits")
            .unwrap()
            .guarded
    );
    let missing = refresh_allowance(
        &gateway,
        &mut upstream,
        &provider.id,
        UpstreamReply::json(serde_json::json!({"second_remaining":"0"})),
    )
    .await?;
    assert!(missing.suspension.is_none());
    assert_eq!(missing.missing_guarded_keys, vec!["requests"]);
    let suspended = set_guards(
        &gateway,
        &mut upstream,
        &provider.id,
        &["requests", "credits"],
        UpstreamReply::json(serde_json::json!({"remaining":"0","second_remaining":"0"})),
    )
    .await?;
    let evidence = suspended.suspension.expect("both guarded items depleted");
    assert_eq!(evidence.triggered_keys.len(), 2);
    let failed = refresh_allowance(
        &gateway,
        &mut upstream,
        &provider.id,
        UpstreamReply {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            body: b"unavailable".to_vec(),
        },
    )
    .await?;
    assert_eq!(failed.suspension.as_ref(), Some(&evidence));
    let missing = refresh_allowance(
        &gateway,
        &mut upstream,
        &provider.id,
        UpstreamReply::json(serde_json::json!({"remaining":"90"})),
    )
    .await?;
    assert_eq!(missing.suspension.as_ref(), Some(&evidence));
    assert_eq!(missing.missing_guarded_keys, vec!["credits"]);
    let narrowed = set_guards(
        &gateway,
        &mut upstream,
        &provider.id,
        &["credits"],
        UpstreamReply {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            body: b"unavailable".to_vec(),
        },
    )
    .await?;
    assert_eq!(narrowed.suspension.unwrap().triggered_keys, vec!["credits"]);
    let recovered = refresh_allowance(
        &gateway,
        &mut upstream,
        &provider.id,
        UpstreamReply::json(serde_json::json!({"remaining":"90","second_remaining":"10"})),
    )
    .await?;
    assert_eq!(
        recovered.status,
        stravia_admin::provider_allowance::ProviderAllowanceStatus::Fresh
    );
    assert!(recovered.suspension.is_none());
    set_guards(
        &gateway,
        &mut upstream,
        &provider.id,
        &["requests"],
        UpstreamReply::allowance("0"),
    )
    .await?;
    let unguarded = set_guards(
        &gateway,
        &mut upstream,
        &provider.id,
        &[],
        UpstreamReply {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            body: b"unavailable".to_vec(),
        },
    )
    .await?;
    assert!(
        unguarded.suspension.is_none(),
        "removing the last trigger restores routing even if the forced read fails"
    );
    Ok(())
}

#[tokio::test]
async fn suspended_allowance_returns_native_quota_errors_without_dispatch_or_retry_after()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "management-v2.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let provider = create_oauth_provider(
        &gateway,
        &mut upstream,
        MANAGEMENT_VENDOR,
        "Protocol guard",
        "guard-token",
    )
    .await?;
    sync_models(&gateway, &mut upstream, &provider.id).await?;
    let route = create_route(&gateway, &provider.id, "guard-protocols").await?;
    let token = api_key(&gateway, &route.id).await?;
    let router = create_router(gateway.clone());
    set_guards(
        &gateway,
        &mut upstream,
        &provider.id,
        &["requests"],
        UpstreamReply::allowance("0"),
    )
    .await?;
    let cases = [
        (
            "/v1/chat/completions".to_owned(),
            serde_json::json!({"model":route.model_id,"messages":[{"role":"user","content":"hello"}]}),
            "insufficient_quota",
        ),
        (
            "/v1/responses".to_owned(),
            serde_json::json!({"model":route.model_id,"input":"hello"}),
            "insufficient_quota",
        ),
        (
            "/v1/messages".to_owned(),
            serde_json::json!({"model":route.model_id,"max_tokens":32,"messages":[{"role":"user","content":"hello"}]}),
            "rate_limit_error",
        ),
        (
            format!("/v1beta/models/{}:generateContent", route.model_id),
            serde_json::json!({"contents":[{"role":"user","parts":[{"text":"hello"}]}]}),
            "RESOURCE_EXHAUSTED",
        ),
    ];
    for (path, body, error_type) in cases {
        for stream in [false, true] {
            let mut body = body.clone();
            if !path.contains("generateContent") {
                body["stream"] = serde_json::json!(stream);
            }
            let request_path = if stream && path.contains(":generateContent") {
                path.replace(":generateContent", ":streamGenerateContent")
            } else {
                path.clone()
            };
            let (status, headers, error) =
                protocol_request(router.clone(), &token, &request_path, body).await?;
            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{path}: {error}");
            assert!(!headers.contains_key("retry-after"), "{path}");
            assert!(error.to_string().contains(error_type), "{path}: {error}");
            if !path.contains("generateContent") && path != "/v1/messages" {
                assert_eq!(error["error"]["code"], "allowance_suspended");
            }
            upstream.assert_no_request();
        }
    }
    let saved = gateway
        .admin()
        .update_model(
            &route.model_id,
            stravia_core::db::models::UpdateRoute {
                display_name: Some(Some("Still editable".into())),
                ..Default::default()
            },
        )
        .await?;
    assert!(saved.targets[0].enabled);
    assert!(matches!(
        gateway
            .admin()
            .get_model_target_statuses(&route.model_id)
            .await?[0],
        stravia_admin::RouteTargetStatus::Provider {
            allowance_suspended: true,
            ..
        }
    ));
    gateway.admin().observation_flush().await?;
    let failed = gateway.admin().client_errors(Default::default()).await?;
    assert!(
        failed
            .items
            .iter()
            .any(|item| { item.error.code.as_deref() == Some("allowance_suspended") }),
        "quota rejection must be visible in failed requests"
    );
    Ok(())
}

#[tokio::test]
async fn suspended_provider_fails_over_without_upstream_attempt_and_returns_after_recovery()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "management-v2.wasm", false).await?;
    let mut primary = TestUpstream::start().await;
    let mut fallback = TestUpstream::start().await;
    let first = create_oauth_provider(
        &gateway,
        &mut primary,
        MANAGEMENT_VENDOR,
        "Primary",
        "primary-token",
    )
    .await?;
    let second = create_oauth_provider(
        &gateway,
        &mut fallback,
        MANAGEMENT_VENDOR,
        "Fallback",
        "fallback-token",
    )
    .await?;
    sync_models(&gateway, &mut primary, &first.id).await?;
    sync_models(&gateway, &mut fallback, &second.id).await?;
    let route = gateway
        .admin()
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "guard-failover".into(),
            display_name: None,
            balance: None,
            targets: [(&first.id, 1), (&second.id, 0)]
                .into_iter()
                .map(|(id, priority)| stravia_core::db::models::CreateTarget {
                    provider_id: id.clone(),
                    worker_id: None,
                    worker_engine_id: None,
                    model: MODEL_ID.into(),
                    enabled: true,
                    priority: Some(priority),
                    first_token_timeout_ms: None,
                    target_retry_budget: None,
                    target_cooldown_ms: None,
                    max_queue_wait_ms: None,
                    config_mode: None,
                    thinking_level_map: Vec::new(),
                })
                .collect(),
            default_thinking_level: None,
            billing: None,
        })
        .await?;
    let token = api_key(&gateway, &route.id).await?;
    let router = create_router(gateway.clone());
    let seed = tokio::spawn(invoke_affinity(
        router.clone(),
        token.clone(),
        route.model_id.clone().into(),
    ));
    let request = tokio::time::timeout(std::time::Duration::from_secs(10), primary.next()).await?;
    assert_eq!(request.operation(), "infer");
    request.reply(UpstreamReply::inference("seed-primary-affinity"));
    assert_eq!(seed.await??, StatusCode::OK);
    set_guards(
        &gateway,
        &mut primary,
        &first.id,
        &["requests"],
        UpstreamReply::allowance("0"),
    )
    .await?;
    let work = tokio::spawn(invoke_affinity(
        router.clone(),
        token.clone(),
        route.model_id.clone().into(),
    ));
    let request = tokio::time::timeout(std::time::Duration::from_secs(10), fallback.next()).await?;
    assert_eq!(request.operation(), "infer");
    primary.assert_no_request();
    request.reply(UpstreamReply::inference("fallback-answer"));
    assert_eq!(work.await??, StatusCode::OK);
    let targets = |primary_enabled| {
        [&first.id, &second.id]
            .into_iter()
            .enumerate()
            .map(|(index, id)| stravia_core::db::models::CreateTarget {
                provider_id: id.clone(),
                worker_id: None,
                worker_engine_id: None,
                model: MODEL_ID.into(),
                enabled: index != 0 || primary_enabled,
                priority: Some(1 - index as i32),
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
                max_queue_wait_ms: None,
                config_mode: None,
                thinking_level_map: Vec::new(),
            })
            .collect()
    };
    gateway
        .admin()
        .update_model(
            &route.model_id,
            stravia_core::db::models::UpdateRoute {
                targets: Some(targets(false)),
                ..Default::default()
            },
        )
        .await?;
    refresh_allowance(
        &gateway,
        &mut primary,
        &first.id,
        UpstreamReply::allowance("100"),
    )
    .await?;
    assert!(
        !gateway
            .admin()
            .get_model(&route.model_id)
            .await?
            .targets
            .iter()
            .find(|target| target.provider_id().is_some_and(|id| *id == first.id))
            .unwrap()
            .enabled
    );
    let disabled = tokio::spawn(invoke(
        router.clone(),
        token.clone(),
        route.model_id.clone().into(),
    ));
    let request = tokio::time::timeout(std::time::Duration::from_secs(10), fallback.next()).await?;
    primary.assert_no_request();
    request.reply(UpstreamReply::inference("manual-disable-preserved"));
    assert_eq!(disabled.await?.0, StatusCode::OK);
    gateway
        .admin()
        .update_model(
            &route.model_id,
            stravia_core::db::models::UpdateRoute {
                targets: Some(targets(true)),
                ..Default::default()
            },
        )
        .await?;
    let work = tokio::spawn(invoke(router, token, route.model_id.into()));
    let request = tokio::time::timeout(std::time::Duration::from_secs(10), primary.next()).await?;
    assert_eq!(request.operation(), "infer");
    fallback.assert_no_request();
    request.reply(UpstreamReply::inference("primary-returned"));
    assert_eq!(work.await?.0, StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn suspended_allowance_survives_restart_and_startup_read_confirms_recovery()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "management-v2.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let provider = create_oauth_provider(
        &gateway,
        &mut upstream,
        MANAGEMENT_VENDOR,
        "Persisted guard",
        "guard-token",
    )
    .await?;
    sync_models(&gateway, &mut upstream, &provider.id).await?;
    let route = create_route(&gateway, &provider.id, "guard-restart").await?;
    let token = api_key(&gateway, &route.id).await?;
    let snapshot = set_guards(
        &gateway,
        &mut upstream,
        &provider.id,
        &["requests"],
        UpstreamReply::allowance("0"),
    )
    .await?;
    let suspension = snapshot.suspension.unwrap();
    gateway.shutdown().await;
    drop(gateway);
    let path = directory.path().to_owned();
    let startup = tokio::spawn(async move { new_gateway(path).await });
    let mut discovery_replied = false;
    let mut allowance_replied = false;
    while !discovery_replied || !allowance_replied {
        let request = tokio::time::timeout(std::time::Duration::from_secs(10), upstream.next())
            .await
            .with_context(|| {
                format!(
                    "waiting for startup requests: discovery_replied={discovery_replied}, allowance_replied={allowance_replied}"
                )
            })?;
        match request.operation() {
            "model_discovery" => {
                assert!(!discovery_replied);
                discovery_replied = true;
                request.reply(UpstreamReply::models());
            }
            "allowance" => {
                assert!(!allowance_replied);
                allowance_replied = true;
                request.reply(UpstreamReply {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    body: b"unavailable".to_vec(),
                });
            }
            operation => panic!("unexpected startup operation: {operation}"),
        }
    }
    let gateway = startup.await??;
    let router = create_router(gateway.clone());
    let rejection = tokio::spawn(invoke(
        router.clone(),
        token.clone(),
        route.model_id.clone().into(),
    ))
    .await?;
    assert_eq!(rejection.0, StatusCode::TOO_MANY_REQUESTS);
    let admin = gateway.admin();
    let read = admin.get_provider_allowance(&provider.id);
    tokio::pin!(read);
    let snapshot = tokio::select! {
        result = &mut read => result?.unwrap(),
        request = upstream.next() => {
            assert_eq!(request.operation(), "allowance");
            request.reply(UpstreamReply {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                body: b"unavailable".to_vec(),
            });
            read.await?.unwrap()
        }
    };
    assert_eq!(
        snapshot.status,
        stravia_admin::provider_allowance::ProviderAllowanceStatus::Error,
    );
    assert!(snapshot.missing_guarded_keys.is_empty());
    assert_eq!(
        snapshot.suspension.unwrap().suspended_at,
        suspension.suspended_at
    );
    refresh_allowance(
        &gateway,
        &mut upstream,
        &provider.id,
        UpstreamReply::allowance("50"),
    )
    .await?;
    let mut work = tokio::spawn(invoke(router, token, route.model_id.into()));
    let request = tokio::select! {
        request = tokio::time::timeout(std::time::Duration::from_secs(10), upstream.next()) => {
            request.context("waiting for recovered inference after startup and allowance recovery")?
        },
        result = &mut work => panic!("restarted recovered inference ended before reaching the upstream: {result:?}"),
    };
    assert_eq!(request.operation(), "infer");
    request.reply(UpstreamReply::inference("restarted-and-recovered"));
    assert_eq!(work.await?.0, StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn allowance_reset_reads_once_at_deadline_without_optimistically_resuming()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "management-v2.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let provider = create_oauth_provider(
        &gateway,
        &mut upstream,
        MANAGEMENT_VENDOR,
        "Reset guard",
        "guard-token",
    )
    .await?;
    let reset = chrono::Utc::now().timestamp_millis() + 1500;
    let initial = set_guards(
        &gateway,
        &mut upstream,
        &provider.id,
        &["requests"],
        UpstreamReply::json(serde_json::json!({"remaining":"0", "resets_at":reset})),
    )
    .await?;
    // Await the upstream event itself, rather than sleeping and assuming the timer fired.
    let request = tokio::time::timeout(std::time::Duration::from_secs(10), upstream.next()).await?;
    assert_eq!(request.operation(), "allowance");
    let observed_at = chrono::Utc::now().timestamp_millis();
    assert!(
        observed_at >= reset,
        "reset={reset}, observed_at={observed_at}"
    );
    let held = gateway
        .admin()
        .get_provider_allowance_suspension(&provider.id)
        .await?;
    assert!(held.is_some(), "the deadline is not recovery evidence");
    // A normal GET now joins the timer's registered refresh instead of
    // returning the still-fresh cache while that upstream response is held.
    let gw = gateway.clone();
    let id = provider.id.clone();
    let mut read = tokio::spawn(async move { gw.admin().get_provider_allowance(&id).await });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), &mut read)
            .await
            .is_err()
    );
    request.reply(UpstreamReply::json(
        serde_json::json!({"remaining":"0", "resets_at":reset}),
    ));
    let confirmed = tokio::time::timeout(std::time::Duration::from_secs(10), read)
        .await???
        .expect("reset allowance evidence");
    assert_ne!(confirmed.fetched_at, initial.fetched_at);
    assert!(confirmed.suspension.is_some());
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(250), upstream.next())
            .await
            .is_err(),
        "an exhausted result with the same elapsed reset must not schedule repeated reads"
    );
    refresh_allowance(
        &gateway,
        &mut upstream,
        &provider.id,
        UpstreamReply::allowance("50"),
    )
    .await?;
    upstream.assert_no_request();
    Ok(())
}

#[tokio::test]
async fn allowance_suspension_does_not_interrupt_an_already_dispatched_stream() -> anyhow::Result<()>
{
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "management-v2.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let provider = create_oauth_provider(
        &gateway,
        &mut upstream,
        MANAGEMENT_VENDOR,
        "Active stream",
        "guard-token",
    )
    .await?;
    sync_models(&gateway, &mut upstream, &provider.id).await?;
    let route = create_route(&gateway, &provider.id, "guard-stream").await?;
    let token = api_key(&gateway, &route.id).await?;
    let router = create_router(gateway.clone());
    let stream_router = router.clone();
    let stream_token = token.clone();
    let model = route.model_id.clone();
    let work = tokio::spawn(async move {
        let response = stream_router
            .oneshot(
                Request::post("/v1/responses")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {stream_token}"))
                    .body(Body::from(
                        serde_json::json!({"model":model,"input":"hello","stream":true})
                            .to_string(),
                    ))?,
            )
            .await?;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024).await?;
        Ok::<_, anyhow::Error>((status, String::from_utf8(bytes.to_vec())?))
    });
    let active = tokio::time::timeout(std::time::Duration::from_secs(10), upstream.next()).await?;
    assert_eq!(active.operation(), "infer");
    set_guards(
        &gateway,
        &mut upstream,
        &provider.id,
        &["requests"],
        UpstreamReply::allowance("0"),
    )
    .await?;
    let rejected = tokio::spawn(invoke(router, token, route.model_id.into())).await?;
    assert_eq!(rejected.0, StatusCode::TOO_MANY_REQUESTS);
    upstream.assert_no_request();
    active.reply(UpstreamReply::inference("stream-survived-suspension"));
    let (status, body) = work.await??;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("stream-survived-suspension"), "{body}");
    assert!(body.contains("response.completed"), "{body}");
    Ok(())
}

async fn model_discovery_body(router: Router, token: &str) -> anyhow::Result<serde_json::Value> {
    let response = router
        .oneshot(
            Request::get("/v1/models")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    Ok(serde_json::from_slice(
        &to_bytes(response.into_body(), 4 * 1024 * 1024).await?,
    )?)
}

#[tokio::test]
async fn allowance_guards_preserve_enabled_intent_models_and_credential_invalid_evidence()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "management-v2.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let provider = create_oauth_provider(
        &gateway,
        &mut upstream,
        MANAGEMENT_VENDOR,
        "Independent states",
        "guard-token",
    )
    .await?;
    sync_models(&gateway, &mut upstream, &provider.id).await?;
    let route = create_route(&gateway, &provider.id, "guard-independent").await?;
    let token = api_key(&gateway, &route.id).await?;
    let router = create_router(gateway.clone());
    let models = model_discovery_body(router.clone(), &token).await?;
    set_guards(
        &gateway,
        &mut upstream,
        &provider.id,
        &["requests"],
        UpstreamReply::allowance("0"),
    )
    .await?;
    assert_eq!(model_discovery_body(router.clone(), &token).await?, models);
    let disabled = gateway
        .admin()
        .update_provider(
            &provider.id,
            UpdateProvider {
                is_enabled: Some(false),
                ..Default::default()
            },
        )
        .await?;
    assert!(!disabled.is_enabled);
    let disabled_save = gateway
        .admin()
        .replace_provider_allowance_guards(&provider.id, vec!["requests".into()])
        .await?
        .unwrap();
    assert_eq!(disabled_save.keys, vec!["requests"]);
    assert!(!disabled_save.target.refreshing);
    assert!(disabled_save.target.suspension.is_some());
    assert!(
        gateway
            .admin()
            .get_provider_allowance(&provider.id)
            .await?
            .unwrap()
            .suspension
            .is_some()
    );
    upstream.assert_no_request();
    let gw = gateway.clone();
    let id = provider.id.clone();
    let enable = tokio::spawn(async move {
        gw.admin()
            .update_provider(
                &id,
                UpdateProvider {
                    is_enabled: Some(true),
                    ..Default::default()
                },
            )
            .await
    });
    let request = tokio::time::timeout(std::time::Duration::from_secs(10), upstream.next()).await?;
    assert_eq!(request.operation(), "allowance");
    request.reply(UpstreamReply::allowance("0"));
    assert!(enable.await??.is_enabled);
    mark_credential_invalid(&gateway, &provider.id).await?;
    let held = gateway
        .admin()
        .replace_provider_allowance_guards(&provider.id, vec!["requests".into()])
        .await?
        .unwrap();
    assert_eq!(held.keys, vec!["requests"]);
    assert!(!held.target.refreshing);
    assert!(held.target.suspension.is_some());
    let statuses = gateway
        .admin()
        .get_model_target_statuses(&route.model_id)
        .await?;
    assert!(matches!(
        statuses[0],
        stravia_admin::RouteTargetStatus::Provider {
            credential_invalid: true,
            allowance_suspended: true,
            ..
        }
    ));
    let mixed = tokio::spawn(invoke(
        router.clone(),
        token.clone(),
        route.model_id.clone().into(),
    ))
    .await?;
    assert_eq!(mixed.0, StatusCode::SERVICE_UNAVAILABLE, "{}", mixed.1);
    assert_eq!(mixed.1["error"]["code"], "provider_unavailable");
    upstream.assert_no_request();
    let cleared = gateway
        .admin()
        .replace_provider_allowance_guards(&provider.id, Vec::new())
        .await?
        .unwrap();
    assert!(cleared.target.suspension.is_none());
    assert!(matches!(
        gateway
            .admin()
            .get_model_target_statuses(&route.model_id)
            .await?[0],
        stravia_admin::RouteTargetStatus::Provider {
            credential_invalid: true,
            ..
        }
    ));
    assert!(gateway.admin().get_model(&route.model_id).await?.targets[0].enabled);
    upstream.assert_no_request();
    Ok(())
}

#[tokio::test]
async fn provider_connection_change_forces_allowance_read_without_early_recovery()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "management-v2.wasm", false).await?;
    let mut original = TestUpstream::start().await;
    let mut replacement = TestUpstream::start().await;
    let provider = create_oauth_provider(
        &gateway,
        &mut original,
        MANAGEMENT_VENDOR,
        "Changed account",
        "guard-token",
    )
    .await?;
    sync_models(&gateway, &mut original, &provider.id).await?;
    let route = create_route(&gateway, &provider.id, "guard-config").await?;
    let token = api_key(&gateway, &route.id).await?;
    let router = create_router(gateway.clone());
    set_guards(
        &gateway,
        &mut original,
        &provider.id,
        &["requests"],
        UpstreamReply::allowance("0"),
    )
    .await?;
    let gw = gateway.clone();
    let id = provider.id.clone();
    let base_url = replacement.base_url.clone();
    let update = tokio::spawn(async move {
        gw.admin()
            .update_provider(
                &id,
                UpdateProvider {
                    base_url: Some(base_url),
                    ..Default::default()
                },
            )
            .await
    });
    let request =
        tokio::time::timeout(std::time::Duration::from_secs(10), replacement.next()).await?;
    assert_eq!(request.operation(), "allowance");
    let rejection = tokio::spawn(invoke(router, token, route.model_id.into())).await?;
    assert_eq!(rejection.0, StatusCode::TOO_MANY_REQUESTS);
    original.assert_no_request();
    replacement.assert_no_request();
    request.reply(UpstreamReply::allowance("100"));
    update.await??;
    let snapshot = gateway
        .admin()
        .get_provider_allowance(&provider.id)
        .await?
        .unwrap();
    assert!(snapshot.suspension.is_none());
    Ok(())
}

#[tokio::test]
async fn allowance_guard_save_returns_before_upstream_and_get_joins_registered_refresh()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "management-v2.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let provider = create_oauth_provider(
        &gateway,
        &mut upstream,
        MANAGEMENT_VENDOR,
        "Background guard save",
        "guard-token",
    )
    .await?;
    let saved = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        gateway.admin().replace_provider_allowance_guards(
            &provider.id,
            vec!["requests".into(), "requests".into()],
        ),
    )
    .await??
    .expect("guard confirmation without upstream response");
    assert_eq!(saved.keys, vec!["requests"]);
    assert!(saved.target.snapshot.is_none());
    assert!(saved.target.refreshing);
    let request = tokio::time::timeout(std::time::Duration::from_secs(10), upstream.next()).await?;
    assert_eq!(request.operation(), "allowance");
    let gw = gateway.clone();
    let id = provider.id.clone();
    let mut read = tokio::spawn(async move { gw.admin().get_provider_allowance(&id).await });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), &mut read)
            .await
            .is_err()
    );
    upstream.assert_no_request();
    request.reply(UpstreamReply::allowance("0"));
    let snapshot = read.await??.expect("fresh guard evidence");
    assert_eq!(
        snapshot.status,
        stravia_admin::provider_allowance::ProviderAllowanceStatus::Fresh
    );
    assert!(snapshot.allowances[0].guarded);
    assert!(snapshot.suspension.is_some());

    // Even a fresh cache must trigger one actual forced read on save.
    let saved = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        gateway
            .admin()
            .replace_provider_allowance_guards(&provider.id, vec!["requests".into()]),
    )
    .await??
    .unwrap();
    assert!(saved.target.refreshing);
    assert!(saved.target.snapshot.as_ref().unwrap().suspension.is_some());
    let request = tokio::time::timeout(std::time::Duration::from_secs(10), upstream.next()).await?;
    assert_eq!(request.operation(), "allowance");
    let targets = gateway.admin().list_provider_allowance_targets().await?;
    assert!(
        targets
            .iter()
            .find(|target| target.provider_id == provider.id)
            .unwrap()
            .refreshing
    );
    let gw = gateway.clone();
    let id = provider.id.clone();
    let mut read = tokio::spawn(async move { gw.admin().get_provider_allowance(&id).await });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), &mut read)
            .await
            .is_err()
    );
    let cleared = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        gateway
            .admin()
            .replace_provider_allowance_guards(&provider.id, Vec::new()),
    )
    .await??
    .unwrap();
    assert!(cleared.keys.is_empty());
    assert!(cleared.target.refreshing);
    assert!(cleared.target.suspension.is_none());
    let projected = cleared.target.snapshot.unwrap();
    assert!(projected.suspension.is_none());
    assert!(!projected.allowances[0].guarded);
    assert!(
        gateway
            .admin()
            .get_provider_allowance_suspension(&provider.id)
            .await?
            .is_none()
    );
    upstream.assert_no_request();
    request.reply(UpstreamReply::allowance("0"));
    let snapshot = read.await??.unwrap();
    assert_eq!(
        snapshot.status,
        stravia_admin::provider_allowance::ProviderAllowanceStatus::Fresh
    );
    assert!(!snapshot.allowances[0].guarded);
    assert!(snapshot.suspension.is_none());
    assert!(snapshot.missing_guarded_keys.is_empty());
    let cached = gateway
        .admin()
        .get_provider_allowance(&provider.id)
        .await?
        .unwrap();
    assert_eq!(cached, snapshot);
    upstream.assert_no_request();
    Ok(())
}

#[tokio::test]
async fn allowance_guard_validation_rejects_model_keys_whitespace_and_unsupported_providers()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "management-v2.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let provider = create_oauth_provider(
        &gateway,
        &mut upstream,
        MANAGEMENT_VENDOR,
        "Guard validation",
        "guard-token",
    )
    .await?;
    let snapshot = refresh_allowance(
        &gateway,
        &mut upstream,
        &provider.id,
        UpstreamReply::json(serde_json::json!({"remaining":"100","model_remaining":"0"})),
    )
    .await?;
    assert!(snapshot.guard_supported);
    assert!(!snapshot.models[0].allowances[0].guarded);
    for key in ["", " requests", "requests ", "model-requests"] {
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            gateway
                .admin()
                .replace_provider_allowance_guards(&provider.id, vec![key.into()]),
        )
        .await?;
        assert!(
            result.is_err(),
            "invalid guarded key {key:?} must be rejected"
        );
        upstream.assert_no_request();
    }
    let saved = set_guards(
        &gateway,
        &mut upstream,
        &provider.id,
        &["requests", "requests", "missing-window"],
        UpstreamReply::allowance("100"),
    )
    .await?;
    assert_eq!(saved.missing_guarded_keys, vec!["missing-window"]);
    assert!(saved.suspension.is_none());
    let absent = gateway
        .admin()
        .replace_provider_allowance_guards("absent-provider", vec!["requests".into()])
        .await?;
    assert!(absent.is_none());
    let unsupported = gateway
        .admin()
        .create_provider(CreateProvider {
            name: Some("No allowance capability".into()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".into(),
                channel: "default".into(),
                protocol: Some("openai-compatible".into()),
                base_url: upstream.base_url.clone(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::None,
            vendor_options: serde_json::Map::new(),
            proxy_mode: "none".to_string(),
        })
        .await?;
    assert!(
        gateway
            .admin()
            .replace_provider_allowance_guards(&unsupported.id, vec!["requests".into()])
            .await
            .is_err()
    );
    upstream.assert_no_request();
    Ok(())
}

#[tokio::test]
async fn committed_binding_does_not_restore_session_after_allowance_read_failure()
-> anyhow::Result<()> {
    binding_with_failed_allowance(false).await
}

#[tokio::test]
async fn combined_save_binds_before_refreshing_invalid_account_allowance() -> anyhow::Result<()> {
    binding_with_failed_allowance(true).await
}

async fn binding_with_failed_allowance(combined: bool) -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "management-v2.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let provider = create_oauth_provider(
        &gateway,
        &mut upstream,
        MANAGEMENT_VENDOR,
        "Account replacement",
        "old-account-token",
    )
    .await?;
    if combined {
        mark_credential_invalid(&gateway, &provider.id).await?;
    }
    let started = begin_oauth(
        &gateway,
        MANAGEMENT_VENDOR,
        Some(provider.id.clone()),
        &upstream.base_url,
    )
    .await?;
    let gw = gateway.clone();
    let id = started.session_id.clone();
    let input = completion(&started);
    let exchange = tokio::spawn(async move { gw.admin().complete_oauth_session(&id, input).await });
    let request = upstream.next().await;
    assert_eq!(request.operation(), "oauth_exchange");
    request.reply(UpstreamReply::token(
        "new-account-token",
        "new-account-refresh",
    ));
    assert!(matches!(
        exchange.await??,
        AuthSessionStatusData::Ready { .. }
    ));
    let gw = gateway.clone();
    let id = provider.id.clone();
    let session_id = started.session_id.clone();
    let bind = tokio::spawn(async move {
        if combined {
            gw.admin()
                .update_provider_with_oauth_session(
                    &id,
                    UpdateProvider {
                        name: Some("Reauthorized".into()),
                        vendor_options: Some(options().into_iter().collect()),
                        ..Default::default()
                    },
                    &session_id,
                )
                .await
                .map(|_| ())
        } else {
            gw.admin()
                .bind_provider_with_oauth_session(&id, &session_id)
                .await
                .map(|_| ())
        }
    });
    let request = tokio::time::timeout(std::time::Duration::from_secs(10), upstream.next()).await?;
    assert_eq!(request.operation(), "allowance");
    assert_eq!(
        request.header("authorization"),
        Some("Bearer new-account-token")
    );
    request.reply(UpstreamReply {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        body: b"unavailable".to_vec(),
    });
    let error = bind.await?.unwrap_err();
    assert!(error.is::<stravia_admin::OperationCommitted>());
    assert!(error.is::<stravia_admin::ProviderAllowanceRefreshFailed>());
    assert!(
        gateway
            .admin()
            .get_oauth_session_status(&started.session_id)
            .await
            .is_err()
    );
    let saved = gateway
        .storage
        .oauth_credentials()
        .get(&provider.id)
        .await?
        .unwrap();
    if combined {
        let current = gateway.admin().get_provider(&provider.id).await?;
        assert_eq!(current.name, "Reauthorized");
        assert!(!current.credential_invalid());
    }
    assert_eq!(saved.access_token, "new-account-token");
    Ok(())
}

#[tokio::test]
async fn rebinding_an_oauth_account_holds_suspension_until_new_account_allowance_arrives()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "management-v2.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let provider = create_oauth_provider(
        &gateway,
        &mut upstream,
        MANAGEMENT_VENDOR,
        "Account replacement",
        "old-account-token",
    )
    .await?;
    sync_models(&gateway, &mut upstream, &provider.id).await?;
    let route = create_route(&gateway, &provider.id, "guard-account-rebind").await?;
    let token = api_key(&gateway, &route.id).await?;
    let router = create_router(gateway.clone());
    vendor_management_reset::suspend_model(&gateway, &provider.id).await?;
    set_guards(
        &gateway,
        &mut upstream,
        &provider.id,
        &["requests"],
        UpstreamReply::allowance("0"),
    )
    .await?;
    let started = begin_oauth(
        &gateway,
        MANAGEMENT_VENDOR,
        Some(provider.id.clone()),
        &upstream.base_url,
    )
    .await?;
    let gw = gateway.clone();
    let id = started.session_id.clone();
    let input = completion(&started);
    let exchange = tokio::spawn(async move { gw.admin().complete_oauth_session(&id, input).await });
    let request = upstream.next().await;
    assert_eq!(request.operation(), "oauth_exchange");
    request.reply(UpstreamReply::token(
        "new-account-token",
        "new-account-refresh",
    ));
    assert!(matches!(
        exchange.await??,
        AuthSessionStatusData::Ready { .. }
    ));
    let gw = gateway.clone();
    let id = provider.id.clone();
    let session_id = started.session_id;
    let bind = tokio::spawn(async move {
        gw.admin()
            .bind_provider_with_oauth_session(&id, &session_id)
            .await
    });
    let request = tokio::time::timeout(std::time::Duration::from_secs(10), upstream.next()).await?;
    assert_eq!(request.operation(), "allowance");
    assert_eq!(
        request.header("authorization"),
        Some("Bearer new-account-token")
    );
    let rejected = tokio::spawn(invoke(
        router.clone(),
        token.clone(),
        route.model_id.clone().into(),
    ))
    .await?;
    assert_eq!(rejected.0, StatusCode::TOO_MANY_REQUESTS);
    upstream.assert_no_request();
    request.reply(UpstreamReply::allowance("100"));
    bind.await??;
    assert!(
        gateway
            .admin()
            .get_provider_allowance(&provider.id)
            .await?
            .unwrap()
            .suspension
            .is_none()
    );
    assert!(vendor_management_reset::model_suspended(&gateway, &provider.id).await?);
    gateway
        .admin()
        .clear_provider_model_allowance_suspensions(&provider.id, None)
        .await?;
    assert!(gateway.admin().get_model(&route.model_id).await?.targets[0].enabled);
    let work = tokio::spawn(invoke(router, token, route.model_id.into()));
    let request = upstream.next().await;
    assert_eq!(request.operation(), "infer");
    assert_eq!(
        request.header("authorization"),
        Some("Bearer new-account-token")
    );
    request.reply(UpstreamReply::inference("new-account-ready"));
    assert_eq!(work.await?.0, StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn invalid_credentials_pause_cached_and_inflight_allowances_until_repaired()
-> anyhow::Result<()> {
    use stravia_admin::provider_allowance::{
        ProviderAllowanceErrorCategory, ProviderAllowanceStatus,
    };

    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "management-v2.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let provider = create_oauth_provider(
        &gateway,
        &mut upstream,
        MANAGEMENT_VENDOR,
        "Allowance health",
        "fixture-token",
    )
    .await?;
    let gw = gateway.clone();
    let id = provider.id.clone();
    let seed = tokio::spawn(async move { gw.admin().refresh_provider_allowance(&id).await });
    upstream.next().await.reply(UpstreamReply::allowance("75"));
    let fresh = seed.await??.expect("fresh allowance");
    assert_eq!(fresh.status, ProviderAllowanceStatus::Fresh);

    mark_credential_invalid(&gateway, &provider.id).await?;
    let admin = gateway.admin();
    let paused = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let get = admin
            .get_provider_allowance(&provider.id)
            .await?
            .expect("paused get");
        let forced = admin
            .refresh_provider_allowance(&provider.id)
            .await?
            .expect("paused refresh");
        let listed = admin.list_provider_allowances().await?;
        let targets = admin.list_provider_allowance_targets().await?;
        assert_eq!(targets.len(), 1);
        assert!(!targets[0].refreshing);
        Ok::<_, anyhow::Error>((get, forced, listed, targets))
    })
    .await??;
    for snapshot in [
        &paused.0,
        &paused.1,
        &paused.2[0],
        paused.3[0].snapshot.as_ref().unwrap(),
    ] {
        assert_eq!(snapshot.status, ProviderAllowanceStatus::Stale);
        assert_eq!(snapshot.fetched_at, fresh.fetched_at);
        assert_eq!(
            snapshot.allowances[0].remaining.as_ref().map(|v| v.value),
            Some(75.0)
        );
        let error = snapshot.error.as_ref().expect("invalid credential reason");
        assert_eq!(
            error.category,
            ProviderAllowanceErrorCategory::Authentication
        );
        assert_eq!(
            error.message,
            "Credential invalid; allowance fetching is paused until the credential is updated."
        );
    }
    upstream.assert_no_request();

    gateway
        .storage
        .providers()
        .clear_credential_invalid(&provider.id)
        .await?;
    // 清除凭据异常标志后身份未变且尚未重新抓取，纯读 GET 不主动打上游，返回当前保留的缓存快照；显式刷新才重新获取额度。
    assert_eq!(
        admin.lookup_provider_allowance(&provider.id).await?,
        stravia_admin::provider_allowance::ProviderAllowanceLookup::Snapshot(Box::new(
            paused.0.clone()
        ))
    );
    upstream.assert_no_request();

    let gw = gateway.clone();
    let id = provider.id.clone();
    let repaired = tokio::spawn(async move { gw.admin().refresh_provider_allowance(&id).await });
    let request = upstream.next().await;
    assert_eq!(request.operation(), "allowance");
    request.reply(UpstreamReply::allowance("62"));
    let repaired = repaired.await??.expect("repaired allowance");
    assert_eq!(repaired.status, ProviderAllowanceStatus::Fresh);
    assert_eq!(
        repaired.allowances[0].remaining.as_ref().map(|v| v.value),
        Some(62.0)
    );

    let samples_before = allowance_sample_count(directory.path(), &provider.id).await?;
    let gw = gateway.clone();
    let id = provider.id.clone();
    let inflight = tokio::spawn(async move { gw.admin().refresh_provider_allowance(&id).await });
    let request = upstream.next().await;
    mark_credential_invalid(&gateway, &provider.id).await?;
    let paused_get = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        admin.get_provider_allowance(&provider.id),
    )
    .await??
    .expect("invalid get must not wait on inflight");
    assert_eq!(paused_get.status, ProviderAllowanceStatus::Stale);
    request.reply(UpstreamReply::allowance("50"));
    let discarded = inflight.await??.expect("invalid inflight result");
    assert_eq!(discarded.status, ProviderAllowanceStatus::Stale);
    assert_eq!(
        discarded.allowances[0].remaining.as_ref().map(|v| v.value),
        Some(62.0)
    );
    assert_eq!(
        allowance_sample_count(directory.path(), &provider.id).await?,
        samples_before
    );
    upstream.assert_no_request();
    Ok(())
}

#[tokio::test]
async fn compatible_update_keeps_old_management_work_and_routes_new_work_to_v2()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "management-v1.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let provider = create_oauth_provider(
        &gateway,
        &mut upstream,
        MANAGEMENT_VENDOR,
        "Compatible management provider",
        "compatible-access-token",
    )
    .await?;

    let gw = gateway.clone();
    let provider_id = provider.id.clone();
    let old_discovery =
        tokio::spawn(async move { gw.admin().sync_provider_models(&provider_id).await });
    let old_request = upstream.next().await;
    assert_eq!(old_request.operation(), "model_discovery");
    assert!(!old_request.body.is_empty());
    assert_eq!(old_request.header("x-management-version"), Some("1.0.0"));

    let preview = gateway
        .admin()
        .preview_vendor_plugin(fixture("management-v2.wasm"))
        .await?;
    assert!(!preview.cancels_active_operations);
    assert!(preview.active_operations >= 1);
    let updated = gateway
        .admin()
        .confirm_vendor_plugin(ConfirmPluginUpdate {
            preview_id: preview.id,
            allow_data_discard: false,
        })
        .await?;
    assert_eq!(updated.version, "2.0.0");

    let gw = gateway.clone();
    let provider_id = provider.id.clone();
    let new_allowance =
        tokio::spawn(async move { gw.admin().refresh_provider_allowance(&provider_id).await });
    let new_request = upstream.next().await;
    assert_eq!(new_request.operation(), "allowance");
    assert_eq!(new_request.header("x-management-version"), Some("2.0.0"));
    new_request.reply(UpstreamReply::allowance("82"));
    let allowance = new_allowance.await??.expect("allowance snapshot");
    assert_eq!(allowance.plan_label.as_deref(), Some("fixture-2.0.0"));
    // 插件回传的账号标识带首尾空白，核心层须裁剪后再暴露。
    assert_eq!(allowance.account_label.as_deref(), Some("account-2.0.0"));
    // 插件回传的价格带空白与小写币种；核心层规范化后暴露为可采用的订阅建议。
    use stravia_admin::provider_allowance::{
        ProviderAllowanceBillingKind, ProviderAllowanceBillingPeriod,
    };
    let billing = allowance.billing.expect("plugin billing");
    assert_eq!(billing.kind, ProviderAllowanceBillingKind::Subscription);
    assert_eq!(billing.period, Some(ProviderAllowanceBillingPeriod::Month));
    let price = billing.price.expect("plugin price");
    assert_eq!(
        (price.amount.as_str(), price.currency.as_str()),
        ("20", "USD")
    );

    old_request.reply(UpstreamReply::models());
    let summary = old_discovery.await??;
    assert_eq!(summary.added, 1);
    let model = gateway
        .admin()
        .get_provider_model(&provider.id, MODEL_ID)
        .await?;
    assert_eq!(model.metadata.extensions["fixture_version"], "1.0.0");
    Ok(())
}

#[tokio::test]
async fn inference_oauth_refresh_outage_respects_backoff_and_recovers_after_reconnect()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "management-v1.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let provider = create_oauth_provider(
        &gateway,
        &mut upstream,
        MANAGEMENT_VENDOR,
        "Retryable OAuth inference provider",
        "expired-access-token",
    )
    .await?;
    sync_models(&gateway, &mut upstream, &provider.id).await?;
    // 一次预算由 401 恢复消耗；不让 Route 的后续尝试掩盖本次刷新故障。
    let route = gateway
        .admin()
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "management-retryable-oauth-inference".into(),
            display_name: Some("Retryable OAuth inference route".into()),
            balance: None,
            targets: vec![stravia_core::db::models::CreateTarget {
                provider_id: provider.id.clone(),
                worker_id: None,
                worker_engine_id: None,
                model: MODEL_ID.into(),
                enabled: true,
                priority: None,
                first_token_timeout_ms: None,
                target_retry_budget: Some(1),
                target_cooldown_ms: Some(0),
                max_queue_wait_ms: None,
                config_mode: None,
                thinking_level_map: Vec::new(),
            }],
            default_thinking_level: None,
            billing: None,
        })
        .await?;
    let token = api_key(&gateway, &route.id).await?;
    let router = create_router(gateway.clone());

    let mut first_call = tokio::spawn(invoke(
        router.clone(),
        token.clone(),
        route.model_id.to_string(),
    ));
    let rejected = tokio::select! {
        request = upstream.next() => request,
        result = &mut first_call => panic!("inference ended before upstream request: {result:?}"),
    };
    rejected.reject_expired_inference();
    let refresh = tokio::select! {
        request = upstream.next() => request,
        result = &mut first_call => panic!("inference ended before OAuth refresh: {result:?}"),
    };
    assert_eq!(refresh.operation(), "oauth_refresh");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&refresh.body)?["refresh_token"],
        "fixture-refresh-token"
    );
    refresh.reply(UpstreamReply {
        status: StatusCode::SERVICE_UNAVAILABLE,
        body: br#"{"error":"temporarily_unavailable"}"#.to_vec(),
    });
    let failed = tokio::select! {
        result = &mut first_call => result?,
        request = upstream.next() => panic!(
            "temporary refresh failure must end this request, not dispatch {}",
            request.operation()
        ),
    };
    assert_eq!(failed.0, StatusCode::SERVICE_UNAVAILABLE, "{}", failed.1);
    assert_eq!(failed.1["error"]["code"], "upstream_error", "{}", failed.1);
    let retained_provider = gateway.admin().get_provider(&provider.id).await?;
    assert_eq!(retained_provider.credential_status, "ok");
    assert!(retained_provider.credential_invalid_at.is_none());
    let retained = gateway
        .storage
        .oauth_credentials()
        .get(&provider.id)
        .await?
        .context("OAuth credential retained after temporary refresh failure")?;
    assert_eq!(retained.access_token, "expired-access-token");
    assert_eq!(
        retained.refresh_token.as_deref(),
        Some("fixture-refresh-token")
    );
    upstream.assert_no_request();

    // 退避期内，即使上游再次拒绝凭据，也不能发起第二次刷新。
    let mut blocked = tokio::spawn(invoke(
        router.clone(),
        token.clone(),
        route.model_id.to_string(),
    ));
    let rejected = tokio::select! {
        request = upstream.next() => request,
        result = &mut blocked => panic!("inference ended before dispatch: {result:?}"),
    };
    rejected.reject_expired_inference();
    let denied = tokio::select! {
        result = &mut blocked => result?,
        request = upstream.next() => panic!("unexpected {} during backoff", request.operation()),
    };
    assert_eq!(denied.0, StatusCode::UNAUTHORIZED);
    assert_eq!(denied.1["error"]["code"], "provider_auth_error");

    // 管理员显式重连会清除退避，随后新的推理请求应使用更新后的凭据。
    let gw = gateway.clone();
    let provider_id = provider.id.clone();
    let mut reconnect =
        tokio::spawn(async move { gw.admin().reconnect_provider_oauth(&provider_id).await });
    let refresh = tokio::select! {
        request = upstream.next() => request,
        result = &mut reconnect => panic!("reconnect ended before refresh: {result:?}"),
    };
    assert_eq!(refresh.operation(), "oauth_refresh");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&refresh.body)?["refresh_token"],
        "fixture-refresh-token"
    );
    refresh.reply(UpstreamReply::token(
        "recovered-access-token",
        "recovered-refresh-token",
    ));
    reconnect.await??;
    let mut next_call = tokio::spawn(invoke(router, token, route.model_id.to_string()));
    let inference = tokio::select! {
        request = upstream.next() => request,
        result = &mut next_call => panic!("next inference ended before recovered dispatch: {result:?}"),
    };
    assert_eq!(inference.operation(), "infer");
    assert_eq!(
        inference.header("authorization"),
        Some("Bearer recovered-access-token")
    );
    inference.reply(UpstreamReply::inference("Recovered after refresh outage"));
    let recovered = next_call.await?;
    assert_eq!(recovered.0, StatusCode::OK, "{}", recovered.1);
    assert!(
        recovered
            .1
            .to_string()
            .contains("Recovered after refresh outage")
    );
    let recovered_provider = gateway.admin().get_provider(&provider.id).await?;
    assert_eq!(recovered_provider.credential_status, "ok");
    assert!(recovered_provider.credential_invalid_at.is_none());
    let recovered_credential = gateway
        .storage
        .oauth_credentials()
        .get(&provider.id)
        .await?
        .context("successfully recovered OAuth credential")?;
    assert_eq!(recovered_credential.access_token, "recovered-access-token");
    assert_eq!(
        recovered_credential.refresh_token.as_deref(),
        Some("recovered-refresh-token")
    );
    upstream.assert_no_request();
    Ok(())
}

#[tokio::test]
async fn compatible_update_keeps_oauth_401_refresh_and_replay_on_the_original_component()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "management-v1.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let provider = create_oauth_provider(
        &gateway,
        &mut upstream,
        MANAGEMENT_VENDOR,
        "Pinned OAuth recovery provider",
        "expired-access-token",
    )
    .await?;
    sync_models(&gateway, &mut upstream, &provider.id).await?;
    let route = create_route(&gateway, &provider.id, "management-pinned-oauth-recovery").await?;
    let token = api_key(&gateway, &route.id).await?;
    let router = create_router(gateway.clone());

    let mut call = tokio::spawn(invoke(router, token, route.model_id.into()));
    let rejected = upstream.next().await;
    assert_eq!(rejected.operation(), "infer");
    assert_eq!(rejected.header("x-management-version"), Some("1.0.0"));
    assert_eq!(
        rejected.header("authorization"),
        Some("Bearer expired-access-token")
    );

    let preview = gateway
        .admin()
        .preview_vendor_plugin(fixture("management-v2.wasm"))
        .await?;
    assert!(!preview.cancels_active_operations);
    assert!(preview.active_operations >= 1);
    let updated = gateway
        .admin()
        .confirm_vendor_plugin(ConfirmPluginUpdate {
            preview_id: preview.id,
            allow_data_discard: false,
        })
        .await?;
    assert_eq!(updated.version, "2.0.0");

    rejected.reply(UpstreamReply {
        status: StatusCode::UNAUTHORIZED,
        body: br#"{"error":{"type":"authentication_error","message":"expired token"}}"#.to_vec(),
    });
    let refresh = tokio::select! {
        request = upstream.next() => request,
        result = &mut call => panic!("inference ended before OAuth refresh: {result:?}"),
    };
    assert_eq!(refresh.operation(), "oauth_refresh");
    assert_eq!(refresh.header("x-management-version"), Some("1.0.0"));
    assert_eq!(
        refresh.header("authorization"),
        Some("Bearer expired-access-token")
    );
    refresh.reply(UpstreamReply::token(
        "refreshed-access-token",
        "rotated-refresh-token",
    ));

    let replay = tokio::select! {
        request = upstream.next() => request,
        result = &mut call => panic!("inference ended before OAuth replay: {result:?}"),
    };
    assert_eq!(replay.operation(), "infer");
    assert_eq!(
        replay.header("x-management-version"),
        Some("1.0.0"),
        "OAuth recovery must stay on the original compatible component"
    );
    assert_eq!(
        replay.header("authorization"),
        Some("Bearer refreshed-access-token")
    );
    replay.reply(UpstreamReply::inference("OAuth recovery stayed pinned"));

    let response = call.await?;
    assert_eq!(response.0, StatusCode::OK, "{}", response.1);
    assert!(
        response
            .1
            .to_string()
            .contains("OAuth recovery stayed pinned")
    );
    upstream.assert_no_request();
    Ok(())
}

#[tokio::test]
async fn paginated_model_sync_reuses_recovered_oauth_credentials_without_a_second_refresh()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "management-v1.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let provider = create_oauth_provider(
        &gateway,
        &mut upstream,
        MANAGEMENT_VENDOR,
        "Paginated OAuth recovery",
        "old-page-access-token",
    )
    .await?;
    let gw = gateway.clone();
    let provider_id = provider.id.clone();
    let mut sync = tokio::spawn(async move { gw.admin().sync_provider_models(&provider_id).await });

    let rejected = tokio::select! {
        request = upstream.next() => request,
        result = &mut sync => panic!("model sync ended before first page: {result:?}"),
    };
    assert_eq!(rejected.operation(), "model_discovery");
    assert_eq!(
        rejected.header("authorization"),
        Some("Bearer old-page-access-token")
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&rejected.body)?["cursor"],
        serde_json::Value::Null
    );
    rejected.reply(UpstreamReply {
        status: StatusCode::UNAUTHORIZED,
        body: br#"{"error":{"type":"authentication_error","message":"expired token"}}"#.to_vec(),
    });

    let refresh = tokio::select! {
        request = upstream.next() => request,
        result = &mut sync => panic!("model sync ended before OAuth refresh: {result:?}"),
    };
    assert_eq!(refresh.operation(), "oauth_refresh");
    assert_eq!(
        refresh.header("authorization"),
        Some("Bearer old-page-access-token")
    );
    refresh.reply(UpstreamReply::token(
        "new-page-access-token",
        "new-page-refresh-token",
    ));

    let replay = tokio::select! {
        request = upstream.next() => request,
        result = &mut sync => panic!("model sync ended before first page replay: {result:?}"),
    };
    assert_eq!(replay.operation(), "model_discovery");
    assert_eq!(
        replay.header("authorization"),
        Some("Bearer new-page-access-token")
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&replay.body)?["cursor"],
        serde_json::Value::Null
    );
    replay.reply(UpstreamReply::model_page(
        MODEL_ID,
        "Recovered Page One",
        Some("recovered-page-2"),
    ));

    // The strict request sequence admits exactly one refresh. The next page
    // must use the recovered credential immediately, not incur another 401.
    let second = tokio::select! {
        request = upstream.next() => request,
        result = &mut sync => panic!("model sync ended before second page: {result:?}"),
    };
    assert_eq!(second.operation(), "model_discovery");
    assert_eq!(second.header("x-management-version"), Some("1.0.0"));
    assert_eq!(
        second.header("authorization"),
        Some("Bearer new-page-access-token")
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&second.body)?["cursor"],
        "recovered-page-2"
    );
    second.reply(UpstreamReply::model_page(
        PAGINATED_MODEL_ID,
        "Recovered Page Two",
        None,
    ));
    let summary = sync.await??;
    assert_eq!(summary.added, 2);
    let mut model_ids = gateway
        .admin()
        .list_provider_models(&provider.id)
        .await?
        .models
        .into_iter()
        .map(|model| model.id)
        .collect::<Vec<_>>();
    model_ids.sort();
    assert_eq!(
        model_ids,
        [MODEL_ID.to_owned(), PAGINATED_MODEL_ID.to_owned()]
    );
    upstream.assert_no_request();
    Ok(())
}

#[tokio::test]
async fn compatible_update_pins_paginated_model_sync_to_one_plugin_version() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "management-v1.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let provider = create_oauth_provider(
        &gateway,
        &mut upstream,
        MANAGEMENT_VENDOR,
        "Paginated management provider",
        "paginated-access-token",
    )
    .await?;

    let gw = gateway.clone();
    let provider_id = provider.id.clone();
    let old_sync = tokio::spawn(async move { gw.admin().sync_provider_models(&provider_id).await });
    let first_old_page = upstream.next().await;
    assert_eq!(first_old_page.operation(), "model_discovery");
    assert_eq!(first_old_page.header("x-management-version"), Some("1.0.0"));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&first_old_page.body)?["cursor"],
        serde_json::Value::Null
    );

    let preview = gateway
        .admin()
        .preview_vendor_plugin(fixture("management-v2.wasm"))
        .await?;
    assert!(!preview.cancels_active_operations);
    assert!(preview.active_operations >= 1);
    let updated = gateway
        .admin()
        .confirm_vendor_plugin(ConfirmPluginUpdate {
            preview_id: preview.id,
            allow_data_discard: false,
        })
        .await?;
    assert_eq!(updated.version, "2.0.0");

    first_old_page.reply(UpstreamReply::model_page(
        MODEL_ID,
        "Management Model Page One",
        Some("v1-page-2"),
    ));
    let second_old_page = upstream.next().await;
    assert_eq!(second_old_page.operation(), "model_discovery");
    assert_eq!(
        second_old_page.header("x-management-version"),
        Some("1.0.0")
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&second_old_page.body)?["cursor"],
        "v1-page-2"
    );
    second_old_page.reply(UpstreamReply::model_page(
        PAGINATED_MODEL_ID,
        "Management Model Page Two",
        None,
    ));
    let old_summary = old_sync.await??;
    assert_eq!(old_summary.added, 2);

    let mut old_model_ids = gateway
        .admin()
        .list_provider_models(&provider.id)
        .await?
        .models
        .into_iter()
        .map(|model| model.id)
        .collect::<Vec<_>>();
    old_model_ids.sort();
    assert_eq!(
        old_model_ids,
        [MODEL_ID.to_owned(), PAGINATED_MODEL_ID.to_owned()]
    );
    for (model_id, display_name) in [
        (MODEL_ID, "Management Model Page One"),
        (PAGINATED_MODEL_ID, "Management Model Page Two"),
    ] {
        let model = gateway
            .admin()
            .get_provider_model(&provider.id, model_id)
            .await?;
        assert!(model.available);
        assert_eq!(model.metadata.name.as_deref(), Some(display_name));
        assert_eq!(model.metadata.family.as_deref(), Some("management"));
        assert_eq!(model.metadata.extensions["selector"], "management-selector");
        assert_eq!(model.metadata.extensions["fixture_version"], "1.0.0");
    }

    let gw = gateway.clone();
    let provider_id = provider.id.clone();
    let new_sync = tokio::spawn(async move { gw.admin().sync_provider_models(&provider_id).await });
    let first_new_page = upstream.next().await;
    assert_eq!(first_new_page.operation(), "model_discovery");
    assert_eq!(first_new_page.header("x-management-version"), Some("2.0.0"));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&first_new_page.body)?["cursor"],
        serde_json::Value::Null
    );
    first_new_page.reply(UpstreamReply::model_page(
        MODEL_ID,
        "Management Model Page One",
        Some("v2-page-2"),
    ));
    let second_new_page = upstream.next().await;
    assert_eq!(second_new_page.operation(), "model_discovery");
    assert_eq!(
        second_new_page.header("x-management-version"),
        Some("2.0.0")
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&second_new_page.body)?["cursor"],
        "v2-page-2"
    );
    second_new_page.reply(UpstreamReply::model_page(
        PAGINATED_MODEL_ID,
        "Management Model Page Two",
        None,
    ));
    new_sync.await??;

    let mut new_model_ids = gateway
        .admin()
        .list_provider_models(&provider.id)
        .await?
        .models
        .into_iter()
        .map(|model| model.id)
        .collect::<Vec<_>>();
    new_model_ids.sort();
    assert_eq!(
        new_model_ids,
        [MODEL_ID.to_owned(), PAGINATED_MODEL_ID.to_owned()]
    );
    for model_id in [MODEL_ID, PAGINATED_MODEL_ID] {
        let model = gateway
            .admin()
            .get_provider_model(&provider.id, model_id)
            .await?;
        assert!(model.available);
        assert_eq!(model.metadata.extensions["fixture_version"], "2.0.0");
    }
    Ok(())
}

#[tokio::test]
async fn uninstall_cancels_auth_exchange_without_deleting_saved_connection_credentials()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "management-v2.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let provider = create_oauth_provider(
        &gateway,
        &mut upstream,
        MANAGEMENT_VENDOR,
        "Retained uninstall provider",
        "retained-access-token",
    )
    .await?;
    let credential = gateway
        .storage
        .oauth_credentials()
        .get(&provider.id)
        .await?
        .expect("saved OAuth credential");

    let unsaved = begin_oauth(&gateway, MANAGEMENT_VENDOR, None, &upstream.base_url).await?;
    let gw = gateway.clone();
    let session_id = unsaved.session_id.clone();
    let input = completion(&unsaved);
    let exchange =
        tokio::spawn(async move { gw.admin().complete_oauth_session(&session_id, input).await });
    let late_request = upstream.next().await;
    assert_eq!(late_request.operation(), "oauth_exchange");

    gateway
        .admin()
        .uninstall_vendor_plugin(MANAGEMENT_VENDOR)
        .await?;
    assert!(exchange.await?.is_err());
    late_request.reply(UpstreamReply::token("late-token", "late-refresh"));
    assert!(
        gateway
            .admin()
            .get_oauth_session_status(&unsaved.session_id)
            .await
            .is_err(),
        "uninstall must remove the cancelled authentication session"
    );
    assert_eq!(
        gateway
            .storage
            .oauth_credentials()
            .get(&provider.id)
            .await?,
        Some(credential),
        "uninstall must retain the saved connection credential"
    );
    let retained = gateway.admin().get_provider(&provider.id).await?;
    assert_eq!(retained.id, provider.id);
    assert_eq!(retained.vendor_options, provider.vendor_options);
    Ok(())
}

#[tokio::test]
async fn incompatible_update_cancels_management_work_and_requires_selective_recovery()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "management-v2.wasm", false).await?;
    install(&gateway, "management-other.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let mut other_upstream = TestUpstream::start().await;

    let provider = create_oauth_provider(
        &gateway,
        &mut upstream,
        MANAGEMENT_VENDOR,
        "Preserved management provider",
        "management-access-token",
    )
    .await?;
    sync_models(&gateway, &mut upstream, &provider.id).await?;
    let route = create_route(&gateway, &provider.id, "management-lifecycle-route").await?;
    let original_target = route.targets[0].clone();
    let token = api_key(&gateway, &route.id).await?;
    let router = create_router(gateway.clone());

    let other = create_oauth_provider(
        &gateway,
        &mut other_upstream,
        OTHER_VENDOR,
        "Unaffected management provider",
        "other-access-token",
    )
    .await?;

    let gw = gateway.clone();
    let provider_id = provider.id.clone();
    let allowance =
        tokio::spawn(async move { gw.admin().refresh_provider_allowance(&provider_id).await });
    let request = upstream.next().await;
    assert_eq!(request.operation(), "allowance");
    request.reply(UpstreamReply::allowance("75"));
    let seeded_allowance = allowance.await??.expect("seeded allowance");
    assert_eq!(
        seeded_allowance.allowances[0]
            .remaining
            .as_ref()
            .map(|v| v.value),
        Some(75.0)
    );
    let samples_before = allowance_sample_count(directory.path(), &provider.id).await?;
    assert!(
        samples_before >= 1,
        "fresh allowance must create a durable sample"
    );

    let mut seed = tokio::spawn(invoke(
        router.clone(),
        token.clone(),
        route.model_id.clone().into(),
    ));
    let request = tokio::select! {
        request = upstream.next() => request,
        result = &mut seed => panic!("seed inference ended before reaching the upstream: {result:?}"),
    };
    assert_eq!(request.operation(), "infer");
    assert_eq!(request.header("x-management-version"), Some("2.0.0"));
    request.reply(UpstreamReply::inference("history-before-update"));
    let seeded = seed.await?;
    assert_eq!(seeded.0, StatusCode::OK, "seed response: {}", seeded.1);
    gateway.admin().observation_flush().await?;
    let forest = gateway
        .admin()
        .observation_forest(ForestQuery::default())
        .await?;
    let history = forest
        .roots
        .iter()
        .flat_map(|root| &root.interactions)
        .find(|interaction| interaction.first_route_id == route.id.as_str())
        .expect("seeded interaction history");
    assert_eq!(history.usage.output_tokens, Some(7));
    let history_id = history.id.clone();
    let history_usage = history.usage.clone();

    let unsaved = begin_oauth(&gateway, MANAGEMENT_VENDOR, None, &upstream.base_url).await?;
    let gw = gateway.clone();
    let session_id = unsaved.session_id.clone();
    let input = completion(&unsaved);
    let mut exchange_task =
        tokio::spawn(async move { gw.admin().complete_oauth_session(&session_id, input).await });

    let gw = gateway.clone();
    let provider_id = provider.id.clone();
    let mut discovery_task =
        tokio::spawn(async move { gw.admin().sync_provider_models(&provider_id).await });
    let gw = gateway.clone();
    let provider_id = provider.id.clone();
    let mut allowance_task =
        tokio::spawn(async move { gw.admin().refresh_provider_allowance(&provider_id).await });
    let gw = gateway.clone();
    let other_id = other.id.clone();
    let other_allowance_task =
        tokio::spawn(async move { gw.admin().refresh_provider_allowance(&other_id).await });

    let mut late_requests = tokio::select! {
        requests = upstream.take_operations(3) => requests,
        result = &mut exchange_task => panic!("OAuth exchange ended before the update boundary: {result:?}"),
        result = &mut discovery_task => panic!("model discovery ended before the update boundary: {result:?}"),
        result = &mut allowance_task => panic!("allowance refresh ended before the update boundary: {result:?}"),
    };
    // 刷新租约会改变凭据版本；先让其他操作固定快照，再验证四类活跃操作一起取消。
    let gw = gateway.clone();
    let provider_id = provider.id.clone();
    let mut refresh_task =
        tokio::spawn(async move { gw.admin().reconnect_provider_oauth(&provider_id).await });
    let refresh_request = tokio::select! {
        request = upstream.next() => request,
        result = &mut refresh_task => panic!("OAuth refresh ended before the update boundary: {result:?}"),
    };
    assert_eq!(refresh_request.operation(), "oauth_refresh");
    assert!(
        late_requests
            .insert("oauth_refresh".into(), refresh_request)
            .is_none()
    );
    for (operation, path) in [
        ("oauth_exchange", "/oauth/exchange"),
        ("oauth_refresh", "/oauth/refresh"),
        ("model_discovery", "/models"),
        ("allowance", "/allowance"),
    ] {
        let request = late_requests
            .get(operation)
            .unwrap_or_else(|| panic!("missing active {operation}"));
        assert_eq!(request.uri.path(), path);
        assert_eq!(request.header("x-management-version"), Some("2.0.0"));
    }
    let unrelated_request = other_upstream.next().await;
    assert_eq!(unrelated_request.operation(), "allowance");
    assert_eq!(
        unrelated_request.header("x-management-vendor"),
        Some(OTHER_VENDOR)
    );

    let credential_before_confirmation = gateway
        .storage
        .oauth_credentials()
        .get(&provider.id)
        .await?
        .expect("active OAuth credential");
    let preview = gateway
        .admin()
        .preview_vendor_plugin(fixture("management-v3.wasm"))
        .await?;
    assert!(preview.cancels_active_operations);
    assert!(preview.active_operations >= 4);
    assert_eq!(preview.affected_auth_sessions, 1);
    let discarded = preview
        .discarded_data
        .iter()
        .find(|discard| discard.provider.id == provider.id)
        .expect("affected management provider");
    assert_eq!(
        discarded.kinds,
        ["options", "credentials", "models", "private_state"]
    );
    assert_eq!(
        discarded.recovery_actions,
        ["options", "credentials", "models"]
    );

    let before_confirmation = gateway.admin().get_provider(&provider.id).await?;
    assert_eq!(before_confirmation.name, provider.name);
    assert_eq!(before_confirmation.vendor_options, provider.vendor_options);
    assert!(
        gateway
            .admin()
            .get_provider_model(&provider.id, MODEL_ID)
            .await?
            .available
    );
    let rejected = gateway
        .admin()
        .confirm_vendor_plugin(ConfirmPluginUpdate {
            preview_id: preview.id.clone(),
            allow_data_discard: false,
        })
        .await;
    assert!(rejected.is_err());
    assert_eq!(
        gateway
            .storage
            .oauth_credentials()
            .get(&provider.id)
            .await?,
        Some(credential_before_confirmation),
        "refusing data discard must preserve the active OAuth credential"
    );
    assert!(!exchange_task.is_finished());
    assert!(!refresh_task.is_finished());
    assert!(!discovery_task.is_finished());
    assert!(!allowance_task.is_finished());
    assert!(!other_allowance_task.is_finished());

    let updated = gateway
        .admin()
        .confirm_vendor_plugin(ConfirmPluginUpdate {
            preview_id: preview.id,
            allow_data_discard: true,
        })
        .await?;
    assert_eq!(updated.version, "3.0.0");
    assert!(exchange_task.await?.is_err());
    assert!(refresh_task.await?.is_err());
    assert!(discovery_task.await?.is_err());
    assert!(allowance_task.await?.is_err());

    unrelated_request.reply(UpstreamReply::allowance("64"));
    let other_snapshot = other_allowance_task
        .await??
        .expect("other allowance snapshot");
    assert_eq!(other_snapshot.provider_id, other.id);
    assert_eq!(
        other_snapshot.status,
        stravia_admin::provider_allowance::ProviderAllowanceStatus::Fresh
    );

    late_requests
        .remove("oauth_exchange")
        .expect("late exchange")
        .reply(UpstreamReply::token("late-exchange", "late-refresh"));
    late_requests
        .remove("oauth_refresh")
        .expect("late refresh")
        .reply(UpstreamReply::token("late-refreshed", "late-refresh"));
    late_requests
        .remove("model_discovery")
        .expect("late discovery")
        .reply(UpstreamReply::models());
    late_requests
        .remove("allowance")
        .expect("late allowance")
        .reply(UpstreamReply::allowance("99"));

    assert!(
        gateway
            .admin()
            .get_oauth_session_status(&unsaved.session_id)
            .await
            .is_err(),
        "cancelled unsaved auth session must not be revived"
    );
    let reset_provider = gateway.admin().get_provider(&provider.id).await?;
    assert_eq!(reset_provider.id, provider.id);
    assert_eq!(reset_provider.name, provider.name);
    assert_eq!(reset_provider.vendor_options, "{}");
    assert_eq!(
        gateway
            .admin()
            .get_provider_oauth_status(&provider.id)
            .await?
            .status,
        "disconnected"
    );
    let reset_model = gateway
        .admin()
        .get_provider_model(&provider.id, MODEL_ID)
        .await?;
    assert!(!reset_model.available);
    assert_eq!(
        reset_model.metadata.name.as_deref(),
        Some("Management Model")
    );
    assert!(reset_model.metadata.extensions.is_empty());
    assert_eq!(reset_model.metadata.provider, None);
    assert_eq!(reset_model.metadata.status, None);
    let retained_route = gateway.admin().get_model(&route.model_id).await?;
    assert_eq!(retained_route.id, route.id);
    assert_eq!(retained_route.display_name, route.display_name);
    assert_eq!(retained_route.targets.len(), 1);
    assert_eq!(retained_route.targets[0].id, original_target.id);
    assert_eq!(
        retained_route.targets[0].provider_id().unwrap().as_str(),
        provider.id.as_str()
    );
    assert_eq!(
        retained_route.targets[0].model().unwrap().as_str(),
        MODEL_ID
    );
    assert_eq!(
        allowance_sample_count(directory.path(), &provider.id).await?,
        samples_before,
        "allowance history samples are platform facts"
    );
    gateway.admin().observation_flush().await?;
    let retained_history = gateway
        .admin()
        .observation_interaction(&history_id, ForestQuery::default())
        .await?
        .expect("interaction history survives plugin reset");
    assert_eq!(retained_history.interaction.usage, history_usage);

    // Keep HTTP dispatch on its own task, as in the server and the other requests here.
    // Nesting it inside this long-lived scenario exhausts the Windows test thread stack.
    let unavailable = tokio::spawn(invoke(
        router.clone(),
        token.clone(),
        route.model_id.clone().into(),
    ))
    .await?;
    assert_ne!(unavailable.0, StatusCode::OK);
    upstream.assert_no_request();

    gateway
        .admin()
        .update_provider(
            &provider.id,
            UpdateProvider {
                vendor_options: Some(options().into_iter().collect()),
                ..Default::default()
            },
        )
        .await?;
    let reauthorization = begin_oauth(
        &gateway,
        MANAGEMENT_VENDOR,
        Some(provider.id.clone()),
        &upstream.base_url,
    )
    .await?;
    let gw = gateway.clone();
    let session_id = reauthorization.session_id.clone();
    let input = completion(&reauthorization);
    let mut exchange =
        tokio::spawn(async move { gw.admin().complete_oauth_session(&session_id, input).await });
    let request = tokio::select! {
        request = upstream.next() => request,
        result = &mut exchange => panic!("recovery exchange ended before reaching the upstream: {result:?}"),
    };
    assert_eq!(request.operation(), "oauth_exchange");
    assert_eq!(request.header("x-management-version"), Some("3.0.0"));
    request.reply(UpstreamReply::token(
        "recovered-access-token",
        "recovered-refresh-token",
    ));
    assert!(matches!(
        exchange.await??,
        AuthSessionStatusData::Ready { .. }
    ));
    let gw = gateway.clone();
    let provider_id = provider.id.clone();
    let session_id = reauthorization.session_id.clone();
    let bind = tokio::spawn(async move {
        gw.admin()
            .bind_provider_with_oauth_session(&provider_id, &session_id)
            .await
    });
    let request = upstream.next().await;
    assert_eq!(request.operation(), "allowance");
    assert_eq!(
        request.header("authorization"),
        Some("Bearer recovered-access-token")
    );
    request.reply(UpstreamReply::allowance("100"));
    bind.await??;
    let gw = gateway.clone();
    let provider_id = provider.id.clone();
    let mut discovery =
        tokio::spawn(async move { gw.admin().sync_provider_models(&provider_id).await });
    let request = tokio::select! {
        request = upstream.next() => request,
        result = &mut discovery => panic!("recovery discovery ended before reaching the upstream: {result:?}"),
    };
    assert_eq!(request.operation(), "model_discovery");
    assert_eq!(request.header("x-management-version"), Some("3.0.0"));
    assert_eq!(request.header("x-state-before"), Some("1"));
    request.reply(UpstreamReply::models());
    assert_eq!(discovery.await??.restored, 1);
    let recovered_model = gateway
        .admin()
        .get_provider_model(&provider.id, MODEL_ID)
        .await?;
    assert!(recovered_model.available);
    assert_eq!(
        recovered_model.metadata.extensions["fixture_version"],
        "3.0.0"
    );

    let mut recovered = tokio::spawn(invoke(router, token, route.model_id.into()));
    let request = tokio::select! {
        request = upstream.next() => request,
        result = &mut recovered => panic!("recovered inference ended before reaching the upstream: {result:?}"),
    };
    assert_eq!(request.operation(), "infer");
    assert_eq!(request.header("x-management-version"), Some("3.0.0"));
    assert_eq!(request.header("x-state-before"), Some("2"));
    assert_eq!(request.header("x-workspace"), Some("contract-workspace"));
    assert_eq!(
        request.header("authorization"),
        Some("Bearer recovered-access-token")
    );
    request.reply(UpstreamReply::inference("recovered-after-reconfiguration"));
    let recovered = recovered.await?;
    assert_eq!(
        recovered.0,
        StatusCode::OK,
        "recovered response: {}",
        recovered.1
    );
    assert!(
        recovered
            .1
            .to_string()
            .contains("recovered-after-reconfiguration")
    );
    Ok(())
}

#[tokio::test]
async fn allowance_get_and_targets_are_pure_reads_without_upstream_side_effects()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "management-v2.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let provider = create_oauth_provider(
        &gateway,
        &mut upstream,
        MANAGEMENT_VENDOR,
        "Pure read allowance",
        "pure-read-token",
    )
    .await?;

    let admin = gateway.admin();
    let targets = admin.list_provider_allowance_targets().await?;
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].provider_id, provider.id);
    assert!(targets[0].snapshot.is_none());
    assert!(!targets[0].refreshing);

    assert_eq!(
        admin.lookup_provider_allowance(&provider.id).await?,
        stravia_admin::provider_allowance::ProviderAllowanceLookup::Uncached
    );
    assert!(admin.get_provider_allowance(&provider.id).await?.is_none());
    upstream.assert_no_request();

    // 显式手动刷新拉取一次后，纯读 GET 与列表立即可读缓存且不再打上游。
    let refreshed = refresh_allowance(
        &gateway,
        &mut upstream,
        &provider.id,
        UpstreamReply::allowance("42"),
    )
    .await?;
    assert_eq!(
        refreshed.status,
        stravia_admin::provider_allowance::ProviderAllowanceStatus::Fresh
    );

    let targets_after = admin.list_provider_allowance_targets().await?;
    assert_eq!(targets_after[0].snapshot.as_ref(), Some(&refreshed));
    assert!(!targets_after[0].refreshing);
    assert_eq!(
        admin.lookup_provider_allowance(&provider.id).await?,
        stravia_admin::provider_allowance::ProviderAllowanceLookup::Snapshot(Box::new(refreshed))
    );
    upstream.assert_no_request();
    Ok(())
}
