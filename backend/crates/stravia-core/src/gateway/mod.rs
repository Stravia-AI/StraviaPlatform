use crate::{
    admission, agent, config, db, generation_chain, history_marker, interaction_observation, media,
    migrations, model_turn, provider_catalog, router, storage, turn_chain, web_access, web_search,
};

mod builder;
#[cfg(test)]
#[path = "../../../../crates/stravia-vendor-codex/tests/gateway/image_provider.rs"]
mod codex_image_provider;
#[cfg(test)]
#[path = "../../../../tests/vendor-acceptance/codex_shape.rs"]
mod codex_shape_tests;
#[cfg(any(test, feature = "test-support"))]
pub mod extensions;
#[cfg(not(any(test, feature = "test-support")))]
mod extensions;
mod icon;
mod lifecycle;
mod provider_model_sync;
mod runtime;
#[cfg(test)]
pub(crate) use codex_image_provider::create_image_provider;

pub use builder::GatewayBuilder;
use extensions::configure_gateway_extensions;
use lifecycle::GatewayLifecycle;

/// Optional runtime extensions supplied by an external host (such as Commercial Edition)
/// during [`PreparedGateway::start_with_extensions`] or [`GatewayBuilder::extension_factory`].
#[derive(Default)]
pub struct GatewayExtensions {
    pub hooks: Vec<Arc<dyn Hook>>,
    pub platform_tools: Vec<Arc<dyn PlatformTool>>,
    pub dynamic_tool_loaders: Vec<Arc<dyn crate::hook::DynamicPlatformToolLoader>>,
    pub public_tools: Vec<Arc<dyn PublicTool>>,
    /// 宿主代码提供的版本化定义。与内置定义一起校验和同步；仅 Public 注册公开工具，
    /// 仍须显式启用、绑定路由，执行受当前主体的项目与模型权限限制。
    pub agent_definitions: Vec<stravia_runtime_contract::agent::AgentDefinitionSpec>,
    pub tool_catalog_provider: Option<Arc<dyn crate::public_tools::ToolCatalogProvider>>,
    pub policy_resolver: Option<Arc<dyn crate::policy::PolicyResolver>>,
    /// 在每次窗口事务内固定策略，未安装时沿用路由策略。
    pub window_policy_provider: Option<Arc<dyn crate::instance_window::WindowPolicyProvider>>,
    /// 在观测写事务内接收已结算尝试的累计用量；未安装时不额外读取或写入。
    pub attempt_usage_sink: Option<Arc<dyn interaction_observation::AttemptUsageSink>>,
    pub project_lifecycle_hook: Option<Arc<dyn crate::project::ProjectLifecycleHook>>,
    /// 可选的 Key 撤销及历史释放通知，不替代已有的项目与维护钩子。
    pub resource_lifecycle_hook: Option<Arc<dyn crate::resource_lifecycle::ResourceLifecycleHook>>,
    pub worker_delete_guard: Option<Arc<dyn stravia_worker::WorkerDeleteGuard>>,
    pub maintenance_sweep_hook: Option<Arc<dyn stravia_worker::MaintenanceSweepHook>>,
    pub worker_entitlement_provider: Option<Arc<dyn stravia_worker::WorkerEntitlementProvider>>,
    pub worker_admission_policy: Option<Arc<dyn stravia_worker::WorkerAdmissionPolicy>>,
    pub worker_extension_handlers: Vec<Arc<dyn stravia_worker::WorkerExtensionHandler>>,
    pub worker_engine_upstream_source: Option<Arc<dyn stravia_worker::WorkerEngineUpstreamSource>>,
    pub media_preprocessor_backend: Option<Arc<dyn stravia_media::MediaPreprocessorBackend>>,
    pub web_provider_factories: Vec<Arc<dyn stravia_web_access::WebProviderFactory>>,
    pub public_read_fetch_policy_hook:
        Option<Arc<dyn crate::web_access::PublicReadFetchPolicyHook>>,
}

/// Factory invoked with a background-owned [`Gateway`] clone after storage and pools are
/// initialized, allowing external hosts to register hooks, dynamic tool loaders,
/// custom [`crate::public_tools::ToolCatalogProvider`] implementations, and [`crate::policy::PolicyResolver`].
#[async_trait::async_trait]
pub trait GatewayExtensionFactory: Send + Sync {
    /// 每次装配在持久实例 ID 就绪后执行一次。失败中止启动，不调用 `build_extensions`。
    async fn prepare_extensions(&self, _gateway: &Gateway) -> anyhow::Result<()> {
        Ok(())
    }

    /// 使用完成准备的同一后台句柄构造扩展。
    fn build_extensions(&self, gateway: &Gateway) -> GatewayExtensions;
}

impl Gateway {
    async fn host_extensions(
        &self,
        factory: &dyn GatewayExtensionFactory,
    ) -> anyhow::Result<GatewayExtensions> {
        let gateway = self.background_clone();
        factory.prepare_extensions(&gateway).await?;
        let mut ext = factory.build_extensions(&gateway);
        if let Some(provider) = ext.window_policy_provider.take() {
            self.instance_window.install_policy_provider(provider)?;
        }
        if let Some(sink) = ext.attempt_usage_sink.take() {
            self.observation.install_attempt_usage_sink(sink)?;
        }
        Ok(ext)
    }
}

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::Context;
use arc_swap::{ArcSwap, ArcSwapOption};
use parking_lot::Mutex;
use sqlx::{Pool, Postgres, SqlitePool};

use crate::auth::types::AuthSession;
use crate::hook::HookRuntime;
use crate::hook::PlatformToolRegistry;
use crate::public_tools::{PublicTool, PublicToolRegistry};
use config::{GatewayConfig, SqlStorageConfig, StorageBackendKind};
use storage::sql::config::SqlBackendConfig;
use storage::{DynStorage, PostgresStorage, SqliteStorage};
use stravia_runtime_contract::hook::Hook;
use stravia_runtime_contract::hook::PlatformTool;

const STORE_SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);
const WORKER_SHORT_LIVED_SWEEP_INTERVAL: Duration = Duration::from_secs(5 * 60);
const WORKER_SWEEP_BATCH_LIMIT: u64 = 200;
const SHORT_LIVED_CONSUMED_GRACE_MS: i64 = 15 * 60 * 1000;
type StorageRuntime = (
    RuntimeStorageKind,
    DynStorage,
    Option<SqlitePool>,
    Option<Pool<Postgres>>,
);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeStorageKind {
    Memory,
    Sqlite,
    Postgres,
}

/// 已完成连接、迁移和健康检查的存储；尚未启动 Gateway 后台任务。
/// 配置与真实连接池一起保留，随后消费此值启动 Gateway，不再重复打开数据库。
pub struct PreparedGateway {
    config: GatewayConfig,
    runtime: StorageRuntime,
    admin_runtime: Option<Arc<dyn crate::admin_seam::AdminRuntimeSeam>>,
}

pub struct Gateway {
    pub config: GatewayConfig,
    pub storage: DynStorage,
    pub storage_kind: RuntimeStorageKind,
    pub client_installation_id: Arc<str>,
    pub instance_id: Arc<str>,
    pub runtime_cache: crate::runtime_cache::RuntimeCache,
    pub http_client: reqwest::Client,
    pub(crate) vendor_transport: Arc<crate::plugin::network::transport::VendorTransport>,
    pub(crate) vendor_shapes: Arc<crate::plugin::network::shape::ShapeRegistry>,
    pub(crate) vendor_resolver: Arc<dyn crate::plugin::network::transport::Resolver>,
    pub marketplace: Arc<crate::plugin::marketplace::PluginMarketplace>,
    pub vendor_plugins: Arc<crate::plugin::manager::VendorPlugins>,
    pub(crate) vendor_websocket_pool: Arc<crate::plugin::network::VendorWebSocketPool>,
    pub provider_catalog: provider_catalog::ProviderCatalog,
    pub catalog_sync: crate::plugin::catalog_sync::VendorCatalogSync,
    pub admin_runtime: Arc<ArcSwap<Arc<dyn crate::admin_seam::AdminRuntimeSeam>>>,
    pub(crate) instance_window: Arc<crate::instance_window::Window>,
    pub principal_admission: Arc<admission::PrincipalAdmission>,
    pub project_admission: Arc<admission::ProjectAdmission>,
    pub rpm_admission: crate::rpm::TargetAdmission,
    pub model_cache: Arc<ArcSwap<router::RouteCache>>,
    /// 串行化 `model_cache` 写替换，防止并发重载或恢复写回以旧快照覆盖新快照；读路径完全无锁。
    model_cache_write: Arc<tokio::sync::Mutex<()>>,
    pub(crate) cache_affinity: router::cache_affinity::RouteAffinityStore,
    pub route_policy_state: router::RoutePolicyState,
    /// Current custom-currency snapshot; replaced after a committed admin write.
    pub custom_currency: Arc<ArcSwapOption<crate::pricing::CustomCurrency>>,
    pub observation: interaction_observation::InteractionObservation,
    /// 全域共享的内存保留期；修改后下一轮扫描生效，无需逐表改写。
    pub retention: crate::history_retention::HistoryRetention,
    pub history_content: crate::history_retention::ContentGc,
    pub auth_sessions: Arc<tokio::sync::RwLock<HashMap<String, AuthSession>>>,
    pub agent_definitions: agent::AgentDefinitionRegistry,
    pub artifact_store: Option<Arc<dyn stravia_runtime_contract::artifact::ArtifactStore>>,
    pub(crate) upload_grants: Arc<agent::upload_grant::UploadGrantIssuer>,
    pub(crate) cli_history_cursors: Arc<crate::public_tools::history_cursor::HistoryCursors>,
    pub media_derivatives: Option<Arc<stravia_media::MediaDerivativeStore>>,
    pub(crate) media_understanding:
        Arc<tokio::sync::RwLock<Option<stravia_media::MediaUnderstandingService>>>,
    pub(crate) media_run_snapshots: stravia_media::MediaRunSnapshotStore,
    hook_runtime: HookRuntime,
    pub(crate) public_tool_registry: PublicToolRegistry,
    pub(crate) tool_catalog_provider: Arc<dyn crate::public_tools::ToolCatalogProvider>,
    pub(crate) history_markers: Arc<dyn history_marker::HistoryMarkerStore>,
    pub redaction: crate::reversible_redaction::ReversibleRedaction,
    pub(crate) turn_chains: Arc<dyn stravia_runtime_contract::turn_chain::TurnChainStore>,
    pub(crate) generation_chains: generation_chain::GenerationChain,
    pub(crate) compaction: crate::compaction::Compaction,
    #[cfg(any(test, feature = "test-support"))]
    pub model_turn: Arc<dyn model_turn::ModelTurnExecutor>,
    #[cfg(not(any(test, feature = "test-support")))]
    pub(crate) model_turn: Arc<dyn model_turn::ModelTurnExecutor>,
    pub(crate) web_access_run_snapshots: web_access::WebAccessRunSnapshotStore,
    pub web_provider_registry: Arc<stravia_web_access::WebProviderRegistry>,
    pub(crate) public_read_fetch_policy_hook:
        Arc<ArcSwapOption<Arc<dyn crate::web_access::PublicReadFetchPolicyHook>>>,
    pub(crate) policy_resolver: Arc<dyn crate::policy::PolicyResolver>,
    pub(crate) web_search_runner_state:
        Arc<tokio::sync::RwLock<Option<stravia_web_search::WebSearchRunner>>>,
    pub route_media_mutation: Arc<tokio::sync::Mutex<()>>,
    pub _sqlite_pool: Option<SqlitePool>,
    pub _postgres_pool: Option<Pool<Postgres>>,
    pub(crate) history_marker_execution_gate: Arc<tokio::sync::RwLock<()>>,
    pub lifecycle: Arc<GatewayLifecycle>,
    resources: Arc<crate::runtime_resources::RuntimeResources>,
    pub provider_model_sync: Arc<provider_model_sync::ProviderModelSyncRuntime>,
    pub project_lifecycle_hook: Arc<ArcSwap<Arc<dyn crate::project::ProjectLifecycleHook>>>,
    resource_lifecycle_hook: crate::resource_lifecycle::ResourceLifecycleSlot,
    pub worker_delete_guard: Arc<ArcSwap<Arc<dyn stravia_worker::WorkerDeleteGuard>>>,
    pub maintenance_sweep_hook: Arc<ArcSwap<Arc<dyn stravia_worker::MaintenanceSweepHook>>>,
    pub worker_entitlement_provider:
        Arc<ArcSwap<Arc<dyn stravia_worker::WorkerEntitlementProvider>>>,
    pub worker_admission_policy: Arc<ArcSwap<Arc<dyn stravia_worker::WorkerAdmissionPolicy>>>,
    pub worker_extension_registry:
        Arc<parking_lot::RwLock<stravia_worker::WorkerExtensionRegistry>>,
    pub worker_engine_upstream_source:
        Arc<ArcSwap<Arc<dyn stravia_worker::WorkerEngineUpstreamSource>>>,
    pub orphan_ephemeral_cleaner: Arc<ArcSwap<Arc<dyn stravia_worker::OrphanEphemeralFileCleaner>>>,
    pub media_preprocessor_backend: Arc<ArcSwap<Arc<dyn stravia_media::MediaPreprocessorBackend>>>,
    pub sidecar_bootstrap: stravia_worker::SidecarBootstrapManager,
    pub worker_auth: stravia_worker::WorkerAuthService,
    pub worker_connection_registry: Arc<dyn stravia_worker::WorkerConnectionRegistry>,
    pub worker_download_scheduler: Arc<stravia_worker::WorkerDownloadScheduler>,
    pub worker_stream_broker: stravia_worker::WorkerStreamBroker,
    pub ephemeral_transfer_store: stravia_worker::EphemeralTransferStore,
    pub worker_transfer_service: stravia_worker::WorkerTransferService,
    lifecycle_owner: bool,
}

impl Gateway {
    fn clone_with_owner(&self, lifecycle_owner: bool) -> Self {
        if lifecycle_owner {
            self.lifecycle.add_owner();
        }
        Self {
            config: self.config.clone(),
            storage: Arc::clone(&self.storage),
            storage_kind: self.storage_kind,
            client_installation_id: Arc::clone(&self.client_installation_id),
            instance_id: Arc::clone(&self.instance_id),
            runtime_cache: self.runtime_cache.clone(),
            http_client: self.http_client.clone(),
            vendor_transport: Arc::clone(&self.vendor_transport),
            vendor_shapes: Arc::clone(&self.vendor_shapes),
            vendor_resolver: Arc::clone(&self.vendor_resolver),
            marketplace: Arc::clone(&self.marketplace),
            vendor_plugins: Arc::clone(&self.vendor_plugins),
            vendor_websocket_pool: Arc::clone(&self.vendor_websocket_pool),
            provider_catalog: self.provider_catalog.clone(),
            catalog_sync: self.catalog_sync.clone(),
            admin_runtime: Arc::clone(&self.admin_runtime),
            instance_window: Arc::clone(&self.instance_window),
            principal_admission: Arc::clone(&self.principal_admission),
            project_admission: Arc::clone(&self.project_admission),
            rpm_admission: self.rpm_admission.clone(),
            model_cache: Arc::clone(&self.model_cache),
            model_cache_write: Arc::clone(&self.model_cache_write),
            cache_affinity: self.cache_affinity.clone(),
            route_policy_state: self.route_policy_state.clone(),
            custom_currency: Arc::clone(&self.custom_currency),
            observation: self.observation.clone(),
            retention: self.retention.clone(),
            history_content: self.history_content.clone(),
            auth_sessions: Arc::clone(&self.auth_sessions),
            agent_definitions: self.agent_definitions.clone(),
            artifact_store: self.artifact_store.clone(),
            upload_grants: Arc::clone(&self.upload_grants),
            cli_history_cursors: Arc::clone(&self.cli_history_cursors),
            media_derivatives: self.media_derivatives.clone(),
            media_understanding: Arc::clone(&self.media_understanding),
            media_run_snapshots: self.media_run_snapshots.clone(),
            hook_runtime: self.hook_runtime.clone(),
            public_tool_registry: self.public_tool_registry.clone(),
            tool_catalog_provider: Arc::clone(&self.tool_catalog_provider),
            history_markers: Arc::clone(&self.history_markers),
            redaction: self.redaction.clone(),
            turn_chains: Arc::clone(&self.turn_chains),
            generation_chains: self.generation_chains.clone(),
            compaction: self.compaction.clone(),
            model_turn: Arc::clone(&self.model_turn),
            web_access_run_snapshots: self.web_access_run_snapshots.clone(),
            web_provider_registry: Arc::clone(&self.web_provider_registry),
            public_read_fetch_policy_hook: Arc::clone(&self.public_read_fetch_policy_hook),
            policy_resolver: Arc::clone(&self.policy_resolver),
            web_search_runner_state: Arc::clone(&self.web_search_runner_state),
            route_media_mutation: Arc::clone(&self.route_media_mutation),
            _sqlite_pool: self._sqlite_pool.clone(),
            _postgres_pool: self._postgres_pool.clone(),
            history_marker_execution_gate: Arc::clone(&self.history_marker_execution_gate),
            lifecycle: Arc::clone(&self.lifecycle),
            resources: Arc::clone(&self.resources),
            provider_model_sync: Arc::clone(&self.provider_model_sync),
            project_lifecycle_hook: Arc::clone(&self.project_lifecycle_hook),
            resource_lifecycle_hook: Arc::clone(&self.resource_lifecycle_hook),
            worker_delete_guard: Arc::clone(&self.worker_delete_guard),
            maintenance_sweep_hook: Arc::clone(&self.maintenance_sweep_hook),
            worker_entitlement_provider: Arc::clone(&self.worker_entitlement_provider),
            worker_admission_policy: Arc::clone(&self.worker_admission_policy),
            worker_extension_registry: Arc::clone(&self.worker_extension_registry),
            worker_engine_upstream_source: Arc::clone(&self.worker_engine_upstream_source),
            orphan_ephemeral_cleaner: Arc::clone(&self.orphan_ephemeral_cleaner),
            media_preprocessor_backend: Arc::clone(&self.media_preprocessor_backend),
            sidecar_bootstrap: self.sidecar_bootstrap.clone(),
            worker_auth: self.worker_auth.clone(),
            worker_connection_registry: Arc::clone(&self.worker_connection_registry),
            worker_download_scheduler: Arc::clone(&self.worker_download_scheduler),
            worker_stream_broker: self.worker_stream_broker.clone(),
            ephemeral_transfer_store: self.ephemeral_transfer_store.clone(),
            worker_transfer_service: self.worker_transfer_service.clone(),
            lifecycle_owner,
        }
    }

    pub fn admin_runtime(&self) -> Arc<dyn crate::admin_seam::AdminRuntimeSeam> {
        Arc::clone(self.admin_runtime.load().as_ref())
    }

    /// 当尚未安装类型 `T` 的 `AdminRuntimeSeam` 时，原子安装由 `factory` 构造的实例。
    pub fn install_admin_runtime_if_absent<T: 'static>(
        &self,
        factory: impl FnOnce() -> Arc<dyn crate::admin_seam::AdminRuntimeSeam>,
    ) {
        if self.admin_runtime.load().as_any().is::<T>() {
            return;
        }
        let mut built: Option<Arc<dyn crate::admin_seam::AdminRuntimeSeam>> = None;
        let mut factory = Some(factory);
        self.admin_runtime.rcu(|current| {
            if current.as_any().is::<T>() {
                Arc::clone(current)
            } else {
                let runtime = built
                    .get_or_insert_with(|| (factory.take().expect("factory called at most once"))())
                    .clone();
                Arc::new(runtime)
            }
        });
    }

    /// 串行化 `model_cache` 写者的互斥锁（不阻塞无锁读路径）。
    pub async fn lock_model_cache_write(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.model_cache_write.lock().await
    }

    /// 原子发布新的路由缓存快照（调用方应已持有 [`Self::lock_model_cache_write`]）。
    pub fn store_model_cache(&self, cache: router::RouteCache) {
        self.model_cache.store(Arc::new(cache));
    }

    /// 从存储重新加载路由表并原子替换 `model_cache` 快照。
    pub async fn reload_model_cache(&self) -> anyhow::Result<()> {
        let _write = self.model_cache_write.lock().await;
        let fresh = router::RouteCache::load(self.storage.routes()).await?;
        self.model_cache.store(Arc::new(fresh));
        Ok(())
    }

    pub fn background_clone(&self) -> Self {
        self.clone_with_owner(false)
    }

    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    pub fn public_read_fetch_policy_hook(
        &self,
    ) -> Option<Arc<dyn crate::web_access::PublicReadFetchPolicyHook>> {
        self.public_read_fetch_policy_hook
            .load()
            .as_deref()
            .cloned()
    }

    /// 取得宿主安装的资源生命周期钩子，未安装时返回 `None`。调用时不持有槽位锁。
    pub fn resource_lifecycle_hook(
        &self,
    ) -> Option<Arc<dyn crate::resource_lifecycle::ResourceLifecycleHook>> {
        self.resource_lifecycle_hook.load().as_deref().cloned()
    }

    pub fn project_lifecycle_hook(&self) -> Arc<dyn crate::project::ProjectLifecycleHook> {
        Arc::clone(self.project_lifecycle_hook.load().as_ref())
    }

    pub fn set_project_lifecycle_hook(&self, hook: Arc<dyn crate::project::ProjectLifecycleHook>) {
        self.project_lifecycle_hook.store(Arc::new(hook));
    }

    pub fn effective_project_config(
        &self,
    ) -> crate::project_features::EffectiveProjectConfigResolver {
        crate::project_features::EffectiveProjectConfigResolver::new(self.clone())
    }

    pub fn worker_delete_guard(&self) -> Arc<dyn stravia_worker::WorkerDeleteGuard> {
        Arc::clone(self.worker_delete_guard.load().as_ref())
    }

    pub fn media_preprocessor_backend(&self) -> Arc<dyn stravia_media::MediaPreprocessorBackend> {
        Arc::clone(self.media_preprocessor_backend.load().as_ref())
    }

    pub async fn media_understanding_service(
        &self,
    ) -> Option<stravia_media::MediaUnderstandingService> {
        self.media_understanding.read().await.clone()
    }

    pub fn maintenance_sweep_hook(&self) -> Arc<dyn stravia_worker::MaintenanceSweepHook> {
        Arc::clone(self.maintenance_sweep_hook.load().as_ref())
    }

    pub fn worker_entitlement_provider(
        &self,
    ) -> Arc<dyn stravia_worker::WorkerEntitlementProvider> {
        Arc::clone(self.worker_entitlement_provider.load().as_ref())
    }

    pub fn worker_admission_policy(&self) -> Arc<dyn stravia_worker::WorkerAdmissionPolicy> {
        Arc::clone(self.worker_admission_policy.load().as_ref())
    }

    pub fn worker_extension_registry(&self) -> stravia_worker::WorkerExtensionRegistry {
        self.worker_extension_registry.read().clone()
    }

    pub fn worker_engine_upstream_source(
        &self,
    ) -> Arc<dyn stravia_worker::WorkerEngineUpstreamSource> {
        Arc::clone(self.worker_engine_upstream_source.load().as_ref())
    }

    pub fn worker_download_scheduler(&self) -> &Arc<stravia_worker::WorkerDownloadScheduler> {
        &self.worker_download_scheduler
    }

    pub fn orphan_ephemeral_cleaner(&self) -> Arc<dyn stravia_worker::OrphanEphemeralFileCleaner> {
        Arc::clone(self.orphan_ephemeral_cleaner.load().as_ref())
    }

    pub fn sidecar_bootstrap(&self) -> &stravia_worker::SidecarBootstrapManager {
        &self.sidecar_bootstrap
    }

    pub fn worker_auth(&self) -> &stravia_worker::WorkerAuthService {
        &self.worker_auth
    }

    pub fn worker_connection_registry(&self) -> &Arc<dyn stravia_worker::WorkerConnectionRegistry> {
        &self.worker_connection_registry
    }

    pub fn worker_stream_broker(&self) -> &stravia_worker::WorkerStreamBroker {
        &self.worker_stream_broker
    }

    pub fn ephemeral_transfer_store(&self) -> &stravia_worker::EphemeralTransferStore {
        &self.ephemeral_transfer_store
    }

    pub fn worker_transfer_service(&self) -> &stravia_worker::WorkerTransferService {
        &self.worker_transfer_service
    }

    pub async fn run_short_lived_worker_sweep_at(&self, now_ms: i64) -> anyhow::Result<()> {
        let inactive_cutoff_ms = now_ms.saturating_sub(SHORT_LIVED_CONSUMED_GRACE_MS);
        let workers = self.storage.workers();

        self.worker_stream_broker.sweep_expired(now_ms);

        if let Err(error) = workers
            .sweep_expired_enrollment_tokens(now_ms, inactive_cutoff_ms, WORKER_SWEEP_BATCH_LIMIT)
            .await
        {
            tracing::warn!(error = ?error, "worker enrollment token ttl sweep failed");
        }

        match workers
            .sweep_expired_transfer_grants(now_ms, inactive_cutoff_ms, WORKER_SWEEP_BATCH_LIMIT)
            .await
        {
            Ok(swept) => {
                let cleaner = self.orphan_ephemeral_cleaner();
                for ephemeral_key in swept.ephemeral_keys {
                    if let Err(error) = self
                        .ephemeral_transfer_store
                        .delete_key(&ephemeral_key)
                        .await
                    {
                        tracing::warn!(
                            ephemeral_key = %ephemeral_key,
                            error = ?error,
                            "failed to delete expired ephemeral transfer store key"
                        );
                    }
                    if let Err(error) = cleaner.delete_ephemeral_file(&ephemeral_key).await {
                        tracing::warn!(
                            ephemeral_key = %ephemeral_key,
                            error = ?error,
                            "failed to clean orphan ephemeral transfer file"
                        );
                    }
                }
            }
            Err(error) => {
                tracing::warn!(error = ?error, "worker transfer grant ttl sweep failed");
            }
        }

        if let Err(error) = self
            .ephemeral_transfer_store
            .sweep_stale_staging(Duration::from_secs(15 * 60))
            .await
        {
            tracing::warn!(error = ?error, "ephemeral transfer staging sweep failed");
        }

        if let Err(error) = workers
            .sweep_expired_worker_credentials(now_ms, inactive_cutoff_ms, WORKER_SWEEP_BATCH_LIMIT)
            .await
        {
            tracing::warn!(error = ?error, "worker credential ttl sweep failed");
        }

        if let Err(error) = self
            .maintenance_sweep_hook()
            .sweep_short_lived(now_ms)
            .await
        {
            tracing::warn!(error = ?error, "maintenance sweep hook short_lived failed");
        }

        self.worker_connection_registry
            .flush_stale_telemetry(now_ms)
            .await;
        Ok(())
    }

    pub async fn run_retention_worker_sweep_at(&self, now_ms: i64) -> anyhow::Result<()> {
        let retention = self.retention.window();
        let retention_ms = i64::try_from(retention.as_millis()).unwrap_or(i64::MAX);
        let cutoff_ms = now_ms.saturating_sub(retention_ms);

        if let Err(error) = self
            .storage
            .workers()
            .sweep_terminal_download_jobs(cutoff_ms, WORKER_SWEEP_BATCH_LIMIT)
            .await
        {
            tracing::warn!(error = ?error, "worker terminal download job retention sweep failed");
        }

        let telemetry_cutoff_ms = now_ms.saturating_sub(
            stravia_worker::TELEMETRY_RETENTION_MS
                .saturating_add(stravia_worker::TELEMETRY_RETENTION_SWEEP_GRACE_MS),
        );
        if let Err(error) = self
            .storage
            .workers()
            .sweep_worker_telemetry_buckets(telemetry_cutoff_ms, WORKER_SWEEP_BATCH_LIMIT)
            .await
        {
            tracing::warn!(error = ?error, "worker telemetry bucket retention sweep failed");
        }

        if let Err(error) = self
            .maintenance_sweep_hook()
            .sweep_retention(now_ms, retention)
            .await
        {
            tracing::warn!(error = ?error, "maintenance sweep hook retention failed");
        }
        Ok(())
    }

    pub fn storage(&self) -> &DynStorage {
        &self.storage
    }

    pub fn audio_speech(&self) -> crate::audio_speech::AudioSpeechService {
        crate::audio_speech::AudioSpeechService::new(self.clone())
    }

    /// 使用当前网关的鉴权、路由、Worker 控制面与计费上下文执行文本检索。
    pub fn text_retrieval(&self) -> crate::text_retrieval::TextRetrievalService<'_> {
        crate::text_retrieval::TextRetrievalService::new(self)
    }

    pub fn image_generation(&self) -> crate::media_generation::client::ImageGenerationService {
        crate::media_generation::client::ImageGenerationService::new(self.clone())
    }

    pub fn sqlite_pool(&self) -> Option<&SqlitePool> {
        self._sqlite_pool.as_ref()
    }

    pub fn postgres_pool(&self) -> Option<&Pool<Postgres>> {
        self._postgres_pool.as_ref()
    }

    /// 返回宿主目录编排使用的静态注册表。入口必须经 `authorize_tools` 检查作用域。
    pub fn public_tool_registry(&self) -> &PublicToolRegistry {
        &self.public_tool_registry
    }

    pub fn start_platform_op(
        &self,
        domain: impl Into<String>,
        subject_id: Option<String>,
        subject_name: Option<String>,
    ) -> crate::flight_recorder::PlatformOpHandle {
        let op = crate::flight_recorder::PlatformOpHandle::start(
            self.observation.flight_recorder().clone(),
            domain,
            subject_id,
            subject_name,
            self.retention.days(),
        );
        crate::interaction_observation::scope::attach_linked_op_if_active(
            op.to_linked_ref(op.domain().to_owned()),
        );
        op
    }

    /// 统一读取并解析 `log_retention_days`，同步内存保留期并返回时间窗口。
    pub async fn load_retention_window(&self) -> anyhow::Result<std::time::Duration> {
        let raw = self.storage.settings().get("log_retention_days").await?;
        let days = crate::history_retention::HistoryRetention::parse_setting_days(raw.as_deref());
        self.retention.set_days(days);
        Ok(self.retention.window())
    }

    pub const PLATFORM_TOOL_DISPLAY_SETTING_KEY: &'static str = "platform_tool_display";

    pub async fn load_platform_tool_display(
        &self,
    ) -> stravia_runtime_contract::hook::PlatformToolDisplay {
        use stravia_runtime_contract::hook::PlatformToolDisplay;
        match self
            .storage
            .settings()
            .get(Self::PLATFORM_TOOL_DISPLAY_SETTING_KEY)
            .await
        {
            Ok(Some(raw)) => PlatformToolDisplay::parse(raw.trim()).unwrap_or_default(),
            Ok(None) => PlatformToolDisplay::default(),
            Err(error) => {
                tracing::warn!(%error, "failed to load platform_tool_display setting; using default");
                PlatformToolDisplay::default()
            }
        }
    }

    /// 统一解析并校验 `artifact_settings` JSON；缺失时返回默认配置。
    pub fn parse_artifact_settings(
        raw: Option<&str>,
    ) -> Result<
        stravia_runtime_contract::artifact::ArtifactSettings,
        stravia_runtime_contract::artifact::ArtifactError,
    > {
        stravia_runtime_contract::artifact::ArtifactSettings::parse_json(raw)
    }

    /// 统一从存储加载并校验 `artifact_settings`。
    pub(crate) async fn load_artifact_settings(
        &self,
    ) -> Result<
        stravia_runtime_contract::artifact::ArtifactSettings,
        stravia_runtime_contract::artifact::ArtifactError,
    > {
        let raw = self
            .storage
            .settings()
            .get("artifact_settings")
            .await
            .map_err(|error| {
                stravia_runtime_contract::artifact::ArtifactError::Storage(error.to_string())
            })?;
        Self::parse_artifact_settings(raw.as_deref())
    }

    /// 独立工具经共享执行器交付结果或后台引用。优先沿用注册表传入的截止时间和取消信号，
    /// 未设置时使用 `timeout`；取消或执行失败返回对应调度错误，不重放请求。
    pub async fn dispatch_public_platform_tool(
        &self,
        platform_tool: Arc<dyn PlatformTool>,
        arguments: serde_json::Value,
        context: &crate::public_tools::ToolContext,
        timeout: Duration,
    ) -> Result<stravia_runtime_contract::hook::PlatformToolOutput, crate::public_tools::ToolError>
    {
        let (cancellation, deadline) = context.execution().unwrap_or_else(|| {
            (
                context.request_cancellation().unwrap_or_default(),
                std::time::Instant::now() + timeout,
            )
        });
        let observation = crate::interaction_observation::scope::current();
        let run_id = observation
            .as_ref()
            .map(|observer| observer.run_id().to_owned())
            .unwrap_or_else(|| {
                stravia_runtime_contract::identifier::new_type_id(
                    stravia_runtime_contract::identifier::prefix::RUN,
                )
            });
        let caller_cancellation = cancellation.clone();
        let exec_ctx = stravia_runtime_contract::hook::ToolExecutionContext {
            request_id: run_id.clone(),
            run_id,
            tool_call_id: context.tool_call_id.clone(),
            interaction_id: observation
                .as_ref()
                .map(|observer| observer.interaction_id()),
            principal: context.execution_principal(),
            read_scope: context.read_scope,
            generate_scope: context.generate_scope,
            cancellation,
            progress: None,
        };
        // 有界执行含后台交接状态，不能把整个 Future 嵌入根请求和截止时间的多层作用域。
        let execution = Box::pin(self.dispatch_platform_tool(
            platform_tool,
            arguments,
            exec_ctx,
            crate::tool_execution::ExecutionSource::Standalone,
        ));
        let delivery = crate::tool_execution::scope_request(
            deadline,
            crate::rpm::runtime::scope_if_absent(|| context.tool_root(), execution),
        )
        .await
        .map_err(|error| {
            let code = if caller_cancellation.is_cancelled() {
                "cancelled"
            } else {
                "execution_failed"
            };
            crate::public_tools::ToolError::new(code, error.message)
        })?;
        Ok(delivery.output)
    }

    /// Evaluate the configured [`crate::policy::PolicyResolver`] for a platform capability
    /// in fail-closed mode.
    pub async fn policy_allows_capability(
        &self,
        api_key_id: &str,
        capability: crate::policy::PolicyCapability,
    ) -> Result<(), crate::policy::PolicyDenial> {
        let project_id = match self.storage.auth() {
            Some(auth) => match auth.find_api_key_by_id(api_key_id).await {
                Ok(Some(record)) => record.project_id,
                Ok(None) => crate::db::models::DEFAULT_PROJECT_ID.to_owned(),
                Err(error) => {
                    tracing::warn!(
                        api_key_id,
                        %error,
                        "failed to load API key project for capability policy; falling back to default project"
                    );
                    crate::db::models::DEFAULT_PROJECT_ID.to_owned()
                }
            },
            None => crate::db::models::DEFAULT_PROJECT_ID.to_owned(),
        };
        let ctx =
            crate::policy::PolicyRequestContext::capability(api_key_id, &project_id, capability);
        let policy = self.policy_resolver.resolve(&ctx).await?;
        if !policy.allows_capability(capability) {
            return Err(crate::policy::PolicyDenial::forbidden(
                "policy_capability_denied",
                "Capability denied by execution policy",
            ));
        }
        Ok(())
    }

    async fn enforce_capability_policy(
        &self,
        principal: &stravia_runtime_contract::Principal,
        capability: crate::policy::PolicyCapability,
    ) -> Result<(), crate::error::GatewayError> {
        let result = if let Some((user, project)) = principal.cli_identity() {
            self.policy_resolver
                .resolve_cli(user, project, capability)
                .await
                .and_then(|policy| {
                    if policy.allows_capability(capability) {
                        Ok(())
                    } else {
                        Err(crate::policy::PolicyDenial::forbidden(
                            "policy_capability_denied",
                            "Capability denied by execution policy",
                        ))
                    }
                })
        } else {
            self.policy_allows_capability(
                principal.api_key_id().expect("non-CLI principal"),
                capability,
            )
            .await
        };
        if let Err(denial) = result {
            tracing::warn!(
                api_key_id = ?principal.api_key_id(),
                capability = ?capability,
                code = denial.code.as_str(),
                reason = denial.message.as_str(),
                "policy denied platform capability"
            );
            return Err(crate::error::GatewayError::Forbidden {
                reason: crate::error::AccessDenial::Custom(denial.message),
            });
        }
        Ok(())
    }

    /// 统一校验平台能力策略（fail-closed）与 Principal 有效状态。
    pub(crate) async fn authorize_capability(
        &self,
        principal: &stravia_runtime_contract::Principal,
        capability: crate::policy::PolicyCapability,
    ) -> Result<crate::proxy::security::ModelAccessGrant, crate::error::GatewayError> {
        self.enforce_capability_policy(principal, capability)
            .await?;
        crate::proxy::security::Security::new(self.storage.auth())
            .authorize_principal_capability(principal)
            .await
    }

    /// 统一校验平台能力策略（fail-closed）并返回 Principal 的有效透明注入集合。
    pub(crate) async fn authorize_capability_injections(
        &self,
        principal: &stravia_runtime_contract::Principal,
        capability: crate::policy::PolicyCapability,
    ) -> Result<crate::proxy::security::EffectiveInjections, crate::error::GatewayError> {
        self.enforce_capability_policy(principal, capability)
            .await?;
        crate::proxy::security::Security::new(self.storage.auth())
            .authorize_transparent_injections(principal)
            .await
    }

    fn clone_for_live(&self) -> Self {
        let mut cloned = self.clone_with_owner(false);
        cloned.model_turn = model_turn::unreachable_executor();
        cloned
    }

    fn install_model_turn(&mut self) {
        self.model_turn = Arc::new(model_turn::LiveModelTurnExecutor::new(
            self.clone_for_live(),
            self.generation_chains.continuation_lookup(),
        ));
    }
}

impl Clone for Gateway {
    fn clone(&self) -> Self {
        self.clone_with_owner(self.lifecycle_owner)
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        if self.lifecycle_owner && self.lifecycle.release_owner() {
            self.lifecycle.abort_tasks();
            self.observation.stop_background();
        }
    }
}
