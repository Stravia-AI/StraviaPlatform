use stravia_runtime_contract::SettingsStore;

use super::{ResolvedWebSearchBackend, WebSearchBackendDraft, WebSearchConfig, WebSearchError};

pub const WEB_SEARCH_CONFIG_KEY: &str = "web_search_config";

pub struct SettingsWebSearchConfigStore<'a> {
    storage: &'a dyn SettingsStore,
}

impl<'a> SettingsWebSearchConfigStore<'a> {
    pub fn new(storage: &'a dyn SettingsStore) -> Self {
        Self { storage }
    }

    fn save_error() -> WebSearchError {
        WebSearchError::new(
            "config_unavailable",
            "Web Search configuration could not be saved",
        )
    }

    fn encode(config: &WebSearchConfig) -> Result<String, WebSearchError> {
        serde_json::to_string(config).map_err(|_| {
            WebSearchError::new(
                "config_unavailable",
                "Web Search configuration could not be encoded",
            )
        })
    }
    pub(crate) async fn save_if_current(
        &self,
        expected: Option<&str>,
        config: &WebSearchConfig,
    ) -> Result<bool, WebSearchError> {
        self.storage
            .compare_and_set(
                WEB_SEARCH_CONFIG_KEY,
                expected,
                &Self::encode(config)?,
                None,
            )
            .await
            .map_err(|_| Self::save_error())
    }
    pub async fn save(&self, config: &WebSearchConfig) -> Result<(), WebSearchError> {
        self.storage
            .set(WEB_SEARCH_CONFIG_KEY, &Self::encode(config)?)
            .await
            .map_err(|_| Self::save_error())
    }
    pub async fn load(&self) -> Result<WebSearchConfig, WebSearchError> {
        self.snapshot().await.map(|(config, _)| config)
    }

    // CAS 必须比较读到的原始文本，不能用重新序列化后的字段顺序或默认值。
    pub(crate) async fn snapshot(
        &self,
    ) -> Result<(WebSearchConfig, Option<String>), WebSearchError> {
        let Some(value) = self.storage.get(WEB_SEARCH_CONFIG_KEY).await.map_err(|_| {
            WebSearchError::new(
                "config_unavailable",
                "Web Search configuration is unavailable",
            )
        })?
        else {
            return Ok((WebSearchConfig::default(), None));
        };
        serde_json::from_str(&value)
            .map(|config| (config, Some(value)))
            .map_err(|_| {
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
