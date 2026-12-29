//! Gateway 的持久化装配。配置启动与注入存储都从同一个 bootstrap 取得后端。
use std::sync::Arc;

use sqlx::{PgPool, SqlitePool};
use stravia_credential_protection::{
    SqlCustomRuleStore,
    store::{MappingStore, SqlMappingStore},
};
use stravia_media::MediaDerivativeStore;
use stravia_runtime_contract::{artifact::ArtifactStore, usage::FreeWindowMode};

use super::{DynStorage, pg18::Pg18DomainStore};
use crate::{
    agent::{AgentDefinitionRegistry, LocalArtifactStore, upload_grant::UploadGrantIssuer},
    compaction::Compaction,
    data_paths::DataPaths,
    gateway::RuntimeStorageKind,
    history_marker::{HistoryMarkerStore, SqlHistoryMarkerStore},
    history_retention::HistoryRetention,
    instance_window::Window,
    media::{ArtifactHost, SqliteMediaMappings},
    turn_chain::SqlTurnChainStore,
};

/// 仅供 StorageBootstrap 传递，宿主无需接触底层池类型。
pub struct PersistenceBackend(Backend);

enum Backend {
    Sqlite(SqlitePool),
    Pg18 {
        store: Arc<Pg18DomainStore>,
        primary: PgPool,
    },
}

impl PersistenceBackend {
    pub(super) fn sqlite(pool: SqlitePool) -> Self {
        Self(Backend::Sqlite(pool))
    }

    pub(super) fn pg18(store: Pg18DomainStore) -> Self {
        let primary = PgPool::from_native(store.pool.primary().clone());
        Self(Backend::Pg18 {
            store: Arc::new(store),
            primary,
        })
    }

    pub(crate) fn is_pg18(&self) -> bool {
        matches!(self.0, Backend::Pg18 { .. })
    }
}

pub(crate) struct PersistenceRuntime {
    pub storage: DynStorage,
    pub kind: RuntimeStorageKind,
    pub pg18_availability: bool,
    backend: Backend,
}

pub(crate) struct DomainStores {
    pub turn_chains: Arc<SqlTurnChainStore>,
    pub history_markers: Arc<dyn HistoryMarkerStore>,
    pub mappings: Arc<dyn MappingStore>,
    pub custom_rules: Arc<SqlCustomRuleStore>,
    pub compaction: Compaction,
    pub agent_definitions: AgentDefinitionRegistry,
    pub artifact_store: Option<Arc<dyn ArtifactStore>>,
    pub media_derivatives: Option<Arc<MediaDerivativeStore>>,
}

impl PersistenceRuntime {
    pub async fn new(storage: DynStorage) -> anyhow::Result<Self> {
        let (kind, backend) = match storage.bootstrap().persistence_backend()? {
            Some(backend) => {
                let kind = if backend.is_pg18() {
                    RuntimeStorageKind::Postgres
                } else {
                    RuntimeStorageKind::Sqlite
                };
                (kind, backend.0)
            }
            #[cfg(not(any(test, feature = "test-support")))]
            None => anyhow::bail!("storage bootstrap did not provide a persistence backend"),
            #[cfg(any(test, feature = "test-support"))]
            None => {
                // 内存后端只为历史、原子状态等提供临时 SQL，不启用持久制品。
                let pool = memory_history().await?;
                storage
                    .vendor_plugins()
                    .attach_atomic_history_pool(pool.clone(), storage.prompt_admissions().as_ref())
                    .await?;
                (RuntimeStorageKind::Memory, Backend::Sqlite(pool))
            }
        };
        Ok(Self {
            storage,
            kind,
            pg18_availability: false,
            backend,
        })
    }

    pub fn install_before_key_deleted(
        &self,
        hook: Arc<dyn crate::BeforeKeyDeletedHook>,
    ) -> anyhow::Result<()> {
        match &self.backend {
            Backend::Pg18 { store, .. } => store.install_before_key_deleted(hook),
            Backend::Sqlite(_) => anyhow::bail!("before key deleted hook requires PostgreSQL 18"),
        }
    }

    pub fn db(&self) -> Option<&stravia_db::DbPool> {
        match &self.backend {
            Backend::Pg18 { store, .. } => Some(&store.pool),
            Backend::Sqlite(_) => None,
        }
    }

    pub fn history_sqlite(&self) -> Option<&SqlitePool> {
        match &self.backend {
            Backend::Sqlite(pool) => Some(pool),
            Backend::Pg18 { .. } => None,
        }
    }

    pub fn sqlite_pool(&self) -> Option<&SqlitePool> {
        self.history_sqlite()
            .filter(|_| self.kind == RuntimeStorageKind::Sqlite)
    }

    pub fn postgres_pool(&self) -> Option<&PgPool> {
        match &self.backend {
            Backend::Pg18 { primary, .. } => Some(primary),
            Backend::Sqlite(_) => None,
        }
    }

    pub async fn upload_grants(&self) -> anyhow::Result<Arc<UploadGrantIssuer>> {
        Ok(Arc::new(
            UploadGrantIssuer::load(self.history_sqlite(), self.postgres_pool()).await?,
        ))
    }

    pub fn instance_window(&self, instance: Arc<str>, mode: FreeWindowMode) -> Arc<Window> {
        Arc::new(Window::new(
            instance,
            self.history_sqlite().cloned(),
            self.postgres_pool().cloned(),
            mode,
        ))
    }

    pub fn domains(&self, retention: HistoryRetention, paths: &DataPaths) -> DomainStores {
        match &self.backend {
            Backend::Sqlite(pool) => {
                let mut domains = DomainStores {
                    turn_chains: Arc::new(SqlTurnChainStore::sqlite(pool.clone(), retention)),
                    history_markers: Arc::new(SqlHistoryMarkerStore::sqlite(pool.clone())),
                    mappings: Arc::new(SqlMappingStore::sqlite(pool.clone())),
                    custom_rules: Arc::new(SqlCustomRuleStore::sqlite(pool.clone())),
                    compaction: Compaction::sqlite(pool.clone()),
                    agent_definitions: AgentDefinitionRegistry::default(),
                    artifact_store: None,
                    media_derivatives: None,
                };
                if self.kind == RuntimeStorageKind::Sqlite {
                    let local =
                        Arc::new(LocalArtifactStore::sqlite(pool.clone(), paths.artifacts()));
                    domains.agent_definitions = AgentDefinitionRegistry::sqlite(pool.clone());
                    domains.artifact_store = Some(local.clone());
                    domains.media_derivatives = Some(Arc::new(MediaDerivativeStore::new(
                        Arc::new(SqliteMediaMappings(pool.clone())),
                        Arc::new(ArtifactHost(local)),
                    )));
                }
                domains
            }
            Backend::Pg18 {
                store,
                primary: pool,
            } => {
                let local = Arc::new(LocalArtifactStore::postgres(
                    pool.clone(),
                    paths.artifacts(),
                ));
                DomainStores {
                    turn_chains: Arc::new(SqlTurnChainStore::postgres(pool.clone(), retention)),
                    history_markers: Arc::new(SqlHistoryMarkerStore::postgres(pool.clone())),
                    mappings: Arc::new(SqlMappingStore::postgres(pool.clone())),
                    custom_rules: Arc::new(SqlCustomRuleStore::postgres(pool.clone())),
                    compaction: Compaction::postgres(pool.clone()),
                    agent_definitions: AgentDefinitionRegistry::postgres(pool.clone()),
                    artifact_store: Some(local.clone()),
                    media_derivatives: Some(Arc::new(MediaDerivativeStore::new(
                        store.clone(),
                        Arc::new(ArtifactHost(local)),
                    ))),
                }
            }
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
async fn memory_history() -> anyhow::Result<SqlitePool> {
    if crate::test_support::is_shared_test_cache_active() {
        return Box::pin(crate::test_support::migrated_sqlite_pool()).await;
    }
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .require_write_lease()
        .connect("sqlite::memory:")
        .await?;
    crate::migrations::migrate_sqlite(&pool, None).await?;
    Ok(pool)
}
