use super::*;

pub struct GatewayBuilder {
    config: GatewayConfig,
    storage: Option<DynStorage>,
    hooks: Vec<Arc<dyn Hook>>,
    tools: Vec<Arc<dyn PlatformTool>>,
    dynamic_tool_loaders: Vec<Arc<dyn crate::hook::DynamicPlatformToolLoader>>,
    public_tools: Vec<Arc<dyn PublicTool>>,
    tool_catalog_provider: Option<Arc<dyn crate::public_tools::ToolCatalogProvider>>,
    agent_definitions: Vec<stravia_runtime_contract::agent::AgentDefinitionSpec>,
    web_provider_factories: Vec<Arc<dyn stravia_web_access::WebProviderFactory>>,
    public_read_fetch_policy_hook: Option<Arc<dyn crate::web_access::PublicReadFetchPolicyHook>>,
    policy_resolver: Option<Arc<dyn crate::policy::PolicyResolver>>,
    extension_factory: Option<Arc<dyn GatewayExtensionFactory>>,
    project_lifecycle_hook: Option<Arc<dyn crate::project::ProjectLifecycleHook>>,
    worker_delete_guard: Option<Arc<dyn stravia_worker::WorkerDeleteGuard>>,
    maintenance_sweep_hook: Option<Arc<dyn stravia_worker::MaintenanceSweepHook>>,
    worker_entitlement_provider: Option<Arc<dyn stravia_worker::WorkerEntitlementProvider>>,
    worker_admission_policy: Option<Arc<dyn stravia_worker::WorkerAdmissionPolicy>>,
    worker_extension_handlers: Vec<Arc<dyn stravia_worker::WorkerExtensionHandler>>,
    worker_engine_upstream_source: Option<Arc<dyn stravia_worker::WorkerEngineUpstreamSource>>,
    media_preprocessor_backend: Option<Arc<dyn stravia_media::MediaPreprocessorBackend>>,
    worker_control_plane_config: Option<stravia_worker::WorkerControlPlaneConfig>,
    admin_runtime: Option<Arc<dyn crate::admin_seam::AdminRuntimeSeam>>,
}

impl GatewayBuilder {
    pub fn new(config: GatewayConfig) -> Self {
        crate::content_store::install_native_sha256();
        Self {
            config,
            storage: None,
            hooks: Vec::new(),
            tools: Vec::new(),
            dynamic_tool_loaders: Vec::new(),
            public_tools: Vec::new(),
            tool_catalog_provider: None,
            agent_definitions: Vec::new(),
            web_provider_factories: Vec::new(),
            public_read_fetch_policy_hook: None,
            policy_resolver: None,
            extension_factory: None,
            project_lifecycle_hook: None,
            worker_delete_guard: None,
            maintenance_sweep_hook: None,
            worker_entitlement_provider: None,
            worker_admission_policy: None,
            worker_extension_handlers: Vec::new(),
            worker_engine_upstream_source: None,
            media_preprocessor_backend: None,
            worker_control_plane_config: None,
            admin_runtime: None,
        }
    }

    pub fn storage(mut self, storage: DynStorage) -> Self {
        self.storage = Some(storage);
        self
    }

    pub fn hook(mut self, hook: Arc<dyn Hook>) -> Self {
        self.hooks.push(hook);
        self
    }

    pub fn platform_tool(mut self, tool: Arc<dyn PlatformTool>) -> Self {
        self.tools.push(tool);
        self
    }

    pub fn dynamic_tool_loader(
        mut self,
        loader: Arc<dyn crate::hook::DynamicPlatformToolLoader>,
    ) -> Self {
        self.dynamic_tool_loaders.push(loader);
        self
    }

    /// 注册公开工具。启动时拒绝重复名称或无效 schema；Agent 仍需显式装配工具版本。
    pub fn public_tool(mut self, tool: Arc<dyn PublicTool>) -> Self {
        self.public_tools.push(tool);
        self
    }

    /// 替换默认目录的作用域授权、发现和调用策略，优先于宿主扩展工厂。
    pub fn tool_catalog_provider(
        mut self,
        provider: Arc<dyn crate::public_tools::ToolCatalogProvider>,
    ) -> Self {
        self.tool_catalog_provider = Some(provider);
        self
    }

    pub fn extension_factory(mut self, factory: Arc<dyn GatewayExtensionFactory>) -> Self {
        self.extension_factory = Some(factory);
        self
    }

    pub fn agent_definition(
        mut self,
        definition: stravia_runtime_contract::agent::AgentDefinitionSpec,
    ) -> Self {
        self.agent_definitions.push(definition);
        self
    }

    /// Register an external [`stravia_web_access::WebProviderFactory`] for Search/Fetch providers.
    pub fn web_provider_factory(
        mut self,
        factory: Arc<dyn stravia_web_access::WebProviderFactory>,
    ) -> Self {
        self.web_provider_factories.push(factory);
        self
    }

    /// Install an optional pre-Stage-1 routing hook for standard public webpage reads.
    pub fn public_read_fetch_policy_hook(
        mut self,
        hook: Arc<dyn crate::web_access::PublicReadFetchPolicyHook>,
    ) -> Self {
        self.public_read_fetch_policy_hook = Some(hook);
        self
    }

    /// Install an external [`crate::policy::PolicyResolver`] enforced fail-closed
    /// across inference and platform capability gates.
    pub fn policy_resolver(mut self, resolver: Arc<dyn crate::policy::PolicyResolver>) -> Self {
        self.policy_resolver = Some(resolver);
        self
    }

    pub fn project_lifecycle_hook(
        mut self,
        hook: Arc<dyn crate::project::ProjectLifecycleHook>,
    ) -> Self {
        self.project_lifecycle_hook = Some(hook);
        self
    }

    pub fn worker_delete_guard(
        mut self,
        guard: Arc<dyn stravia_worker::WorkerDeleteGuard>,
    ) -> Self {
        self.worker_delete_guard = Some(guard);
        self
    }

    pub fn media_preprocessor_backend(
        mut self,
        backend: Arc<dyn stravia_media::MediaPreprocessorBackend>,
    ) -> Self {
        self.media_preprocessor_backend = Some(backend);
        self
    }

    pub fn maintenance_sweep_hook(
        mut self,
        hook: Arc<dyn stravia_worker::MaintenanceSweepHook>,
    ) -> Self {
        self.maintenance_sweep_hook = Some(hook);
        self
    }

    pub fn worker_entitlement_provider(
        mut self,
        provider: Arc<dyn stravia_worker::WorkerEntitlementProvider>,
    ) -> Self {
        self.worker_entitlement_provider = Some(provider);
        self
    }

    pub fn worker_admission_policy(
        mut self,
        policy: Arc<dyn stravia_worker::WorkerAdmissionPolicy>,
    ) -> Self {
        self.worker_admission_policy = Some(policy);
        self
    }

    pub fn worker_extension_handler(
        mut self,
        handler: Arc<dyn stravia_worker::WorkerExtensionHandler>,
    ) -> Self {
        self.worker_extension_handlers.push(handler);
        self
    }

    pub fn worker_engine_upstream_source(
        mut self,
        source: Arc<dyn stravia_worker::WorkerEngineUpstreamSource>,
    ) -> Self {
        self.worker_engine_upstream_source = Some(source);
        self
    }

    pub fn worker_control_plane_config(
        mut self,
        config: stravia_worker::WorkerControlPlaneConfig,
    ) -> Self {
        self.worker_control_plane_config = Some(config);
        self
    }

    pub fn admin_runtime(mut self, runtime: Arc<dyn crate::admin_seam::AdminRuntimeSeam>) -> Self {
        self.admin_runtime = Some(runtime);
        self
    }

    pub async fn build(self) -> anyhow::Result<Gateway> {
        let Self {
            config,
            storage,
            mut hooks,
            mut tools,
            mut dynamic_tool_loaders,
            mut public_tools,
            mut tool_catalog_provider,
            mut agent_definitions,
            mut web_provider_factories,
            mut public_read_fetch_policy_hook,
            mut policy_resolver,
            extension_factory,
            mut project_lifecycle_hook,
            mut worker_delete_guard,
            mut maintenance_sweep_hook,
            mut worker_entitlement_provider,
            mut worker_admission_policy,
            mut worker_extension_handlers,
            mut worker_engine_upstream_source,
            mut media_preprocessor_backend,
            worker_control_plane_config,
            admin_runtime,
        } = self;
        let mut gateway = if let Some(storage) = storage {
            Gateway::from_storage_with_admin(config, storage, admin_runtime).await?
        } else {
            let mut prepared = Gateway::prepare(config).await?;
            if let Some(runtime) = admin_runtime {
                prepared = prepared.admin_runtime(runtime);
            }
            prepared.start().await?
        };
        if let Some(factory) = extension_factory {
            let ext = factory.build_extensions(&gateway.background_clone());
            hooks.extend(ext.hooks);
            tools.extend(ext.platform_tools);
            dynamic_tool_loaders.extend(ext.dynamic_tool_loaders);
            public_tools.extend(ext.public_tools);
            agent_definitions.extend(ext.agent_definitions);
            web_provider_factories.extend(ext.web_provider_factories);
            if public_read_fetch_policy_hook.is_none() {
                public_read_fetch_policy_hook = ext.public_read_fetch_policy_hook;
            }
            if tool_catalog_provider.is_none() {
                tool_catalog_provider = ext.tool_catalog_provider;
            }
            if policy_resolver.is_none() {
                policy_resolver = ext.policy_resolver;
            }
            if project_lifecycle_hook.is_none() {
                project_lifecycle_hook = ext.project_lifecycle_hook;
            }
            if worker_delete_guard.is_none() {
                worker_delete_guard = ext.worker_delete_guard;
            }
            if maintenance_sweep_hook.is_none() {
                maintenance_sweep_hook = ext.maintenance_sweep_hook;
            }
            if worker_entitlement_provider.is_none() {
                worker_entitlement_provider = ext.worker_entitlement_provider;
            }
            if worker_admission_policy.is_none() {
                worker_admission_policy = ext.worker_admission_policy;
            }
            worker_extension_handlers.extend(ext.worker_extension_handlers);
            if worker_engine_upstream_source.is_none() {
                worker_engine_upstream_source = ext.worker_engine_upstream_source;
            }
            if media_preprocessor_backend.is_none() {
                media_preprocessor_backend = ext.media_preprocessor_backend;
            }
        }
        let mut registry = stravia_web_access::WebProviderRegistry::new();
        for factory in web_provider_factories {
            registry.register(factory).map_err(anyhow::Error::msg)?;
        }
        gateway.web_provider_registry = Arc::new(registry);
        if let Some(hook) = public_read_fetch_policy_hook {
            *gateway.public_read_fetch_policy_hook.write() = Some(hook);
        }
        if let Some(resolver) = policy_resolver {
            gateway.policy_resolver = resolver;
        }
        if let Some(provider) = tool_catalog_provider {
            gateway.tool_catalog_provider = provider;
        }
        if let Some(hook) = project_lifecycle_hook {
            *gateway.project_lifecycle_hook.write() = hook;
        }
        if let Some(guard) = worker_delete_guard {
            *gateway.worker_delete_guard.write() = guard;
        }
        if let Some(backend) = media_preprocessor_backend {
            *gateway.media_preprocessor_backend.write() = backend;
        }
        if let Some(hook) = maintenance_sweep_hook {
            *gateway.maintenance_sweep_hook.write() = hook;
        }
        if let Some(provider) = worker_entitlement_provider {
            *gateway.worker_entitlement_provider.write() = provider;
        }
        if let Some(policy) = worker_admission_policy {
            *gateway.worker_admission_policy.write() = policy;
        }
        if !worker_extension_handlers.is_empty() {
            *gateway.worker_extension_registry.write() =
                stravia_worker::WorkerExtensionRegistry::new(worker_extension_handlers)?;
        }
        if let Some(source) = worker_engine_upstream_source {
            *gateway.worker_engine_upstream_source.write() = source;
        }
        if let Some(control_config) = worker_control_plane_config {
            gateway.worker_connection_registry =
                Arc::new(stravia_worker::InMemoryWorkerConnectionRegistry::new(
                    Arc::clone(&gateway.storage) as stravia_worker::DynWorkerStorage,
                    Arc::clone(&gateway.instance_id),
                    stravia_worker::WorkerControlSeams {
                        admission_policy: Arc::clone(&gateway.worker_admission_policy),
                        entitlement_provider: Arc::clone(&gateway.worker_entitlement_provider),
                        extension_registry: Arc::clone(&gateway.worker_extension_registry),
                    },
                    control_config,
                ));
            let scheduler = Arc::new(stravia_worker::WorkerDownloadScheduler::new(
                Arc::clone(&gateway.storage) as stravia_worker::DynWorkerStorage,
                Arc::clone(&gateway.worker_connection_registry),
            ));
            gateway.worker_download_scheduler = Arc::clone(&scheduler);
            let cancel = gateway.lifecycle.cancellation.clone();
            gateway.lifecycle.spawn(async move {
                scheduler.run_event_loop(cancel).await;
            });
        }
        gateway.generation_chains = generation_chain::GenerationChain::from_turn_chain(
            Arc::clone(&gateway.turn_chains),
            gateway.artifact_store.clone(),
            gateway.runtime_cache.clone(),
            gateway.retention.clone(),
        )
        .with_history_markers(Arc::clone(&gateway.history_markers))
        .with_redaction_references()
        .with_prompt_admissions(gateway.storage.prompt_admissions())
        .with_atomic_state(gateway.storage.vendor_plugins().clone())
        .with_compaction(gateway.compaction.clone());
        gateway.install_model_turn();
        configure_gateway_extensions(
            &mut gateway,
            hooks,
            tools,
            dynamic_tool_loaders,
            public_tools,
            agent_definitions,
        )
        .await?;
        Ok(gateway)
    }
}
