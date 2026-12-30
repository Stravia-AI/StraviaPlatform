#[cfg(any(test, feature = "test-support"))]
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use bytes::Bytes;
use serde::{Deserialize, Serialize};
#[allow(unused_imports)]
use stravia_vendor_sdk::state::MAX_PAYLOAD_BYTES;

#[cfg(any(test, feature = "test-support"))]
use tokio::sync::RwLock;

#[cfg(any(test, feature = "test-support"))]
use crate::{
    db::models::Provider, provider_models::ProviderModelRecord,
    storage::memory::MemoryOAuthCredentialStore,
};

mod admission;
mod atomic_cells;
#[path = "../atomic_journal.rs"]
pub(crate) mod atomic_journal;
#[path = "../atomic_journal_gc.rs"]
mod atomic_journal_gc;
#[cfg(test)]
#[path = "../atomic_journal_tests.rs"]
mod atomic_journal_tests;
mod atomic_lineage;
#[path = "../atomic_retention.rs"]
mod atomic_retention;
#[cfg(test)]
#[path = "../atomic_state_tests.rs"]
mod atomic_state_tests;
#[cfg(test)]
#[path = "../atomic_test_fixtures.rs"]
mod atomic_test_fixtures;
mod automatic;
mod marketplace;
mod model_turns;
mod packages;
pub(crate) mod sqlite_batch;
#[cfg(test)]
mod tests;

#[cfg(any(test, feature = "test-support"))]
use atomic_lineage::validate_memory_atomic_mirror;
pub(crate) use atomic_lineage::{
    checkpoint_atomic_state_in_tx_postgres, checkpoint_atomic_state_in_tx_sqlite,
};
pub(super) use automatic::{AutomaticInstall, FAILED_BATCH, batch_key, status_key};
pub(super) use marketplace::EvaluationCommitUnknown;
pub(crate) use model_turns::{
    EffectiveProvider, ModelTurnCursor, apply_pending_model_turns_in_tx_postgres,
    apply_pending_model_turns_in_tx_sqlite,
};
pub(crate) use packages::has_plugin_model_metadata;

/// Storage-backed vendor plugin packages and their provider-scoped state.
#[derive(Clone)]
pub struct PluginStore {
    pg18_pool: Option<Arc<stravia_db::DbPool>>,
    backend: PluginStoreBackend,
    sqlite_admissions: Arc<sqlite_batch::Groups<admission::Admission>>,
    config_projection: Option<Arc<crate::runtime_config::Projection>>,
    volatile_store: Arc<std::sync::RwLock<Option<super::volatile_state::VolatileStore>>>,
}

#[derive(Clone)]
enum PluginStoreBackend {
    #[cfg(any(test, feature = "test-support"))]
    Memory(MemoryPluginStore),
    Sqlite(sqlx::SqlitePool),
    Postgres(sqlx::PgPool),
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Clone)]
struct MemoryPluginStore {
    providers: Arc<RwLock<Vec<Provider>>>,
    provider_models: Arc<RwLock<Vec<ProviderModelRecord>>>,
    oauth_credentials: Arc<MemoryOAuthCredentialStore>,
    data: Arc<RwLock<MemoryPluginData>>,
    settings: Arc<RwLock<Vec<(String, String)>>>,
    history_pool: Arc<std::sync::RwLock<Option<sqlx::SqlitePool>>>,
    fallback_epoch: Arc<std::sync::atomic::AtomicI64>,
}

#[cfg(any(test, feature = "test-support"))]
type AtomicLineageCells = HashMap<(String, String), BTreeSet<(String, String, String)>>;
#[cfg(any(test, feature = "test-support"))]
type BoundaryFactCandidates =
    HashMap<(String, String, String, i64, String, String), BTreeSet<String>>;

#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
struct MemoryPluginData {
    installed: BTreeMap<String, InstalledPlugin>,
    private_state: HashMap<String, MemoryPrivateState>,
    recovery: BTreeSet<(String, String)>,
    marketplace: marketplace::MemoryMarketplace,
    atomic_revision: i64,
    atomic_provider_fences: HashMap<String, i64>,
    atomic_cells: HashMap<(String, String, String, String, String), AtomicStateSnapshot>,
    atomic_lineage_cells: AtomicLineageCells,
    atomic_lineages: HashMap<(String, String), i64>,
    atomic_lineage_epochs: HashMap<(String, String), i64>,
    atomic_leases: HashMap<(String, String, String), i64>,
    atomic_checkpoints: HashMap<(String, String), MemoryAtomicCheckpoint>,
    journal_nodes: HashMap<String, atomic_journal::MemoryJournalNode>,
    journal_pins: HashMap<(String, String, String, String), u64>,
    boundary_facts: HashMap<String, atomic_journal::MemoryBoundaryFact>,
    boundary_fact_candidates: BoundaryFactCandidates,
    atomic_lineage_boundary_heads: HashMap<(String, String), String>,
    atomic_lineage_cursors: HashMap<(String, String), ModelTurnCursor>,
    atomic_lineage_branched: HashMap<(String, String), bool>,
}

#[cfg(any(test, feature = "test-support"))]
struct MemoryAtomicCheckpoint {
    admission_id: String,
    lease_id: String,
    created_at_ms: i64,
    boundary_head: Option<String>,
    model_turn_cursor: Option<ModelTurnCursor>,
    fork_count: i64,
    cells: Vec<((String, String, String), AtomicStateSnapshot)>,
}

pub(crate) struct AtomicStateKey<'a> {
    pub vendor_id: &'a str,
    pub provider_id: &'a str,
    pub data_epoch: i64,
    pub principal: Option<&'a str>,
    pub admission: Option<&'a str>,
    pub lease: Option<&'a str>,
    pub key: &'a str,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct AtomicStateSnapshot {
    pub revision: u64,
    pub payload: Option<Vec<u8>>,
    pub journal_head: Option<String>,
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Clone)]
struct MemoryPrivateState {
    vendor_id: String,
    format_version: String,
    payload: Vec<u8>,
}

#[derive(Clone, sqlx::FromRow)]
pub(crate) struct InstalledPlugin {
    pub vendor_id: String,
    pub version: String,
    pub source: String,
    pub descriptor: String,
    /// 仅在导入与内存存储中保留字节；SQL 只存摘要，随附包从程序内存读取，本地包从实例目录读取。
    #[sqlx(skip)]
    pub component: Bytes,
    pub digest: String,
    pub revision: i64,
    pub data_epoch: i64,
    pub installed_at: i64,
    pub origin: Option<String>,
}

impl InstalledPlugin {
    pub(crate) fn is_fallback(&self) -> bool {
        #[derive(Deserialize)]
        struct Role {
            kind: stravia_vendor_sdk::VendorKind,
        }
        serde_json::from_str::<Role>(&self.descriptor)
            .is_ok_and(|role| role.kind == stravia_vendor_sdk::VendorKind::Fallback)
    }
}

/// 目录覆盖只影响展示，不改变安装身份。同步已加载包时从运行时取得角色，避免重解析描述符。
#[derive(PartialEq, Eq, sqlx::FromRow)]
pub(crate) struct InstallIdentity {
    pub vendor_id: String,
    pub is_fallback: bool,
    revision: i64,
    digest: String,
    source: String,
    origin: Option<String>,
    data_epoch: i64,
    version: String,
}

impl InstallIdentity {
    pub(crate) fn new(record: &InstalledPlugin, is_fallback: bool) -> Self {
        Self {
            vendor_id: record.vendor_id.clone(),
            is_fallback,
            revision: record.revision,
            digest: record.digest.clone(),
            source: record.source.clone(),
            origin: record.origin.clone(),
            data_epoch: record.data_epoch,
            version: record.version.clone(),
        }
    }
}

impl From<&InstalledPlugin> for InstallIdentity {
    fn from(record: &InstalledPlugin) -> Self {
        Self::new(record, record.is_fallback())
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(super) fn resolve_installed_plugin<'a>(
    installed: &'a BTreeMap<String, InstalledPlugin>,
    vendor_id: &str,
) -> Option<&'a InstalledPlugin> {
    installed
        .get(vendor_id)
        .or_else(|| installed.values().find(|plugin| plugin.is_fallback()))
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct DataReset {
    pub provider_id: String,
    pub options: bool,
    pub credentials: bool,
    pub models: bool,
    pub private_state: bool,
}

pub(crate) struct ProviderReset {
    pub impact: DataReset,
    pub expected_vendor: String,
    /// 已按新声明分类；凭据重置不能删除原来混存的普通连接配置。
    pub retained_adapter_credentials: String,
    pub retained_options: String,
}

#[derive(Debug, thiserror::Error)]
pub enum PluginStorageError {
    #[error("plugin or provider changed; review the update again")]
    Changed,
    #[error("plugin source signing key has changed")]
    KeyChanged,
    #[error("plugin version was observed with different content")]
    VersionConflict,
    #[error("plugin operation is no longer current")]
    StaleOperation,
    #[error("plugin state lineage is unavailable")]
    MissingLineage,
    #[error("plugin state limit exceeded")]
    Limit,
    #[error("plugin storage operation failed")]
    Storage,
}

pub(super) fn parse_install_origin(
    next: &InstalledPlugin,
) -> Result<Option<crate::plugin::types::PluginInstallOrigin>, PluginStorageError> {
    next.origin
        .as_deref()
        .map(|json| serde_json::from_str(json).map_err(|_| PluginStorageError::Storage))
        .transpose()
}

fn storage_error(_: sqlx::Error) -> PluginStorageError {
    // 数据库错误可能包含秘密绑定值，不跨管理/插件接口传播原始错误。
    PluginStorageError::Storage
}

impl PluginStore {
    pub(crate) fn is_sql_backed(&self) -> bool {
        matches!(
            self.backend,
            PluginStoreBackend::Sqlite(_) | PluginStoreBackend::Postgres(_)
        )
    }

    pub(crate) fn attach_volatile_store(&self, store: super::volatile_state::VolatileStore) {
        *self
            .volatile_store
            .write()
            .expect("volatile store lock poisoned") = Some(store);
    }

    pub(crate) fn volatile_store(&self) -> Option<super::volatile_state::VolatileStore> {
        self.volatile_store
            .read()
            .expect("volatile store lock poisoned")
            .clone()
    }

    pub(crate) fn with_config_projection(
        &self,
        projection: Arc<crate::runtime_config::Projection>,
    ) -> Self {
        Self {
            pg18_pool: self.pg18_pool.clone(),
            backend: self.backend.clone(),
            config_projection: Some(projection),
            volatile_store: self.volatile_store.clone(),
            sqlite_admissions: self.sqlite_admissions.clone(),
        }
    }

    pub(crate) fn is_persistent(&self) -> bool {
        self.is_sql_backed()
    }

    pub(super) fn pg18_store(&self) -> anyhow::Result<crate::storage::pg18::Pg18DomainStore> {
        let db = self
            .pg18_pool
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("PostgreSQL 18 storage required"))?;
        Ok(crate::storage::pg18::Pg18DomainStore::new(db.clone()))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn memory(
        providers: Arc<RwLock<Vec<Provider>>>,
        provider_models: Arc<RwLock<Vec<ProviderModelRecord>>>,
        oauth_credentials: Arc<MemoryOAuthCredentialStore>,
        fallback_epoch: Arc<std::sync::atomic::AtomicI64>,
        settings: Arc<RwLock<Vec<(String, String)>>>,
    ) -> Self {
        Self {
            pg18_pool: None,
            backend: PluginStoreBackend::Memory(MemoryPluginStore {
                providers,
                provider_models,
                oauth_credentials,
                data: Arc::new(RwLock::new(MemoryPluginData::default())),
                settings,
                history_pool: Arc::new(std::sync::RwLock::new(None)),
                fallback_epoch,
            }),
            config_projection: None,
            volatile_store: Arc::new(std::sync::RwLock::new(None)),
            sqlite_admissions: Default::default(),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) async fn remove_memory_provider_data(&self, provider_id: &str) {
        let PluginStoreBackend::Memory(store) = &self.backend else {
            unreachable!("memory provider cleanup requires the memory plugin backend");
        };
        let mut data = store.data.write().await;
        data.private_state.remove(provider_id);
        data.atomic_provider_fences.remove(provider_id);
        data.atomic_cells
            .retain(|(_, provider, _, _, _), _| provider != provider_id);
        data.atomic_lineage_cells.retain(|_, cells| {
            cells.retain(|(_, provider, _)| provider != provider_id);
            !cells.is_empty()
        });
        for cells in data.atomic_checkpoints.values_mut() {
            cells
                .cells
                .retain(|((_, provider, _), _)| provider != provider_id);
        }
        data.recovery
            .retain(|(candidate, _)| candidate != provider_id);
    }

    pub(crate) fn sqlite(pool: sqlx::SqlitePool) -> Self {
        Self {
            pg18_pool: None,
            backend: PluginStoreBackend::Sqlite(pool),
            config_projection: None,
            volatile_store: Arc::new(std::sync::RwLock::new(None)),
            sqlite_admissions: Default::default(),
        }
    }

    pub(crate) fn pg18(pool: stravia_db::DbPool) -> Self {
        let postgres = Self::postgres(sqlx::PgPool::from_native(pool.primary().clone()));
        Self {
            pg18_pool: Some(Arc::new(pool)),
            ..postgres
        }
    }

    pub(crate) fn postgres(pool: sqlx::PgPool) -> Self {
        Self {
            pg18_pool: None,
            backend: PluginStoreBackend::Postgres(pool),
            config_projection: None,
            volatile_store: Arc::new(std::sync::RwLock::new(None)),
            sqlite_admissions: Default::default(),
        }
    }
}
