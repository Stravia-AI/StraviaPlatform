use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::RwLock;

use super::{ResolvedWebSearchBackend, WebSearchBackendDraft, WebSearchConfig, WebSearchError};

pub const WEB_SEARCH_CONFIG_KEY: &str = "web_search_config";

#[async_trait]
pub trait WebSearchConfigStore: Send + Sync {
    async fn load(&self) -> Result<WebSearchConfig, WebSearchError>;
    async fn load_for_principal(
        &self,
        _principal: &stravia_runtime_contract::Principal,
    ) -> Result<WebSearchConfig, WebSearchError> {
        self.load().await
    }
}

#[derive(Clone)]
pub struct MemoryWebSearchConfigStore {
    config: Arc<RwLock<WebSearchConfig>>,
}

impl MemoryWebSearchConfigStore {
    pub fn new(config: WebSearchConfig) -> Self {
        Self {
            config: Arc::new(RwLock::new(config)),
        }
    }

    pub async fn replace(&self, config: WebSearchConfig) {
        *self.config.write().await = config;
    }
}

#[async_trait]
impl WebSearchConfigStore for MemoryWebSearchConfigStore {
    async fn load(&self) -> Result<WebSearchConfig, WebSearchError> {
        Ok(self.config.read().await.clone())
    }
}

#[derive(Clone)]
pub struct SettingsWebSearchConfigStore {
    storage: Arc<dyn crate::host::SearchSettingsHost>,
}

impl SettingsWebSearchConfigStore {
    pub fn new(storage: Arc<dyn crate::host::SearchSettingsHost>) -> Self {
        Self { storage }
    }

    pub async fn save(&self, config: &WebSearchConfig) -> Result<(), WebSearchError> {
        let value = serde_json::to_string(config).map_err(|_| {
            WebSearchError::new(
                "config_unavailable",
                "Web Search configuration could not be encoded",
            )
        })?;
        self.storage
            .set(WEB_SEARCH_CONFIG_KEY, &value)
            .await
            .map_err(|_| {
                WebSearchError::new(
                    "config_unavailable",
                    "Web Search configuration could not be saved",
                )
            })
    }
}

#[async_trait]
impl WebSearchConfigStore for SettingsWebSearchConfigStore {
    async fn load(&self) -> Result<WebSearchConfig, WebSearchError> {
        let Some(value) = self.storage.get(WEB_SEARCH_CONFIG_KEY).await.map_err(|_| {
            WebSearchError::new(
                "config_unavailable",
                "Web Search configuration is unavailable",
            )
        })?
        else {
            return Ok(WebSearchConfig::default());
        };
        serde_json::from_str(&value).map_err(|_| {
            WebSearchError::new(
                "config_unavailable",
                "Web Search configuration is unavailable",
            )
        })
    }
}

pub fn resolve_enabled_config(
    config: &WebSearchConfig,
) -> Result<ResolvedWebSearchBackend, WebSearchError> {
    if !config.enabled {
        return Err(WebSearchError::new("disabled", "Web Search is disabled"));
    }
    match config.backend.as_ref() {
        Some(WebSearchBackendDraft::External {
            route_id: Some(route_id),
        }) if !route_id.trim().is_empty() => Ok(ResolvedWebSearchBackend::External {
            route_id: route_id.clone(),
        }),
        _ => Err(WebSearchError::new(
            "invalid_config",
            "Web Search backend binding is incomplete",
        )),
    }
}
