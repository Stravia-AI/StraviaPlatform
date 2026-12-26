use std::sync::Arc;

use anyhow::Context;
use async_trait::async_trait;
use sqlx::{Pool, Postgres, postgres::PgPoolOptions};
use std::time::Duration;

use crate::db::models::{
    ApiKey, ApiKeyStats, ApiKeyWithBindings, CreateApiKey, CreateProviderRecord,
    DEFAULT_FIRST_TOKEN_TIMEOUT_MS, DEFAULT_TARGET_COOLDOWN_MS, DEFAULT_TARGET_PRIORITY,
    DEFAULT_TARGET_RETRY_BUDGET, ModelStats, OAuthCredential, ProjectStats, Provider,
    ProviderCredentialVersion, ProviderStats, PutRoute, RouteConfig, StatsOverview, StatsSeries,
    TargetConfig, UpdateApiKey, UpdateProvider, UpsertOAuthCredential, WorkerStats,
    is_valid_provider_auth_mode,
};
use crate::plugin::PluginStore;
use crate::storage::sql::config::SqlBackendConfig;
use crate::storage::traits::{
    AdminIdentityStore, ApiKeyAccessRecord, ApiKeyStore, AuthAccessStore, OAuthCredentialStore,
    ProjectAccessRecord, ProjectStore, ProviderConnectionCheckWrite, ProviderModelStore,
    ProviderStore, RouteStore, SettingsStore, Storage, StorageBackend, StorageBootstrap,
    StorageHealth, UsageStatsStore, WebProviderStore,
};
mod admin_identity;
mod fingerprints;
pub(crate) mod prompt_admissions;
mod provider_models;
mod web_providers;

use web_providers::PostgresWebProviderStore;

#[derive(Clone)]
pub struct PostgresAdapter {
    pool: Pool<Postgres>,
}

#[derive(Debug, Clone)]
pub struct PostgresHealth {
    pub can_connect: bool,
    pub schema_compatible: bool,
}

impl PostgresAdapter {
    pub async fn connect(config: SqlBackendConfig) -> anyhow::Result<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(config.max_connections)
            // 高并发下同一连接刚归还就被取走，省掉连续两次存活检查中的第二次。
            .ping_after_idle(Duration::from_millis(100))
            .acquire_time_level(log::LevelFilter::Debug)
            .min_connections(config.min_connections)
            .acquire_timeout(config.acquire_timeout)
            .idle_timeout(config.idle_timeout)
            .connect_with_serial_writer(&config.url)
            .await
            .context("failed to connect postgres")?;
        Ok(Self { pool })
    }

    pub fn pool(&self) -> &Pool<Postgres> {
        &self.pool
    }

    pub async fn ping(&self) -> anyhow::Result<()> {
        sqlx::query("SELECT 1").execute(&self.pool).await?;
        Ok(())
    }

    pub async fn health(&self) -> PostgresHealth {
        let can_connect = self.ping().await.is_ok();
        // schema_compatible: verify the final-state `models` table exists,
        // which confirms migrations have completed (routes → models rename done).
        let schema_compatible = if can_connect {
            pg_table_exists(&self.pool, "models").await.unwrap_or(false)
        } else {
            false
        };
        PostgresHealth {
            can_connect,
            schema_compatible,
        }
    }
}

#[derive(Clone)]
pub struct PostgresStorage {
    pool: Pool<Postgres>,
    plugin_store: PluginStore,
    provider_store: Arc<PostgresProviderStore>,
    web_provider_store: Arc<PostgresWebProviderStore>,
    model_store: Arc<PostgresRouteStore>,
    settings_store: Arc<PostgresSettingsStore>,
    project_store: Arc<PostgresProjectStore>,
    api_key_store: Arc<PostgresApiKeyStore>,
    auth_store: Arc<PostgresAuthAccessStore>,
    admin_identity_store: Arc<PostgresAdminIdentityStore>,
    oauth_credential_store: Arc<PostgresOAuthCredentialStore>,
    usage_stats_store: Arc<PostgresUsageStatsStore>,
    bootstrap: Arc<PostgresBootstrap>,
}

impl PostgresStorage {
    pub async fn connect(config: SqlBackendConfig) -> anyhow::Result<Self> {
        let adapter = PostgresAdapter::connect(config).await?;
        Ok(Self::from_pool(adapter.pool().clone()))
    }

    pub(crate) fn from_pool(pool: Pool<Postgres>) -> Self {
        let plugin_store = PluginStore::postgres(pool.clone());
        let provider_store = Arc::new(PostgresProviderStore {
            pool: pool.clone(),
            plugin_store: plugin_store.clone(),
        });
        let web_provider_store = Arc::new(PostgresWebProviderStore { pool: pool.clone() });
        let model_store = Arc::new(PostgresRouteStore { pool: pool.clone() });
        let settings_store = Arc::new(PostgresSettingsStore { pool: pool.clone() });
        let project_store = Arc::new(PostgresProjectStore { pool: pool.clone() });
        let api_key_store = Arc::new(PostgresApiKeyStore { pool: pool.clone() });
        let auth_store = Arc::new(PostgresAuthAccessStore { pool: pool.clone() });
        let admin_identity_store = Arc::new(PostgresAdminIdentityStore { pool: pool.clone() });
        let oauth_credential_store = Arc::new(PostgresOAuthCredentialStore { pool: pool.clone() });
        let usage_stats_store = Arc::new(PostgresUsageStatsStore {
            pool: pool.clone(),
            route_snapshot: crate::storage::RouteSnapshotCache::default(),
        });
        let bootstrap = Arc::new(PostgresBootstrap {
            adapter: PostgresAdapter { pool: pool.clone() },
        });
        Self {
            pool,
            plugin_store,
            provider_store,
            web_provider_store,
            model_store,
            settings_store,
            project_store,
            api_key_store,
            auth_store,
            admin_identity_store,
            oauth_credential_store,
            usage_stats_store,
            bootstrap,
        }
    }

    pub fn pool(&self) -> &Pool<Postgres> {
        &self.pool
    }
}

impl stravia_worker::WorkerStorage for PostgresStorage {
    fn settings(&self) -> &dyn SettingsStore {
        self.settings_store.as_ref()
    }

    fn workers(&self) -> &dyn crate::storage::traits::WorkerStore {
        self
    }
}

impl Storage for PostgresStorage {
    fn prompt_admissions(&self) -> Arc<dyn crate::storage::traits::PromptAdmissionStore> {
        Arc::new(self.clone())
    }
    fn vendor_plugins(&self) -> &PluginStore {
        &self.plugin_store
    }

    fn providers(&self) -> &dyn ProviderStore {
        self.provider_store.as_ref()
    }

    fn web_providers(&self) -> Option<&dyn WebProviderStore> {
        Some(self.web_provider_store.as_ref())
    }

    fn routes(&self) -> &dyn RouteStore {
        self.model_store.as_ref()
    }

    fn audio_transcript_derivatives(
        &self,
    ) -> &dyn crate::storage::traits::AudioTranscriptDerivativeStore {
        self
    }

    fn money(&self) -> &dyn crate::storage::traits::MoneyStore {
        self
    }

    fn fingerprints(&self) -> &dyn super::FingerprintStore {
        self
    }
    fn provider_models(&self) -> &dyn ProviderModelStore {
        self
    }

    fn projects(&self) -> Option<&dyn ProjectStore> {
        Some(self.project_store.as_ref())
    }

    fn api_keys(&self) -> Option<&dyn ApiKeyStore> {
        Some(self.api_key_store.as_ref())
    }

    fn auth(&self) -> Option<&dyn AuthAccessStore> {
        Some(self.auth_store.as_ref())
    }

    fn admin_identity(&self) -> Option<&dyn AdminIdentityStore> {
        Some(self.admin_identity_store.as_ref())
    }

    fn cli_grants(&self) -> Option<&dyn super::cli_grants::CliGrantStore> {
        Some(self)
    }

    fn usage_stats(&self) -> &dyn UsageStatsStore {
        self.usage_stats_store.as_ref()
    }

    fn oauth_credentials(&self) -> &dyn OAuthCredentialStore {
        self.oauth_credential_store.as_ref()
    }

    fn bootstrap(&self) -> &dyn StorageBootstrap {
        self.bootstrap.as_ref()
    }
}

mod api_keys;
mod bootstrap;
mod money;
mod oauth;
mod projects;
mod providers;
mod routes;
mod settings;
mod usage_stats;
mod workers;

use admin_identity::*;
use api_keys::*;
use bootstrap::*;
use oauth::*;
use projects::*;
use providers::*;
use routes::*;
use settings::*;
use usage_stats::*;
