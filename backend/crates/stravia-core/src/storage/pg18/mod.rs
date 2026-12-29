//! PG 18 v2 领域存储；运行时与迁移入口独立于 v1。
use super::traits::{
    AdminIdentityStore, ApiKeyStore, AudioTranscriptDerivativeStore, AuthAccessStore, MoneyStore,
    OAuthCredentialStore, ProjectStore, PromptAdmissionStore, ProviderModelStore, ProviderStore,
    RouteStore, SettingsStore, Storage, StorageBackend, StorageBootstrap, StorageHealth,
    UsageStatsStore, WebProviderStore,
};
use anyhow::Context;
use async_trait::async_trait;
use sqlx::Postgres;
use std::sync::{Arc, OnceLock};
use stravia_db::{DbPool, PgPoolConfig, map_sqlx_error};
use stravia_runtime_contract::usage::BeforeKeyDeletedHook;

mod admin_identity;
mod api_keys;
pub mod artifact_derivatives;
mod bootstrap;
mod cli_grants;
pub mod domain3_gc;
pub mod ephemeral_auth_flows;
mod fingerprints;
mod money_store;
pub mod native_compactions;
mod oauth;
pub mod plugins;
mod projects;
mod prompt_admissions;
pub mod provider_allowances;
#[cfg(test)]
mod provider_contract_tests;
#[cfg(test)]
mod provider_model_tests;
mod provider_models;
mod providers;
mod routes;
pub mod routing_availability;
pub mod rpm_window_counters;
mod settings;
mod spends;
#[cfg(test)]
mod storage_tests;
pub mod turn_nodes;
mod usage_stats;
mod web_providers;
pub(crate) mod window;
mod workers;
pub use workers::WorkerReplicaRoute;

// DbPool 持有原生连接，不经过 v1 的串行写池。
type Connection = <Postgres as sqlx::Database>::Connection;

// 复用 OAuth 的无偏移 UTC 约定，拒绝未被识别的文本，避免交给会话时区解释。
fn parse_utc(value: &str) -> anyhow::Result<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(&oauth::bindable_timestamptz(Some(value)))
        .map(|time| time.to_utc())
        .context("invalid UTC timestamp")
}

#[cfg(test)]
pub(crate) fn cancelled_binding_publication()
-> anyhow::Result<crate::plugin::VendorPublicationFence> {
    use stravia_runtime_contract::{CancellationToken, Deadline};
    let operation =
        crate::plugin::lifecycle::VendorOperationTracker::default().begin("pg18-binding")?;
    let caller = CancellationToken::new();
    caller.cancel();
    Ok(operation.publication_fence(
        caller,
        Deadline::from_now(std::time::Duration::from_secs(60)),
    ))
}

#[derive(Clone)]
pub struct Pg18DomainStore {
    pub(super) pool: DbPool,
    plugin_store: crate::plugin::PluginStore,
    route_snapshot: super::RouteSnapshotCache,
    before_key_deleted: Arc<OnceLock<Arc<dyn BeforeKeyDeletedHook>>>,
}

impl Pg18DomainStore {
    pub fn new(pool: DbPool) -> Self {
        Self {
            plugin_store: crate::plugin::PluginStore::pg18(pool.clone()),
            route_snapshot: Default::default(),
            pool,
            before_key_deleted: Default::default(),
        }
    }
    /// 构造时绑定一次；已安装时会 panic，晚绑请用 `install_before_key_deleted`。
    pub fn with_before_key_deleted(self, hook: Arc<dyn BeforeKeyDeletedHook>) -> Self {
        self.install_before_key_deleted(hook)
            .expect("before key deleted hook must be unset during construction");
        self
    }
    /// 在外键级联删除之前，同事务登记外部资源回收任务。
    pub fn install_before_key_deleted(
        &self,
        hook: Arc<dyn BeforeKeyDeletedHook>,
    ) -> anyhow::Result<()> {
        self.before_key_deleted
            .set(hook)
            .map_err(|_| anyhow::anyhow!("before key deleted hook already installed"))
    }
    pub async fn connect(config: PgPoolConfig) -> anyhow::Result<Self> {
        Ok(Self::new(DbPool::connect(config).await?))
    }
    pub fn instance_window(
        &self,
        instance: impl Into<Arc<str>>,
        mode: stravia_runtime_contract::usage::FreeWindowMode,
    ) -> crate::instance_window::store_pg18::Pg18Window {
        crate::instance_window::store_pg18::Pg18Window::new(self.pool.clone(), instance, mode)
    }
    pub fn settings(&self) -> &dyn SettingsStore {
        self
    }
    pub fn admin_identity(&self) -> &dyn AdminIdentityStore {
        self
    }
    pub fn api_keys(&self) -> &dyn ApiKeyStore {
        self
    }
    pub fn auth_access(&self) -> &dyn AuthAccessStore {
        self
    }
    pub fn prompt_admissions(&self) -> &dyn super::traits::PromptAdmissionStore {
        self
    }
    pub fn projects(&self) -> &dyn ProjectStore {
        self
    }
    pub fn providers(&self) -> &dyn super::traits::ProviderStore {
        self
    }
    pub fn provider_models(&self) -> &dyn super::traits::ProviderModelStore {
        self
    }
    pub fn routes(&self) -> &dyn super::traits::RouteStore {
        self
    }
    pub fn web_providers(&self) -> &dyn super::traits::WebProviderStore {
        self
    }
    pub fn workers(&self) -> &dyn super::traits::WorkerStore {
        self
    }
    pub fn oauth_credentials(&self) -> &dyn OAuthCredentialStore {
        self
    }
}

impl Storage for Pg18DomainStore {
    fn prompt_admissions(&self) -> Arc<dyn PromptAdmissionStore> {
        Arc::new(self.clone())
    }
    fn vendor_plugins(&self) -> &crate::plugin::PluginStore {
        &self.plugin_store
    }
    fn providers(&self) -> &dyn ProviderStore {
        self
    }
    fn web_providers(&self) -> Option<&dyn WebProviderStore> {
        Some(self)
    }
    fn routes(&self) -> &dyn RouteStore {
        self
    }
    fn fingerprints(&self) -> &dyn super::FingerprintStore {
        self
    }
    fn provider_models(&self) -> &dyn ProviderModelStore {
        self
    }
    fn audio_transcript_derivatives(&self) -> &dyn AudioTranscriptDerivativeStore {
        self
    }
    fn money(&self) -> &dyn MoneyStore {
        self
    }
    fn projects(&self) -> Option<&dyn ProjectStore> {
        Some(self)
    }
    fn api_keys(&self) -> Option<&dyn ApiKeyStore> {
        Some(self)
    }
    fn auth(&self) -> Option<&dyn AuthAccessStore> {
        Some(self)
    }
    fn admin_identity(&self) -> Option<&dyn AdminIdentityStore> {
        Some(self)
    }
    fn cli_grants(&self) -> Option<&dyn super::cli_grants::CliGrantStore> {
        Some(self)
    }
    fn usage_stats(&self) -> &dyn UsageStatsStore {
        self
    }
    fn oauth_credentials(&self) -> &dyn OAuthCredentialStore {
        self
    }
    fn bootstrap(&self) -> &dyn StorageBootstrap {
        self
    }
}
