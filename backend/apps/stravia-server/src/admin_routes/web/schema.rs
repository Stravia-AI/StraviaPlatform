//! 管理传输契约。凭据和原始配置只进入写请求。
#![allow(dead_code)]
use serde::Deserialize;
use stravia_core::db::models::WebAccessSettings;
use stravia_web_search::{WebSearchBackendDraft, WebSearchConfig};
use utoipa::ToSchema;

#[derive(ToSchema)]
pub(super) struct WebData<T> {
    data: T,
}
#[derive(ToSchema)]
struct WebCapabilities {
    search: bool,
    fetch: bool,
}
#[derive(ToSchema)]
pub(super) struct WebProviderKind {
    kind: String,
    capabilities: WebCapabilities,
    requires_api_key: bool,
    singleton: bool,
    allow_delete: bool,
}
#[derive(ToSchema)]
pub(super) struct WebProviderView {
    id: String,
    name: String,
    kind: String,
    api_key_configured: bool,
    proxy_mode: String,
    config: Option<std::collections::BTreeMap<String, serde_json::Value>>,
    #[schema(required)]
    capabilities: Option<WebCapabilities>,
    registered: bool,
    available: bool,
    unavailable_reason: Option<String>,
    allow_delete: bool,
    #[schema(required)]
    last_test_success: Option<bool>,
    #[schema(required)]
    last_test_at: Option<String>,
    created_at: String,
    updated_at: String,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct WebProviderCreate {
    name: String,
    kind: String,
    #[schema(write_only)]
    api_key: Option<String>,
    #[serde(default)]
    proxy_mode: String,
    #[schema(write_only)]
    config: Option<std::collections::BTreeMap<String, serde_json::Value>>,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct WebProviderUpdate {
    name: Option<String>,
    #[schema(write_only)]
    api_key: Option<String>,
    proxy_mode: Option<String>,
    #[schema(write_only)]
    config: Option<std::collections::BTreeMap<String, serde_json::Value>>,
}
#[derive(ToSchema)]
pub(super) struct WebProviderTest {
    success: bool,
    latency_ms: u64,
    #[schema(required)]
    model: Option<String>,
    #[schema(required)]
    error: Option<String>,
}
#[derive(ToSchema)]
pub(super) struct WebSettings {
    search_provider_ids: Vec<String>,
    fetch_provider_ids: Vec<String>,
    fetch_proxy_mode: String,
}
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct WebSettingsInput {
    search_provider_ids: Vec<String>,
    fetch_provider_ids: Vec<String>,
    #[serde(default = "stravia_core::outbound_proxy::default_proxy_mode")]
    fetch_proxy_mode: String,
}
impl From<WebSettingsInput> for WebAccessSettings {
    fn from(value: WebSettingsInput) -> Self {
        Self {
            search_provider_ids: value.search_provider_ids,
            fetch_provider_ids: value.fetch_provider_ids,
            fetch_proxy_mode: value.fetch_proxy_mode,
        }
    }
}
#[derive(ToSchema)]
pub(super) struct ExternalWebRoute {
    id: String,
    model_id: String,
    display_name: String,
    available: bool,
}
#[derive(Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum WebSearchBinding {
    External {
        #[schema(required)]
        #[serde(deserialize_with = "Deserialize::deserialize")]
        route_id: Option<String>,
    },
}
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct WebSearchSettings {
    revision: u64,
    enabled: bool,
    #[schema(required)]
    #[serde(deserialize_with = "Deserialize::deserialize")]
    backend: Option<WebSearchBinding>,
    updated_at: String,
}
impl From<WebSearchSettings> for WebSearchConfig {
    fn from(value: WebSearchSettings) -> Self {
        Self {
            revision: value.revision,
            enabled: value.enabled,
            backend: value.backend.map(|binding| match binding {
                WebSearchBinding::External { route_id } => {
                    WebSearchBackendDraft::External { route_id }
                }
            }),
            updated_at: value.updated_at,
        }
    }
}
