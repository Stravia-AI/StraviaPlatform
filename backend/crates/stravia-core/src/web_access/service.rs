use super::engine::*;
use super::*;

#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq, Eq)]
pub struct WebAccessAvailability {
    pub search: bool,
    pub fetch: bool,
}

#[derive(Clone)]
pub(super) struct WebAccessRunSnapshot {
    api_key_id: String,
    engine: WebAccessEngine,
}

#[derive(Clone)]
struct FetchProxyRunSnapshot {
    api_key_id: String,
    proxy: Result<crate::outbound_proxy::ResolvedOutboundProxy, String>,
}

#[derive(Clone, Default)]
pub(crate) struct WebAccessRunSnapshotStore {
    snapshots: Arc<parking_lot::Mutex<HashMap<String, WebAccessRunSnapshot>>>,
    fetch_proxies: Arc<parking_lot::Mutex<HashMap<String, FetchProxyRunSnapshot>>>,
}

impl WebAccessRunSnapshotStore {
    fn insert(&self, run_id: String, snapshot: WebAccessRunSnapshot) {
        self.snapshots.lock().insert(run_id, snapshot);
    }

    fn get(&self, run_id: &str) -> Option<WebAccessRunSnapshot> {
        self.snapshots.lock().get(run_id).cloned()
    }

    fn insert_fetch_proxy(&self, run_id: String, snapshot: FetchProxyRunSnapshot) {
        self.fetch_proxies.lock().insert(run_id, snapshot);
    }

    fn get_fetch_proxy(&self, run_id: &str) -> Option<FetchProxyRunSnapshot> {
        self.fetch_proxies.lock().get(run_id).cloned()
    }

    fn remove(&self, run_id: &str) {
        self.snapshots.lock().remove(run_id);
        self.fetch_proxies.lock().remove(run_id);
    }
}

#[derive(Clone)]
pub struct WebAccessService {
    gateway: crate::Gateway,
}

impl WebAccessService {
    pub(crate) fn new(gateway: crate::Gateway) -> Self {
        Self { gateway }
    }

    pub async fn settings(&self) -> anyhow::Result<WebAccessSettings> {
        let Some(store) = self.gateway.storage.web_providers() else {
            return Ok(WebAccessSettings::default());
        };
        store.load_settings().await
    }

    pub(crate) async fn capture_run_snapshot(
        &self,
        run_id: &str,
        api_key_id: &str,
    ) -> anyhow::Result<WebAccessAvailability> {
        match tokio::time::timeout(
            WEB_ACCESS_DEADLINE,
            self.capture_run_snapshot_inner(run_id, api_key_id),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => {
                self.release_run_snapshot(run_id);
                Err(anyhow::anyhow!("Web Access snapshot deadline exceeded"))
            }
        }
    }

    async fn capture_run_snapshot_inner(
        &self,
        run_id: &str,
        api_key_id: &str,
    ) -> anyhow::Result<WebAccessAvailability> {
        let (settings, providers, permissions) = self
            .runtime_config(api_key_id)
            .await
            .map_err(anyhow::Error::new)?;
        if !permissions.api_key_enabled {
            self.release_run_snapshot(run_id);
            return Ok(WebAccessAvailability::default());
        }
        let engine = self
            .engine(&settings, &providers)
            .await
            .map_err(anyhow::Error::new)?;
        let fetch_proxy = self.resolve_fetch_proxy_from_settings(&settings).await;
        self.gateway.web_access_run_snapshots.insert_fetch_proxy(
            run_id.to_string(),
            FetchProxyRunSnapshot {
                api_key_id: api_key_id.to_string(),
                proxy: fetch_proxy,
            },
        );
        let availability = WebAccessAvailability {
            search: engine.has_search_providers(),
            fetch: engine.has_fetch_providers(),
        };
        if availability.search || availability.fetch {
            self.gateway.web_access_run_snapshots.insert(
                run_id.to_string(),
                WebAccessRunSnapshot {
                    api_key_id: api_key_id.to_string(),
                    engine,
                },
            );
        } else {
            self.gateway
                .web_access_run_snapshots
                .snapshots
                .lock()
                .remove(run_id);
        }
        Ok(availability)
    }

    pub(crate) fn release_run_snapshot(&self, run_id: &str) {
        self.gateway.web_access_run_snapshots.remove(run_id);
    }

    pub(crate) async fn resolve_fetch_proxy(
        &self,
    ) -> Result<Arc<dyn stravia_web_access::fetch::resource::FetchProxyResolver>, String> {
        let settings = self.settings().await.map_err(|error| error.to_string())?;
        let resolved = self.resolve_fetch_proxy_from_settings(&settings).await?;
        resolved.fetch_proxy_resolver()
    }

    pub(crate) async fn fetch_proxy_resolver_in_run(
        &self,
        run_id: Option<&str>,
        api_key_id: &str,
    ) -> Result<Arc<dyn stravia_web_access::fetch::resource::FetchProxyResolver>, String> {
        if let Some(run_id) = run_id
            && let Some(snapshot) = self
                .gateway
                .web_access_run_snapshots
                .get_fetch_proxy(run_id)
                .filter(|snapshot| snapshot.api_key_id == api_key_id)
        {
            return snapshot.proxy?.fetch_proxy_resolver();
        }
        self.resolve_fetch_proxy().await
    }

    async fn resolve_fetch_proxy_from_settings(
        &self,
        settings: &WebAccessSettings,
    ) -> Result<crate::outbound_proxy::ResolvedOutboundProxy, String> {
        let selection = crate::outbound_proxy::ProxySelection::parse(&settings.fetch_proxy_mode)
            .map_err(|error| error.to_string())?;
        crate::outbound_proxy::ResolvedOutboundProxy::resolve_from_store(
            &selection,
            self.gateway.storage.settings(),
            self.gateway.config.system_proxy_source,
        )
        .await
        .map_err(|error| error.to_string())
    }

    pub(crate) fn has_fetch_providers_in_run(&self, run_id: &str, api_key_id: &str) -> bool {
        self.run_snapshot(run_id, api_key_id)
            .is_ok_and(|snapshot| snapshot.engine.has_fetch_providers())
    }

    pub(super) async fn search_in_run(
        &self,
        run_id: &str,
        api_key_id: &str,
        request: SearchRequest,
    ) -> Result<SearchResponse, WebAccessError> {
        let snapshot = self.run_snapshot(run_id, api_key_id)?;
        snapshot.engine.search(request).await
    }

    #[cfg(test)]
    pub(crate) async fn fetch_in_run(
        &self,
        run_id: &str,
        api_key_id: &str,
        request: FetchRequest,
    ) -> Result<FetchExecutionReport, WebAccessError> {
        self.fetch_in_run_with_context(
            run_id,
            api_key_id,
            request,
            FetchExecutionContext::default(),
        )
        .await
    }

    pub(crate) async fn fetch_in_run_with_context(
        &self,
        run_id: &str,
        api_key_id: &str,
        request: FetchRequest,
        mut context: FetchExecutionContext,
    ) -> Result<FetchExecutionReport, WebAccessError> {
        let snapshot = self.run_snapshot(run_id, api_key_id)?;
        context.api_key_id = Some(api_key_id.to_owned());
        snapshot.engine.fetch_with_context(request, &context).await
    }

    pub(super) fn run_snapshot(
        &self,
        run_id: &str,
        api_key_id: &str,
    ) -> Result<WebAccessRunSnapshot, WebAccessError> {
        self.gateway
            .web_access_run_snapshots
            .get(run_id)
            .filter(|snapshot| snapshot.api_key_id == api_key_id)
            .ok_or_else(|| {
                WebAccessError::from_code(
                    WebAccessErrorCode::Unavailable,
                    "Web Access runtime snapshot is unavailable",
                )
            })
    }

    pub(crate) async fn test_provider(&self, provider: WebProvider) -> Result<(), WebAccessError> {
        tokio::time::timeout(WEB_ACCESS_DEADLINE, self.test_provider_inner(provider))
            .await
            .map_err(|_| {
                WebAccessError::from_code(
                    WebAccessErrorCode::Timeout,
                    "Web Provider connectivity test deadline exceeded",
                )
            })?
    }

    async fn test_provider_inner(&self, provider: WebProvider) -> Result<(), WebAccessError> {
        let proxy_settings = self.proxy_settings_snapshot().await?;
        let factory = self
            .gateway
            .web_provider_registry()
            .get(&provider.kind)
            .ok_or_else(|| {
                WebAccessError::from_code(
                    WebAccessErrorCode::Unsupported,
                    format!(
                        "Web Provider kind '{}' is not registered in this build",
                        provider.kind
                    ),
                )
            })?;
        if !factory.is_available().await {
            let (_, reason) = factory.unavailable_reason();
            return Err(WebAccessError::from_code(
                WebAccessErrorCode::Unavailable,
                reason,
            ));
        }
        let adapter = self.build_adapter(factory.as_ref(), &provider, &proxy_settings)?;
        if adapter.supports_search() {
            adapter
                .search(&SearchRequest {
                    query: "Stravia connectivity test".into(),
                    max_results: 1,
                    allowed_domains: vec![],
                })
                .await
                .map_err(|failure| WebAccessError::from_code(failure.code, failure.message))?;
        }
        if adapter.supports_fetch() {
            let test_url = "https://example.com/";
            let response = adapter
                .fetch(&FetchRequest {
                    urls: vec![test_url.into()],
                    max_characters: 1_000,
                })
                .await
                .map_err(|failure| WebAccessError::from_code(failure.code, failure.message))?;
            let valid = response.result.len() == 1
                && response.result[0].url == test_url
                && response.result[0].status == FetchStatus::Success;
            if !valid {
                return Err(WebAccessError::from_code(
                    WebAccessErrorCode::Unavailable,
                    "Web Provider Fetch connectivity test returned an invalid result",
                ));
            }
        }
        Ok(())
    }

    async fn runtime_config(&self, api_key_id: &str) -> Result<RuntimeConfig, WebAccessError> {
        let Some(store) = self.gateway.storage.web_providers() else {
            return Ok((
                WebAccessSettings::default(),
                std::collections::HashMap::new(),
                WebAccessApiKeyPermissions::default(),
            ));
        };
        let config = store.load_runtime_config(api_key_id).await.map_err(|_| {
            WebAccessError::from_code(
                WebAccessErrorCode::Unavailable,
                "Web Access configuration is unavailable",
            )
        })?;
        Ok((
            config.settings,
            config
                .web_providers
                .into_iter()
                .map(|provider| (provider.id.clone(), provider))
                .collect(),
            config.api_key_permissions,
        ))
    }

    async fn engine(
        &self,
        settings: &WebAccessSettings,
        records: &std::collections::HashMap<String, WebProvider>,
    ) -> Result<WebAccessEngine, WebAccessError> {
        let proxy_settings = self.proxy_settings_snapshot().await?;
        let search = self
            .ordered_adapters(&settings.search_provider_ids, records, &proxy_settings)
            .await;
        let fetch = self
            .ordered_adapters(&settings.fetch_provider_ids, records, &proxy_settings)
            .await;
        Ok(WebAccessEngine::new(search, fetch))
    }

    async fn ordered_adapters(
        &self,
        ids: &[String],
        records: &std::collections::HashMap<String, WebProvider>,
        proxy_settings: &crate::outbound_proxy::OutboundProxySettings,
    ) -> Vec<Arc<dyn WebProviderAdapter>> {
        let registry = self.gateway.web_provider_registry();
        let mut adapters = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(provider) = records.get(id) else {
                continue;
            };
            let Some(factory) = registry.get(&provider.kind) else {
                tracing::debug!(
                    web_provider_id = %provider.id,
                    kind = %provider.kind,
                    "skipping unregistered Web Provider kind"
                );
                continue;
            };
            if !factory.is_available().await {
                continue;
            }
            let capabilities = factory.descriptor().capabilities;
            match self.build_adapter(factory.as_ref(), provider, proxy_settings) {
                Ok(adapter) => adapters.push(adapter),
                Err(error) => adapters.push(Arc::new(UnavailableAdapter {
                    id: provider.id.clone(),
                    kind: provider.kind.clone(),
                    search: capabilities.search,
                    fetch: capabilities.fetch,
                    error,
                })),
            }
        }
        adapters
    }

    fn build_adapter(
        &self,
        factory: &dyn stravia_web_access::WebProviderFactory,
        provider: &WebProvider,
        proxy_settings: &crate::outbound_proxy::OutboundProxySettings,
    ) -> Result<Arc<dyn WebProviderAdapter>, WebAccessError> {
        let selection = crate::outbound_proxy::ProxySelection::parse(&provider.proxy_mode)
            .map_err(|_| unavailable_proxy_configuration())?;
        let resolved = crate::outbound_proxy::ResolvedOutboundProxy::resolve(
            &selection,
            proxy_settings,
            self.gateway.config.system_proxy_source,
        )
        .map_err(|_| unavailable_proxy_configuration())?;
        let outbound = resolved.web_access_mode();
        let config = stravia_web_access::WebProviderConfig {
            id: provider.id.clone(),
            name: provider.name.clone(),
            kind: provider.kind.clone(),
            api_key: provider.api_key.clone(),
            use_proxy: !matches!(selection, crate::outbound_proxy::ProxySelection::None),
            config_json: provider.config_json.as_ref().map(|value| value.0.clone()),
        };
        factory.build(&config, outbound).map_err(provider_failure)
    }

    async fn proxy_settings_snapshot(
        &self,
    ) -> Result<crate::outbound_proxy::OutboundProxySettings, WebAccessError> {
        crate::outbound_proxy::OutboundProxySettings::load(self.gateway.storage.settings())
            .await
            .map_err(|_| {
                WebAccessError::from_code(
                    WebAccessErrorCode::Unavailable,
                    "Gateway proxy configuration is unavailable",
                )
            })
    }
}

fn provider_failure(failure: ProviderFailure) -> WebAccessError {
    WebAccessError::from_code(failure.code, failure.message)
}

fn unavailable_proxy_configuration() -> WebAccessError {
    WebAccessError::from_code(
        WebAccessErrorCode::Unavailable,
        "Web Provider proxy is enabled but Gateway outbound_proxy URL is empty or invalid",
    )
}

struct UnavailableAdapter {
    id: String,
    kind: String,
    search: bool,
    fetch: bool,
    error: WebAccessError,
}

#[async_trait::async_trait]
impl WebProviderAdapter for UnavailableAdapter {
    fn provider_id(&self) -> &str {
        &self.id
    }

    fn provider_kind(&self) -> Option<&str> {
        Some(&self.kind)
    }

    fn supports_search(&self) -> bool {
        self.search
    }

    fn supports_fetch(&self) -> bool {
        self.fetch
    }

    async fn search(
        &self,
        _request: &SearchRequest,
    ) -> Result<AdapterSuccess<SearchResponse>, ProviderFailure> {
        Err(ProviderFailure::new(
            self.error.code,
            self.error.message.clone(),
        ))
    }

    async fn fetch(
        &self,
        _request: &FetchRequest,
    ) -> Result<AdapterSuccess<Vec<FetchResult>>, ProviderFailure> {
        Err(ProviderFailure::new(
            self.error.code,
            self.error.message.clone(),
        ))
    }
}
