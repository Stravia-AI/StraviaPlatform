use std::sync::Arc;

use async_trait::async_trait;
use stravia_runtime_contract::Principal;

use crate::{WebSearchConfig, WebSearchError, WebSearchRunner};

pub struct SearchAccess {
    pub transparent_injection_enabled: bool,
}

#[async_trait]
pub trait PublicSearchHost: Send + Sync {
    async fn authorize(&self, principal: &Principal) -> Option<SearchAccess>;
    async fn runner_ready(&self) -> bool;
    async fn config(&self) -> Result<WebSearchConfig, WebSearchError>;
    async fn config_for_principal(
        &self,
        _principal: &Principal,
    ) -> Result<WebSearchConfig, WebSearchError> {
        self.config().await
    }
    async fn runner(&self) -> Result<WebSearchRunner, WebSearchError>;
}

#[async_trait]
pub trait SearchSettingsHost: Send + Sync {
    async fn get(&self, key: &str) -> Result<Option<String>, WebSearchError>;
    async fn set(&self, key: &str, value: &str) -> Result<(), WebSearchError>;
    async fn compare_and_set(
        &self,
        key: &str,
        expected: Option<&str>,
        value: &str,
    ) -> Result<bool, WebSearchError>;
}

/// Opaque host publication lease held across report validation and Turn commit.
pub struct SearchPublicationGuard {
    _guard: Box<dyn Send>,
}

impl SearchPublicationGuard {
    pub fn new(guard: Box<dyn Send>) -> Self {
        Self { _guard: guard }
    }
}

pub struct ExternalSearchExecution {
    pub response: stravia_vendor_sdk::SearchResponse,
    pub publication: SearchPublicationGuard,
    pub provider_id: String,
    pub upstream_model: String,
    pub target_id: String,
}

#[async_trait]
pub trait ExternalSearchHost: Send + Sync {
    async fn execute_external_search(
        &self,
        principal: &Principal,
        route_id: &str,
        request: stravia_vendor_sdk::SearchRequest,
        cancellation: stravia_runtime_contract::CancellationToken,
        deadline: std::time::Instant,
    ) -> Result<ExternalSearchExecution, WebSearchError>;
}

#[derive(Clone)]
pub struct SearchRoute {
    pub id: String,
    pub model_id: String,
    pub display_name: String,
    pub is_enabled: bool,
    pub is_web_search: bool,
}

#[async_trait]
pub trait SearchAdminHost: Send + Sync {
    fn settings(&self) -> Arc<dyn SearchSettingsHost>;
    fn config_lock(&self) -> Arc<tokio::sync::Mutex<()>>;
    async fn models(&self) -> Result<Vec<SearchRoute>, ()>;
    async fn validate_external_route(&self, route_id: &str) -> Result<(), ()>;
}
