use std::sync::Arc;

use serde::Serialize;

use crate::host::SearchAdminHost;
use crate::{
    ResolvedWebSearchBackend, SettingsWebSearchConfigStore, WebSearchBackendDraft, WebSearchConfig,
    resolve_enabled_config,
};

pub struct SearchAdmin {
    host: Arc<dyn SearchAdminHost>,
}

impl SearchAdmin {
    pub fn new(host: Arc<dyn SearchAdminHost>) -> Self {
        Self { host }
    }
}

#[derive(Debug, Clone, thiserror::Error, Serialize)]
#[error("{message}")]
pub struct WebSearchConfigError {
    pub code: &'static str,
    pub message: String,
}

impl WebSearchConfigError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ExternalSearchRoute {
    pub id: String,
    pub model_id: String,
    pub display_name: String,
    pub available: bool,
}

impl SearchAdmin {
    pub async fn get_web_search_config(&self) -> Result<WebSearchConfig, WebSearchConfigError> {
        SettingsWebSearchConfigStore::new(self.host.settings())
            .load()
            .await
            .map_err(|_| {
                WebSearchConfigError::new(
                    "WEB_SEARCH_CONFIG_UNAVAILABLE",
                    "Web Search configuration is unavailable",
                )
            })
    }

    pub async fn list_external_search_routes(
        &self,
    ) -> Result<Vec<ExternalSearchRoute>, WebSearchConfigError> {
        let routes = self.host.models().await.map_err(|_| {
            WebSearchConfigError::new(
                "WEB_SEARCH_ROUTE_UNAVAILABLE",
                "External Search Routes are unavailable",
            )
        })?;
        let config = self.get_web_search_config().await?;
        let configured_route = match config.backend.as_ref() {
            Some(WebSearchBackendDraft::External { route_id }) => route_id.as_deref(),
            None => None,
        };
        let mut external = Vec::new();
        for route in routes.into_iter().filter(|route| {
            (route.is_enabled && route.is_web_search)
                || configured_route == Some(route.model_id.as_str())
        }) {
            let available = route.is_enabled
                && route.is_web_search
                && self
                    .host
                    .validate_external_route(&route.model_id)
                    .await
                    .is_ok();
            external.push(ExternalSearchRoute {
                id: route.id,
                model_id: route.model_id,
                display_name: route.display_name,
                available,
            });
        }
        if let Some(route_id) = configured_route
            && !external.iter().any(|route| route.model_id == route_id)
        {
            external.push(ExternalSearchRoute {
                id: route_id.to_owned(),
                model_id: route_id.to_owned(),
                display_name: route_id.to_owned(),
                available: false,
            });
        }
        external.sort_by(|left, right| {
            left.display_name
                .cmp(&right.display_name)
                .then(left.model_id.cmp(&right.model_id))
        });
        Ok(external)
    }

    pub async fn update_web_search_config(
        &self,
        mut config: WebSearchConfig,
    ) -> Result<WebSearchConfig, WebSearchConfigError> {
        let lock = self.host.config_lock();
        let _guard = lock.lock().await;
        let store = SettingsWebSearchConfigStore::new(self.host.settings());
        let (current, raw) = store.snapshot().await.map_err(|_| {
            WebSearchConfigError::new(
                "WEB_SEARCH_CONFIG_UNAVAILABLE",
                "Web Search configuration is unavailable",
            )
        })?;
        let conflict = || {
            WebSearchConfigError::new(
                "WEB_SEARCH_CONFIG_CONFLICT",
                "Web Search configuration changed",
            )
        };
        if config.revision != current.revision {
            return Err(conflict());
        }
        self.validate_web_search_override(&config, current.backend.as_ref())
            .await?;
        config.revision = current.revision.checked_add(1).ok_or_else(conflict)?;
        config.updated_at = chrono::Utc::now().to_rfc3339();
        let saved = store
            .save_if_current(raw.as_deref(), &config)
            .await
            .map_err(|_| {
                WebSearchConfigError::new(
                    "WEB_SEARCH_CONFIG_SAVE_FAILED",
                    "Web Search configuration could not be saved",
                )
            })?;
        if !saved {
            return Err(conflict());
        }
        Ok(config)
    }

    pub async fn validate_web_search_override(
        &self,
        config: &WebSearchConfig,
        previous_backend: Option<&WebSearchBackendDraft>,
    ) -> Result<(), WebSearchConfigError> {
        if config.backend.as_ref() != previous_backend
            && let Some(WebSearchBackendDraft::External { route_id: Some(id) }) =
                config.backend.as_ref()
        {
            let routes = self.host.models().await.map_err(|_| {
                WebSearchConfigError::new(
                    "WEB_SEARCH_CONFIG_UNAVAILABLE",
                    "Web Search Routes are unavailable",
                )
            })?;
            if !routes
                .iter()
                .any(|route| route.model_id == *id && route.is_web_search)
            {
                return Err(WebSearchConfigError::new(
                    "WEB_SEARCH_ROUTE_UNAVAILABLE",
                    "Web Search binding has an incompatible Route purpose",
                ));
            }
        }
        if config.enabled {
            self.validate_enabled_web_search(config).await?;
        }
        Ok(())
    }

    async fn validate_enabled_web_search(
        &self,
        config: &WebSearchConfig,
    ) -> Result<(), WebSearchConfigError> {
        let ResolvedWebSearchBackend::External { route_id } = resolve_enabled_config(config)
            .map_err(|error| {
                WebSearchConfigError::new("WEB_SEARCH_INVALID_CONFIG", error.message)
            })?;
        self.host
            .validate_external_route(&route_id)
            .await
            .map_err(|_| {
                WebSearchConfigError::new(
                    "WEB_SEARCH_ROUTE_UNAVAILABLE",
                    "External Search Route is unavailable or incompatible",
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WebSearchBackendDraft;
    use crate::host::SearchRoute;
    use std::collections::HashMap;
    use stravia_runtime_contract::{SettingsResult, SettingsStore};
    use tokio::sync::{Mutex, RwLock};

    #[derive(Default)]
    struct TestSettings {
        values: RwLock<HashMap<String, String>>,
    }

    #[async_trait::async_trait]
    impl SettingsStore for TestSettings {
        async fn get(&self, key: &str) -> SettingsResult<Option<String>> {
            Ok(self.values.read().await.get(key).cloned())
        }

        async fn compare_and_set(
            &self,
            key: &str,
            expected: Option<&str>,
            value: &str,
            companion: Option<(&str, Option<&str>)>,
        ) -> SettingsResult<bool> {
            assert!(companion.is_none());
            let mut values = self.values.write().await;
            if values.get(key).map(String::as_str) != expected {
                return Ok(false);
            }
            values.insert(key.into(), value.into());
            Ok(true)
        }
        async fn publish_revision(
            &self,
            _: &str,
            _: Option<&str>,
            _: &str,
            _: &[(&str, &str)],
        ) -> SettingsResult<bool> {
            unreachable!("搜索配置仅用单键 CAS 发布")
        }
        async fn get_or_insert(&self, _: &str, _: &str) -> SettingsResult<String> {
            unreachable!("读取搜索配置不会写入默认值")
        }
        async fn set(&self, key: &str, value: &str) -> SettingsResult<()> {
            self.values
                .write()
                .await
                .insert(key.to_string(), value.to_string());
            Ok(())
        }
    }

    #[tokio::test]
    async fn snapshot_cas_preserves_raw_text_and_rejects_stale_writes() {
        let settings = TestSettings::default();
        let store = SettingsWebSearchConfigStore::new(&settings);
        let raw = format!(
            "  {}",
            serde_json::to_string(&WebSearchConfig::default()).unwrap()
        );
        settings
            .set(crate::WEB_SEARCH_CONFIG_KEY, &raw)
            .await
            .unwrap();
        let (mut config, expected) = store.snapshot().await.unwrap();
        assert_eq!(expected.as_deref(), Some(raw.as_str()));
        config.revision += 1;
        assert!(
            store
                .save_if_current(expected.as_deref(), &config)
                .await
                .unwrap()
        );
        assert!(
            !store
                .save_if_current(expected.as_deref(), &WebSearchConfig::default())
                .await
                .unwrap()
        );
        assert_eq!(store.load().await.unwrap().revision, config.revision);
    }

    struct TestAdminHost {
        settings: Arc<TestSettings>,
        config_lock: Arc<Mutex<()>>,
        routes: Vec<SearchRoute>,
    }

    impl TestAdminHost {
        fn admin() -> SearchAdmin {
            SearchAdmin::new(Arc::new(Self {
                settings: Arc::new(TestSettings::default()),
                config_lock: Arc::new(Mutex::new(())),
                routes: Vec::new(),
            }))
        }
    }

    #[async_trait::async_trait]
    impl SearchAdminHost for TestAdminHost {
        fn settings(&self) -> &dyn SettingsStore {
            self.settings.as_ref()
        }

        fn config_lock(&self) -> Arc<Mutex<()>> {
            self.config_lock.clone()
        }

        async fn models(&self) -> Result<Vec<SearchRoute>, ()> {
            Ok(self.routes.clone())
        }

        async fn validate_external_route(&self, route_id: &str) -> Result<(), ()> {
            self.routes
                .iter()
                .any(|route| route.model_id == route_id && route.is_web_search && route.is_enabled)
                .then_some(())
                .ok_or(())
        }
    }

    #[tokio::test]
    async fn route_purpose_filters_and_invalid_binding_remains_recoverable() {
        let settings = Arc::new(TestSettings::default());
        let routes = vec![
            SearchRoute {
                id: "infer-key".into(),
                model_id: "infer".into(),
                display_name: "Inference".into(),
                is_enabled: true,
                is_web_search: false,
            },
            SearchRoute {
                id: "search-key".into(),
                model_id: "search".into(),
                display_name: "Search".into(),
                is_enabled: true,
                is_web_search: true,
            },
        ];
        let admin = SearchAdmin::new(Arc::new(TestAdminHost {
            settings: settings.clone(),
            config_lock: Arc::new(Mutex::new(())),
            routes,
        }));
        let mut config = WebSearchConfig {
            backend: Some(WebSearchBackendDraft::External {
                route_id: Some("infer".into()),
            }),
            ..Default::default()
        };
        assert_eq!(
            admin
                .update_web_search_config(config.clone())
                .await
                .unwrap_err()
                .code,
            "WEB_SEARCH_ROUTE_UNAVAILABLE"
        );

        // A stale binding may predate purpose enforcement; it can still be displayed and disabled.
        config.enabled = true;
        config.backend = Some(WebSearchBackendDraft::External {
            route_id: Some("missing".into()),
        });
        SettingsWebSearchConfigStore::new(settings.as_ref())
            .save(&config)
            .await
            .unwrap();
        let routes = admin.list_external_search_routes().await.unwrap();
        assert!(
            routes
                .iter()
                .any(|route| route.model_id == "search" && route.available)
        );
        assert!(
            routes
                .iter()
                .any(|route| route.model_id == "missing" && !route.available)
        );
        assert!(!routes.iter().any(|route| route.model_id == "infer"));
        config.enabled = false;
        let saved = admin
            .update_web_search_config(config.clone())
            .await
            .unwrap();
        assert_eq!(
            admin
                .update_web_search_config(config)
                .await
                .unwrap_err()
                .code,
            "WEB_SEARCH_CONFIG_CONFLICT"
        );
        let mut config = saved;
        config.backend = None;
        admin.update_web_search_config(config).await.unwrap();
    }

    #[tokio::test]
    async fn disabled_config_accepts_an_incomplete_binding_as_a_full_replacement() {
        let admin = TestAdminHost::admin();
        let current = admin.get_web_search_config().await.expect("current config");

        let updated = admin
            .update_web_search_config(WebSearchConfig {
                revision: current.revision,
                enabled: false,
                backend: Some(WebSearchBackendDraft::External { route_id: None }),
                updated_at: current.updated_at.clone(),
            })
            .await
            .expect("disabled incomplete config");

        assert_eq!(updated.revision, current.revision + 1);
        assert_eq!(admin.get_web_search_config().await.unwrap(), updated);
    }

    #[tokio::test]
    async fn enabled_config_rejects_incomplete_binding() {
        let admin = TestAdminHost::admin();
        let current = admin.get_web_search_config().await.expect("current config");
        let error = admin
            .update_web_search_config(WebSearchConfig {
                revision: current.revision,
                enabled: true,
                backend: None,
                updated_at: current.updated_at.clone(),
            })
            .await
            .expect_err("incomplete binding");
        assert_eq!(error.code, "WEB_SEARCH_INVALID_CONFIG");
    }
}
