use std::path::Path;
use std::sync::Arc;
use stravia_admin::GatewayAdminExt;

use super::*;
use crate::AdminMode;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use stravia_admin::identity::AdminAuth;
use stravia_core::config::GatewayConfig;
use stravia_core::storage::MemoryStorage;
use tower::ServiceExt;
use tracing_subscriber::layer::SubscriberExt;

pub(super) async fn memory_gateway(data_dir: &Path) -> anyhow::Result<Gateway> {
    stravia_core::test_support::enable_shared_test_cache();
    Gateway::from_storage(
        GatewayConfig {
            data_dir: data_dir.to_path_buf(),
            ..Default::default()
        },
        Arc::new(MemoryStorage::new(Vec::new(), Vec::new(), Vec::new())),
    )
    .await
}

/// 内容端点测试夹具：带管理员令牌的路由与同一个 Gateway。
fn desktop_admin_router(gateway: Gateway, auth: AdminAuth) -> axum::Router {
    create_router(
        gateway,
        AdminHttpState::single_admin(auth, AdminMode::Desktop),
        Arc::new(crate::CeCapabilityProvider),
        None,
        None,
        None,
    )
}

async fn contents_fixture(directory: &Path) -> anyhow::Result<(Gateway, axum::Router, String)> {
    stravia_core::test_support::enable_shared_test_cache();
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.to_path_buf(),
        ..Default::default()
    })
    .await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let app = desktop_admin_router(gateway.clone(), auth.clone());
    let tokens = auth.login_native().await?;
    Ok((gateway, app, tokens.access_token))
}

pub(super) async fn desktop_cli_token(gateway: &Gateway, native: &str) -> anyhow::Result<String> {
    use serde_json::{from_value, json};
    use stravia_admin::identity::cli::CliAuth;
    let state =
        AdminHttpState::single_admin(AdminAuth::new(gateway.storage.clone()), AdminMode::Desktop);
    let user = state.auth_provider.authenticate(native).await?;
    let cli = CliAuth::new(
        gateway.storage.clone(),
        state.auth_provider,
        state.authorizer,
    );
    let redirect = "http://127.0.0.1:8888/callback";
    let callback=cli.decide(&user,from_value(json!({
        "client_id":"stravia-cli","response_type":"code","redirect_uri":redirect,"state":"login","code_challenge_method":"S256",
        "code_challenge":"E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    }))?,true,Some("default".into())).await?;
    let code = callback
        .query_pairs()
        .find(|(key, _)| key == "code")
        .unwrap()
        .1;
    Ok(cli.exchange(from_value(json!({
        "client_id":"stravia-cli","grant_type":"authorization_code","code":code,"redirect_uri":redirect,
        "code_verifier":"dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"
    }))?).await?.access_token)
}

async fn model_allowance_provider(gateway: &Gateway, name: &str) -> anyhow::Result<Provider> {
    gateway
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: name.into(),
            vendor: Some("custom".into()),
            protocol: "openai-compatible".into(),
            base_url: "http://127.0.0.1:9".into(),
            preset_key: None,
            channel: Some("default".into()),
            models_source: None,
            static_models: None,
            api_key: String::new(),
            adapter_credentials: "{}".into(),
            vendor_options: "{}".into(),
            auth_mode: "none".into(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await
}

mod auth_and_system;
mod fingerprints;
mod observations;
mod provider_allowances;
mod providers;
mod providers_oauth;
mod routes;
mod web_and_media;
