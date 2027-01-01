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
    pub installers: Vec<Arc<dyn GatewayExtension>>,
    conflict: Option<SlotConflict>,
    pub control_config: Option<stravia_worker::WorkerControlPlaneConfig>,
    extensions: GatewayExtensions,
}

#[derive(Debug, thiserror::Error)]
#[error("duplicate gateway extension slot: {0}")]
pub struct SlotConflict(pub &'static str);

// Builder 直接注入与扩展安装共用冲突检查。链式 Builder 到 build 时再返回错误。
macro_rules! register {
    ($setup:expr, $slot:ident, $value:expr) => {
        if $setup.extensions.$slot.replace($value).is_some() {
            $setup
                .conflict
                .get_or_insert(SlotConflict(stringify!($slot)));
        }
    };
}

impl ExtensionSetup {
    pub(super) fn new(installers: Vec<Arc<dyn GatewayExtension>>) -> Self {
        Self {
            installers,
            ..Default::default()
        }
    }

    pub(super) async fn resolve(mut self, gateway: &Gateway) -> anyhow::Result<GatewayExtensions> {
        if let Some(error) = self.conflict {
            return Err(error.into());
        }
        let background = gateway.background_clone();
        for installer in self.installers {
            let mut host = GatewayExtensions::default();
            installer.install(&background, &mut host).await?;
            macro_rules! merge_slots {
                ($($slot:ident),*) => { $(
                    if let Some(value) = host.$slot {
                        register!(self, $slot, value);
                    }
                )* };
            }
            merge_slots!(
                model_routing_hold_provider,
                allowance_suspension_observer,
                tool_catalog_provider,
                policy_resolver,
                window_policy_provider,
                attempt_usage_sink,
                before_key_deleted_hook,
                worker_entitlement_provider,
                worker_admission_policy,
                worker_engine_upstream_source,
                skill_read_provider,
                skill_catalog_provider,
                public_read_fetch_policy_hook
            );
            if let Some(error) = self.conflict {
                return Err(error.into());
            }
            let ext = &mut self.extensions;
            ext.hooks.extend(host.hooks);
            ext.forwarded_request_headers
                .extend(host.forwarded_request_headers);
            ext.shutdown_hooks.extend(host.shutdown_hooks);
            ext.platform_tools.extend(host.platform_tools);
            ext.dynamic_tool_loaders.extend(host.dynamic_tool_loaders);
            ext.public_tools.extend(host.public_tools);
            ext.agent_definitions.extend(host.agent_definitions);
            ext.web_provider_factories
                .extend(host.web_provider_factories);
            ext.worker_extension_handlers
                .extend(host.worker_extension_handlers);
            ext.project_lifecycle_hooks
                .extend(host.project_lifecycle_hooks);
            ext.resource_lifecycle_hooks
                .extend(host.resource_lifecycle_hooks);
            ext.worker_delete_guards.extend(host.worker_delete_guards);
            ext.maintenance_sweep_hooks
                .extend(host.maintenance_sweep_hooks);
            ext.tool_catalog_contributors
                .extend(host.tool_catalog_contributors);
        }
        Ok(self.extensions)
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

    pub fn shutdown_hook(mut self, hook: Arc<dyn GatewayShutdownHook>) -> Self {
        self.setup.extensions.shutdown_hooks.push(hook);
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

    /// 替换默认目录的作用域授权、发现和调用策略。
    pub fn tool_catalog_provider(
        mut self,
        provider: Arc<dyn crate::public_tools::ToolCatalogProvider>,
    ) -> Self {
        register!(self.setup, tool_catalog_provider, provider);
        self
    }

    pub fn tool_catalog_contributor(
        mut self,
        contributor: Arc<dyn crate::public_tools::ToolCatalogContributor>,
    ) -> Self {
        self.setup
            .extensions
            .tool_catalog_contributors
            .push(contributor);
        self
    }

    pub fn extension(mut self, extension: Arc<dyn GatewayExtension>) -> Self {
        self.setup.installers.push(extension);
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

    pub fn skill_read_provider(mut self, provider: Arc<dyn SkillReadProvider>) -> Self {
        register!(self.setup, skill_read_provider, provider);
        self
    }

    pub fn skill_catalog_provider(mut self, provider: Arc<dyn SkillCatalogProvider>) -> Self {
        register!(self.setup, skill_catalog_provider, provider);
        self
    }

    /// Install an optional pre-Stage-1 routing hook for standard public webpage reads.
    pub fn public_read_fetch_policy_hook(
        mut self,
        hook: Arc<dyn crate::web_access::PublicReadFetchPolicyHook>,
    ) -> Self {
        register!(self.setup, public_read_fetch_policy_hook, hook);
        self
    }

    /// Install an external [`crate::policy::PolicyResolver`] enforced fail-closed
    /// across inference and platform capability gates.
    pub fn policy_resolver(mut self, resolver: Arc<dyn crate::policy::PolicyResolver>) -> Self {
        register!(self.setup, policy_resolver, resolver);
        self
    }

    pub fn project_lifecycle_hook(
        mut self,
        hook: Arc<dyn crate::project::ProjectLifecycleHook>,
    ) -> Self {
        self.setup.extensions.project_lifecycle_hooks.push(hook);
        self
    }

    pub fn worker_delete_guard(
        mut self,
        guard: Arc<dyn stravia_worker::WorkerDeleteGuard>,
    ) -> Self {
        self.setup.extensions.worker_delete_guards.push(guard);
        self
    }

    pub fn resource_lifecycle_hook(
        mut self,
        hook: Arc<dyn crate::resource_lifecycle::ResourceLifecycleHook>,
    ) -> Self {
        self.setup.extensions.resource_lifecycle_hooks.push(hook);
        self
    }

    pub fn maintenance_sweep_hook(
        mut self,
        hook: Arc<dyn stravia_worker::MaintenanceSweepHook>,
    ) -> Self {
        self.setup.extensions.maintenance_sweep_hooks.push(hook);
        self
    }

    pub fn worker_entitlement_provider(
        mut self,
        provider: Arc<dyn stravia_worker::WorkerEntitlementProvider>,
    ) -> Self {
        register!(self.setup, worker_entitlement_provider, provider);
        self
    }

    pub fn worker_admission_policy(
        mut self,
        policy: Arc<dyn stravia_worker::WorkerAdmissionPolicy>,
    ) -> Self {
        register!(self.setup, worker_admission_policy, policy);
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
        register!(self.setup, worker_engine_upstream_source, source);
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

    /// 复用准备好的存储，在后台任务启动前完成扩展安装。安装失败时中止启动。
    pub async fn build(self) -> anyhow::Result<Gateway> {
        let mut prepared = if let Some(storage) = self.storage {
            anyhow::ensure!(
                self.host_migrations.is_none(),
                "host migrations require gateway-managed storage"
            );
            PreparedGateway {
                config: self.config,
                runtime: PersistenceRuntime::new(storage).await?,
                admin_runtime: None,
            }
        } else {
            Gateway::prepare_with_migrations(self.config, self.host_migrations.as_deref()).await?
        };
        prepared.admin_runtime = self.admin_runtime;
        prepared.start_configured(self.setup).await
    }
}
