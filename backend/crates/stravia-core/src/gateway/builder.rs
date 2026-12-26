use super::*;

pub struct GatewayBuilder {
    config: GatewayConfig,
    storage: Option<DynStorage>,
    host_migrations: Option<Arc<dyn migrations::HostMigrations>>,
    setup: ExtensionSetup,
    admin_runtime: Option<Arc<dyn crate::admin_seam::AdminRuntimeSeam>>,
}

#[derive(Default)]
pub(super) struct ExtensionSetup {
    pub factory: Option<Arc<dyn GatewayExtensionFactory>>,
    pub control_config: Option<stravia_worker::WorkerControlPlaneConfig>,
    extensions: GatewayExtensions,
}

impl ExtensionSetup {
    pub(super) fn with_factory(factory: Option<Arc<dyn GatewayExtensionFactory>>) -> Self {
        Self {
            factory,
            ..Default::default()
        }
    }

    // 显式传入的单值项优先；列表保持 Builder 在前、工厂在后的注册顺序。
    pub(super) async fn resolve(self, gateway: &Gateway) -> anyhow::Result<GatewayExtensions> {
        let mut ext = self.extensions;
        if let Some(factory) = self.factory {
            let host = gateway.host_extensions(factory.as_ref()).await?;
            ext.hooks.extend(host.hooks);
            ext.platform_tools.extend(host.platform_tools);
            ext.dynamic_tool_loaders.extend(host.dynamic_tool_loaders);
            ext.public_tools.extend(host.public_tools);
            ext.agent_definitions.extend(host.agent_definitions);
            ext.web_provider_factories
                .extend(host.web_provider_factories);
            ext.worker_extension_handlers
                .extend(host.worker_extension_handlers);
            ext.resource_lifecycle_hook = host.resource_lifecycle_hook;
            ext.public_read_fetch_policy_hook = ext
                .public_read_fetch_policy_hook
                .or(host.public_read_fetch_policy_hook);
            ext.tool_catalog_provider = ext.tool_catalog_provider.or(host.tool_catalog_provider);
            ext.policy_resolver = ext.policy_resolver.or(host.policy_resolver);
            ext.project_lifecycle_hook = ext.project_lifecycle_hook.or(host.project_lifecycle_hook);
            ext.worker_delete_guard = ext.worker_delete_guard.or(host.worker_delete_guard);
            ext.maintenance_sweep_hook = ext.maintenance_sweep_hook.or(host.maintenance_sweep_hook);
            ext.worker_entitlement_provider = ext
                .worker_entitlement_provider
                .or(host.worker_entitlement_provider);
            ext.worker_admission_policy =
                ext.worker_admission_policy.or(host.worker_admission_policy);
            ext.worker_engine_upstream_source = ext
                .worker_engine_upstream_source
                .or(host.worker_engine_upstream_source);
            ext.media_preprocessor_backend = ext
                .media_preprocessor_backend
                .or(host.media_preprocessor_backend);
        }
        Ok(ext)
    }
}

impl GatewayBuilder {
    pub fn new(config: GatewayConfig) -> Self {
        crate::content_store::install_native_sha256();
        Self {
            config,
            storage: None,
            host_migrations: None,
            setup: ExtensionSetup::default(),
            admin_runtime: None,
        }
    }

    /// 在核心迁移前持锁预检两份账本，随后依次应用核心和宿主迁移。
    /// 仅适用于由网关打开的持久存储，不可与 `storage` 同用。
    pub fn host_migrations(mut self, host: Arc<dyn migrations::HostMigrations>) -> Self {
        self.host_migrations = Some(host);
        self
    }

    pub fn storage(mut self, storage: DynStorage) -> Self {
        self.storage = Some(storage);
        self
    }

    pub fn hook(mut self, hook: Arc<dyn Hook>) -> Self {
        self.setup.extensions.hooks.push(hook);
        self
    }

    pub fn platform_tool(mut self, tool: Arc<dyn PlatformTool>) -> Self {
        self.setup.extensions.platform_tools.push(tool);
        self
    }

    pub fn dynamic_tool_loader(
        mut self,
        loader: Arc<dyn crate::hook::DynamicPlatformToolLoader>,
    ) -> Self {
        self.setup.extensions.dynamic_tool_loaders.push(loader);
        self
    }

    /// 注册公开工具。启动时拒绝重复名称或无效 schema；Agent 仍需显式装配工具版本。
    pub fn public_tool(mut self, tool: Arc<dyn PublicTool>) -> Self {
        self.setup.extensions.public_tools.push(tool);
        self
    }

    /// 替换默认目录的作用域授权、发现和调用策略，优先于宿主扩展工厂。
    pub fn tool_catalog_provider(
        mut self,
        provider: Arc<dyn crate::public_tools::ToolCatalogProvider>,
    ) -> Self {
        self.setup.extensions.tool_catalog_provider = Some(provider);
        self
    }

    pub fn extension_factory(mut self, factory: Arc<dyn GatewayExtensionFactory>) -> Self {
        self.setup.factory = Some(factory);
        self
    }

    pub fn agent_definition(
        mut self,
        definition: stravia_runtime_contract::agent::AgentDefinitionSpec,
    ) -> Self {
        self.setup.extensions.agent_definitions.push(definition);
        self
    }

    /// Register an external [`stravia_web_access::WebProviderFactory`] for Search/Fetch providers.
    pub fn web_provider_factory(
        mut self,
        factory: Arc<dyn stravia_web_access::WebProviderFactory>,
    ) -> Self {
        self.setup.extensions.web_provider_factories.push(factory);
        self
    }

    /// Install an optional pre-Stage-1 routing hook for standard public webpage reads.
    pub fn public_read_fetch_policy_hook(
        mut self,
        hook: Arc<dyn crate::web_access::PublicReadFetchPolicyHook>,
    ) -> Self {
        self.setup.extensions.public_read_fetch_policy_hook = Some(hook);
        self
    }

    /// Install an external [`crate::policy::PolicyResolver`] enforced fail-closed
    /// across inference and platform capability gates.
    pub fn policy_resolver(mut self, resolver: Arc<dyn crate::policy::PolicyResolver>) -> Self {
        self.setup.extensions.policy_resolver = Some(resolver);
        self
    }

    pub fn project_lifecycle_hook(
        mut self,
        hook: Arc<dyn crate::project::ProjectLifecycleHook>,
    ) -> Self {
        self.setup.extensions.project_lifecycle_hook = Some(hook);
        self
    }

    pub fn worker_delete_guard(
        mut self,
        guard: Arc<dyn stravia_worker::WorkerDeleteGuard>,
    ) -> Self {
        self.setup.extensions.worker_delete_guard = Some(guard);
        self
    }

    pub fn media_preprocessor_backend(
        mut self,
        backend: Arc<dyn stravia_media::MediaPreprocessorBackend>,
    ) -> Self {
        self.setup.extensions.media_preprocessor_backend = Some(backend);
        self
    }

    pub fn maintenance_sweep_hook(
        mut self,
        hook: Arc<dyn stravia_worker::MaintenanceSweepHook>,
    ) -> Self {
        self.setup.extensions.maintenance_sweep_hook = Some(hook);
        self
    }

    pub fn worker_entitlement_provider(
        mut self,
        provider: Arc<dyn stravia_worker::WorkerEntitlementProvider>,
    ) -> Self {
        self.setup.extensions.worker_entitlement_provider = Some(provider);
        self
    }

    pub fn worker_admission_policy(
        mut self,
        policy: Arc<dyn stravia_worker::WorkerAdmissionPolicy>,
    ) -> Self {
        self.setup.extensions.worker_admission_policy = Some(policy);
        self
    }

    pub fn worker_extension_handler(
        mut self,
        handler: Arc<dyn stravia_worker::WorkerExtensionHandler>,
    ) -> Self {
        self.setup
            .extensions
            .worker_extension_handlers
            .push(handler);
        self
    }

    pub fn worker_engine_upstream_source(
        mut self,
        source: Arc<dyn stravia_worker::WorkerEngineUpstreamSource>,
    ) -> Self {
        self.setup.extensions.worker_engine_upstream_source = Some(source);
        self
    }

    pub fn worker_control_plane_config(
        mut self,
        config: stravia_worker::WorkerControlPlaneConfig,
    ) -> Self {
        self.setup.control_config = Some(config);
        self
    }

    pub fn admin_runtime(mut self, runtime: Arc<dyn crate::admin_seam::AdminRuntimeSeam>) -> Self {
        self.admin_runtime = Some(runtime);
        self
    }

    /// 复用准备好的存储，在后台任务启动前完成工厂准备和扩展安装。准备或安装失败时中止启动。
    pub async fn build(self) -> anyhow::Result<Gateway> {
        let mut prepared = if let Some(storage) = self.storage {
            anyhow::ensure!(
                self.host_migrations.is_none(),
                "host migrations require gateway-managed storage"
            );
            PreparedGateway {
                config: self.config,
                runtime: (RuntimeStorageKind::Memory, storage, None, None),
                admin_runtime: None,
            }
        } else {
            Gateway::prepare_with_migrations(self.config, self.host_migrations.as_deref()).await?
        };
        prepared.admin_runtime = self.admin_runtime;
        prepared.start_configured(self.setup).await
    }
}
