//! PG 18 v2 的独立领域入口，不接管 v1 的 `Storage` 或迁移路径。
use super::traits::{
    AdminIdentityStore, ApiKeyStore, AuthAccessStore, OAuthCredentialStore, ProjectStore,
    SettingsStore, StorageBackend, StorageBootstrap, StorageHealth,
};
use anyhow::Context;
use async_trait::async_trait;
use sqlx::Postgres;
use std::sync::Arc;
use stravia_db::{DbPool, PgPoolConfig, map_sqlx_error};
use stravia_runtime_contract::usage::BeforeKeyDeletedHook;

mod admin_identity;
mod api_keys;
pub mod artifact_derivatives;
mod bootstrap;
pub mod domain3_gc;
pub mod ephemeral_auth_flows;
pub mod native_compactions;
mod oauth;
pub mod plugins;
mod projects;
mod prompt_admissions;
pub mod provider_allowances;
mod provider_models;
mod providers;
mod routes;
pub mod routing_availability;
pub mod rpm_window_counters;
mod settings;
mod spends;
pub mod turn_nodes;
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
    pool: DbPool,
    before_key_deleted: Option<Arc<dyn BeforeKeyDeletedHook>>,
}

impl Pg18DomainStore {
    pub fn new(pool: DbPool) -> Self {
        Self {
            pool,
            before_key_deleted: None,
        }
    }
    /// 在外键级联删除之前，同事务登记外部资源回收任务。
    pub fn with_before_key_deleted(mut self, hook: Arc<dyn BeforeKeyDeletedHook>) -> Self {
        self.before_key_deleted = Some(hook);
        self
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
