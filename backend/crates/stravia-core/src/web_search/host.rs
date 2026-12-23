use async_trait::async_trait;
use std::sync::Arc;
use stravia_runtime_contract::Principal;
use stravia_web_search::{
    SettingsWebSearchConfigStore, WebSearchConfig, WebSearchConfigStore, WebSearchError,
    WebSearchRunner, host::*,
};

pub struct SearchHost(pub crate::Gateway);
pub(crate) struct SearchSettings(pub(crate) crate::storage::DynStorage);
#[async_trait]
impl SearchSettingsHost for SearchSettings {
    async fn get(&self, key: &str) -> Result<Option<String>, WebSearchError> {
        self.0.settings().get(key).await.map_err(|_| {
            WebSearchError::new(
                "config_unavailable",
                "Web Search configuration is unavailable",
            )
        })
    }
    async fn compare_and_set(
        &self,
        key: &str,
        expected: Option<&str>,
        value: &str,
    ) -> Result<bool, WebSearchError> {
        self.0
            .settings()
            .compare_and_set(key, expected, value, None)
            .await
            .map_err(|_| {
                WebSearchError::new(
                    "config_unavailable",
                    "Web Search configuration could not be saved",
                )
            })
    }
    async fn set(&self, key: &str, value: &str) -> Result<(), WebSearchError> {
        self.0.settings().set(key, value).await.map_err(|_| {
            WebSearchError::new(
                "config_unavailable",
                "Web Search configuration could not be saved",
            )
        })
    }
}
#[async_trait]
impl PublicSearchHost for SearchHost {
    async fn authorize(&self, principal: &Principal) -> Option<SearchAccess> {
        if principal.cli_identity().is_some() {
            self.0
                .authorize_capability(principal, crate::policy::PolicyCapability::WebSearch)
                .await
                .ok()?;
            return Some(SearchAccess {
                transparent_injection_enabled: false,
            });
        }
        self.0
            .authorize_capability_injections(principal, crate::policy::PolicyCapability::WebSearch)
            .await
            .ok()
            .map(|access| SearchAccess {
                transparent_injection_enabled: access.enabled,
            })
    }
    async fn runner_ready(&self) -> bool {
        self.0.web_search_runner_state.read().await.is_some()
    }
    async fn config(&self) -> Result<WebSearchConfig, WebSearchError> {
        SettingsWebSearchConfigStore::new(Arc::new(SearchSettings(self.0.storage.clone())))
            .load()
            .await
    }
    async fn config_for_principal(
        &self,
        principal: &Principal,
    ) -> Result<WebSearchConfig, WebSearchError> {
        self.0
            .effective_project_config()
            .resolve_web_search_for_principal(principal)
            .await
    }
    async fn runner(&self) -> Result<WebSearchRunner, WebSearchError> {
        self.0
            .web_search_runner()
            .await
            .map_err(|_| WebSearchError::new("web_search_unavailable", "Web Search is unavailable"))
    }
}

pub(crate) struct ProjectWebSearchConfigStore(pub(crate) crate::Gateway);

#[async_trait]
impl WebSearchConfigStore for ProjectWebSearchConfigStore {
    async fn load(&self) -> Result<WebSearchConfig, WebSearchError> {
        SettingsWebSearchConfigStore::new(Arc::new(SearchSettings(self.0.storage.clone())))
            .load()
            .await
    }

    async fn load_for_principal(
        &self,
        principal: &Principal,
    ) -> Result<WebSearchConfig, WebSearchError> {
        self.0
            .effective_project_config()
            .resolve_web_search_for_principal(principal)
            .await
    }
}
#[async_trait]
impl ExternalSearchHost for SearchHost {
    async fn execute_external_search(
        &self,
        principal: &Principal,
        route_id: &str,
        request: stravia_vendor_sdk::SearchRequest,
        cancellation: stravia_runtime_contract::CancellationToken,
        deadline: std::time::Instant,
    ) -> Result<ExternalSearchExecution, WebSearchError> {
        let route = self
            .0
            .storage
            .routes()
            .get(route_id)
            .await
            .map_err(|_| {
                external_error("route_unavailable", "External Search Route is unavailable")
            })?
            .ok_or_else(|| {
                external_error("route_unavailable", "External Search Route is unavailable")
            })?;
        if route.purpose != Some(crate::db::models::RoutePurpose::WebSearch) {
            return Err(external_error(
                "route_unavailable",
                "External Search Route is incompatible",
            ));
        }
        let mut context = crate::plugin::VendorCallContext::new(
            cancellation.clone(),
            stravia_runtime_contract::Deadline::fixed(deadline),
        );
        context.observer = crate::interaction_observation::scope::current();
        let execution = self
            .0
            .execute_vendor_route(
                principal,
                &route,
                crate::plugin::VendorRequest::Search(request),
                context,
            )
            .await
            .map_err(external_execution_error)?;
        let guard = execution
            .publication
            .write_fence()
            .await
            .map_err(|_| external_publication_error(&cancellation, deadline))?;
        let stravia_vendor_sdk::OperationOutput::Search(response) = execution.output else {
            return Err(external_error(
                "invalid_report",
                "External Search Vendor returned an invalid result",
            ));
        };
        Ok(ExternalSearchExecution {
            response,
            publication: SearchPublicationGuard::new(Box::new(guard)),
            provider_id: execution.provider_id,
            upstream_model: execution.upstream_model,
            target_id: execution.target_id,
        })
    }
}

fn external_execution_error(error: anyhow::Error) -> WebSearchError {
    match error.downcast_ref::<stravia_vendor_runtime::RuntimeError>() {
        Some(stravia_vendor_runtime::RuntimeError::Cancelled)
        | Some(stravia_vendor_runtime::RuntimeError::Plugin {
            kind: stravia_vendor_sdk::ErrorKind::Cancelled,
            ..
        }) => external_error("cancelled", "External Search was cancelled"),
        Some(stravia_vendor_runtime::RuntimeError::DeadlineExceeded)
        | Some(stravia_vendor_runtime::RuntimeError::Plugin {
            kind: stravia_vendor_sdk::ErrorKind::DeadlineExceeded,
            ..
        }) => external_error("deadline_exceeded", "External Search deadline exceeded"),
        _ => external_error("upstream_failed", "External Search execution failed"),
    }
}

fn external_publication_error(
    cancellation: &stravia_runtime_contract::CancellationToken,
    deadline: std::time::Instant,
) -> WebSearchError {
    if std::time::Instant::now() >= deadline {
        external_error("deadline_exceeded", "External Search deadline exceeded")
    } else if cancellation.is_cancelled() {
        external_error("cancelled", "External Search was cancelled")
    } else {
        external_error(
            "cancelled",
            "External Search result can no longer be published",
        )
    }
}

fn external_error(code: &'static str, message: &'static str) -> WebSearchError {
    WebSearchError::backend(
        stravia_web_search::WebSearchBackendKind::External,
        code,
        message,
    )
}
#[async_trait]
impl SearchAdminHost for SearchHost {
    fn settings(&self) -> Arc<dyn SearchSettingsHost> {
        Arc::new(SearchSettings(self.0.storage.clone()))
    }
    fn config_lock(&self) -> Arc<tokio::sync::Mutex<()>> {
        self.0.route_media_mutation.clone()
    }
    async fn models(&self) -> Result<Vec<SearchRoute>, ()> {
        self.0
            .list_models()
            .await
            .map(|models| {
                models
                    .into_iter()
                    .map(|model| {
                        let display_name = model.effective_display_name().to_owned();
                        SearchRoute {
                            id: model.id.into(),
                            model_id: model.model_id.into(),
                            display_name,
                            is_enabled: model.is_enabled,
                            is_web_search: model.purpose
                                == Some(crate::db::models::RoutePurpose::WebSearch),
                        }
                    })
                    .collect()
            })
            .map_err(|_| ())
    }
    async fn validate_external_route(&self, route_id: &str) -> Result<(), ()> {
        let route = self
            .0
            .storage
            .routes()
            .get(route_id)
            .await
            .map_err(|_| ())?
            .ok_or(())?;
        if route.purpose != Some(crate::db::models::RoutePurpose::WebSearch) {
            return Err(());
        }
        self.0
            .validate_vendor_route_capability(&route, stravia_vendor_sdk::Capability::Search)
            .await
            .map_err(|_| ())
    }
}
