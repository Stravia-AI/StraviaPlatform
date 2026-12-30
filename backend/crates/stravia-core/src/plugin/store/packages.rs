use crate::storage::pg18::{
    Pg18DomainStore,
    plugins::{PluginError, PrivateState},
};
#[cfg(any(test, feature = "test-support"))]
use std::collections::BTreeSet;

const PG18_INSTALLED: &str =
    "SELECT vendor_id,version,source,descriptor::text,digest,revision,data_epoch,
    floor(extract(epoch FROM installed_at)*1000)::bigint AS installed_at,origin FROM vendor_plugins
    WHERE ($1::text IS NULL OR vendor_id=$1) ORDER BY vendor_id";

fn package_error(error: PluginError) -> PluginStorageError {
    match error {
        PluginError::Stale | PluginError::Conflict => PluginStorageError::Changed,
        PluginError::Limit => PluginStorageError::Limit,
        _ => PluginStorageError::Storage,
    }
}

use crate::provider_models::ProviderModelMetadata;
#[cfg(any(test, feature = "test-support"))]
use crate::provider_models::{ProviderModelPresence, ProviderModelRecord};

use super::{
    AutomaticInstall, InstallIdentity, InstalledPlugin, PluginStorageError, PluginStore,
    PluginStoreBackend, ProviderReset, automatic, batch_key, parse_install_origin, status_key,
    storage_error,
};
#[cfg(any(test, feature = "test-support"))]
use super::{MemoryPluginStore, MemoryPrivateState, resolve_installed_plugin};

/// 仅这些字段由供应商插件发现流程拥有；规范、价格与人工选择均归 Core/用户所有。
pub(crate) fn has_plugin_model_metadata(metadata: &ProviderModelMetadata) -> bool {
    !metadata.extensions.is_empty()
        || metadata.provider.is_some()
        || metadata.experimental.is_some()
        || metadata.status.is_some()
}

fn clear_plugin_model_metadata(metadata: &mut ProviderModelMetadata) -> bool {
    if !has_plugin_model_metadata(metadata) {
        return false;
    }
    metadata.extensions.clear();
    metadata.provider = None;
    metadata.experimental = None;
    metadata.status = None;
    true
}

#[cfg(any(test, feature = "test-support"))]
pub(super) fn reset_memory_model(model: &mut ProviderModelRecord) -> bool {
    if !clear_plugin_model_metadata(&mut model.metadata) {
        return false;
    }
    if model.source_kind == crate::provider_models::ProviderModelSourceKind::Discovered {
        model.presence = ProviderModelPresence::Missing;
    }
    model.revision += 1;
    true
}

#[cfg(any(test, feature = "test-support"))]
async fn install_memory(
    store: &MemoryPluginStore,
    next: &InstalledPlugin,
    expected_revision: Option<i64>,
    resets: &[ProviderReset],
    automatic: Option<&AutomaticInstall<'_>>,
) -> Result<(), PluginStorageError> {
    // All multi-store memory mutations take locks in this order. Provider deletion
    // follows the same order before it reaches plugin data.
    let mut providers = store.providers.write().await;
    let mut provider_models = store.provider_models.write().await;
    let mut oauth_credentials = store.oauth_credentials.credentials.write().await;
    let mut data = store.data.write().await;

    if let Some(automatic) = automatic {
        let settings = store.settings.read().await;
        automatic.validate_settings(&settings, &next.vendor_id)?;
        automatic.validate_providers(providers.iter().map(|provider| {
            (
                provider.id.as_str(),
                provider.vendor.as_deref(),
                provider.revision,
            )
        }))?;
    }
    if let Some(origin) = parse_install_origin(next)? {
        let source = data
            .marketplace
            .sources
            .get(&origin.source_id)
            .ok_or(PluginStorageError::Changed)?;
        if let Some(automatic) = automatic {
            automatic.validate_install(next, data.installed.get(&next.vendor_id), source)?;
        }
        if !source.enabled
            || source.trust_revision != origin.trust_revision
            || source.repository_id != origin.repository_id
            || source.fingerprint != origin.public_key_fingerprint
        {
            return Err(PluginStorageError::Changed);
        }
        if source
            .error
            .as_ref()
            .is_some_and(|error| error.code == "key_changed")
        {
            return Err(PluginStorageError::KeyChanged);
        }
        if !data
            .marketplace
            .seen
            .get(&(
                origin.source_id.clone(),
                next.vendor_id.clone(),
                next.version.clone(),
            ))
            .is_some_and(|(digest, conflict)| !conflict && digest == &next.digest)
        {
            return Err(PluginStorageError::VersionConflict);
        }
    }

    if automatic.is_some() && (next.origin.is_none() || !resets.is_empty()) {
        return Err(PluginStorageError::Changed);
    }

    let revision_matches = match expected_revision {
        Some(expected) => data
            .installed
            .get(&next.vendor_id)
            .is_some_and(|installed| installed.revision == expected),
        None => !data.installed.contains_key(&next.vendor_id),
    };
    if !revision_matches {
        return Err(PluginStorageError::Changed);
    }
    if resets.iter().any(|reset| {
        providers
            .iter()
            .find(|provider| provider.id == reset.impact.provider_id)
            .and_then(|provider| provider.vendor.as_deref())
            != Some(reset.expected_vendor.as_str())
    }) {
        return Err(PluginStorageError::Changed);
    }

    if automatic.is_none() {
        store.clear_evaluation(&next.vendor_id).await;
    }
    for reset in resets {
        let impact = &reset.impact;
        let provider = providers
            .iter_mut()
            .find(|provider| provider.id == impact.provider_id)
            .expect("provider ownership was validated before memory plugin reset");
        if impact.options {
            provider.vendor_options.clone_from(&reset.retained_options);
        }
        if impact.options || impact.credentials {
            provider
                .adapter_credentials
                .clone_from(&reset.retained_adapter_credentials);
        }
        if impact.credentials {
            provider.api_key.clear();
            oauth_credentials.remove(&impact.provider_id);
        }
        if impact.models {
            for model in provider_models
                .iter_mut()
                .filter(|model| model.provider_id == impact.provider_id)
            {
                reset_memory_model(model);
            }
        }
        if impact.private_state
            && data
                .private_state
                .get(&impact.provider_id)
                .is_some_and(|state| state.vendor_id == reset.expected_vendor)
        {
            data.private_state.remove(&impact.provider_id);
        }
        if impact.private_state {
            data.atomic_provider_fences.remove(&impact.provider_id);
            let revoked_nodes: BTreeSet<_> = data
                .journal_nodes
                .iter()
                .filter(|(_, node)| {
                    node.vendor_id == reset.expected_vendor
                        && node.provider_id == impact.provider_id
                })
                .map(|(id, _)| id.clone())
                .collect();
            data.journal_pins
                .retain(|(_, _, _, node), _| !revoked_nodes.contains(node));
            data.atomic_cells.retain(|(vendor, provider, _, _, _), _| {
                vendor != &reset.expected_vendor || provider != &impact.provider_id
            });
            data.atomic_lineage_cells.retain(|_, cells| {
                cells.retain(|(vendor, provider, _)| {
                    vendor != &reset.expected_vendor || provider != &impact.provider_id
                });
                !cells.is_empty()
            });
            for cells in data.atomic_checkpoints.values_mut() {
                cells.cells.retain(|((vendor, provider, _), _)| {
                    vendor != &reset.expected_vendor || provider != &impact.provider_id
                });
            }
        }
        for (kind, reset_kind) in [
            ("options", impact.options),
            ("credentials", impact.credentials),
            ("models", impact.models),
        ] {
            if reset_kind {
                data.recovery
                    .insert((impact.provider_id.clone(), kind.to_string()));
            }
        }
    }
    data.installed.insert(next.vendor_id.clone(), next.clone());
    Ok(())
}

impl PluginStore {
    pub(in crate::plugin) async fn installed_ids(&self) -> Result<Vec<String>, PluginStorageError> {
        const SQL: &str = "SELECT vendor_id FROM vendor_plugins";
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                Ok(store.data.read().await.installed.keys().cloned().collect())
            }
            PluginStoreBackend::Sqlite(pool) => sqlx::query_scalar(SQL)
                .fetch_all(pool)
                .await
                .map_err(storage_error),
            PluginStoreBackend::Postgres(pool) => sqlx::query_scalar(SQL)
                .fetch_all(pool)
                .await
                .map_err(storage_error),
        }
    }

    /// 每次准入都从主库同一快照解析专属包或候选回退包，不能缓存专属包缺失。
    pub(crate) async fn resolve_installs(
        &self,
        vendor_id: &str,
    ) -> Result<Vec<InstallIdentity>, PluginStorageError> {
        if let Some(pool) = &self.pg18_pool {
            return sqlx::query_as(
                "SELECT vendor_id,version,source,origin,digest,revision,data_epoch,
                        (descriptor->>'kind'='fallback') IS TRUE AS is_fallback
                 FROM vendor_plugins WHERE vendor_id=$1 OR (
                    NOT EXISTS (SELECT FROM vendor_plugins WHERE vendor_id=$1)
                    AND descriptor->>'kind'='fallback') ORDER BY vendor_id",
            )
            .bind(vendor_id)
            .fetch_all(pool.primary())
            .await
            .map_err(storage_error);
        }
        if let Some(record) = self.get(vendor_id).await? {
            return Ok(vec![InstallIdentity::from(&record)]);
        }
        Ok(self
            .list()
            .await?
            .iter()
            .map(InstallIdentity::from)
            .filter(|identity| identity.is_fallback)
            .collect())
    }

    pub(crate) async fn list(&self) -> Result<Vec<InstalledPlugin>, PluginStorageError> {
        if let Some(pool) = &self.pg18_pool {
            return sqlx::query_as(PG18_INSTALLED)
                .bind(None::<&str>)
                .fetch_all(pool.primary())
                .await
                .map_err(storage_error);
        }
        const SQL: &str = "SELECT vendor_id, version, source, descriptor, digest, revision, data_epoch, installed_at, origin FROM vendor_plugins ORDER BY vendor_id";
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => Ok(store
                .data
                .read()
                .await
                .installed
                .values()
                .cloned()
                .collect()),
            PluginStoreBackend::Sqlite(pool) => sqlx::query_as(SQL)
                .fetch_all(pool)
                .await
                .map_err(storage_error),
            PluginStoreBackend::Postgres(pool) => sqlx::query_as(SQL)
                .fetch_all(pool)
                .await
                .map_err(storage_error),
        }
    }

    pub(crate) async fn get(
        &self,
        vendor_id: &str,
    ) -> Result<Option<InstalledPlugin>, PluginStorageError> {
        if let Some(pool) = &self.pg18_pool {
            return sqlx::query_as(PG18_INSTALLED)
                .bind(vendor_id)
                .fetch_optional(pool.primary())
                .await
                .map_err(storage_error);
        }
        const SQL: &str = "SELECT vendor_id, version, source, descriptor, digest, revision, data_epoch, installed_at, origin FROM vendor_plugins WHERE vendor_id = $1";
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                Ok(store.data.read().await.installed.get(vendor_id).cloned())
            }
            PluginStoreBackend::Sqlite(pool) => sqlx::query_as(SQL)
                .bind(vendor_id)
                .fetch_optional(pool)
                .await
                .map_err(storage_error),
            PluginStoreBackend::Postgres(pool) => sqlx::query_as(SQL)
                .bind(vendor_id)
                .fetch_optional(pool)
                .await
                .map_err(storage_error),
        }
    }

    /// 仅删除安装元数据；连接、凭据、模型、恢复标记与插件私有状态均留待重装兼容性检查。
    pub(crate) async fn uninstall(
        &self,
        vendor_id: &str,
        expected_revision: i64,
    ) -> Result<(), PluginStorageError> {
        let volatile = self.volatile_store();
        let guard = match &volatile {
            Some(store) => Some(store.lock().await),
            None => None,
        };
        let result = self.uninstall_inner(vendor_id, expected_revision).await;
        if result.is_ok() {
            if let Some(guard) = guard {
                guard.invalidate_vendor(vendor_id).await;
            }
            // v2 日志由 collect_plugin_state 按保留期回收。
            if self.pg18_pool.is_none() && self.sweep_atomic_journal().await.is_err() {
                tracing::warn!("atomic journal cleanup deferred");
            }
        }
        result
    }

    async fn uninstall_inner(
        &self,
        vendor_id: &str,
        expected_revision: i64,
    ) -> Result<(), PluginStorageError> {
        if let Some(pool) = &self.pg18_pool {
            return Pg18DomainStore::new(pool.as_ref().clone())
                .uninstall_plugin(vendor_id, expected_revision)
                .await
                .map_err(package_error);
        }
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                let mut data = store.data.write().await;
                if !data
                    .installed
                    .get(vendor_id)
                    .is_some_and(|installed| installed.revision == expected_revision)
                {
                    return Err(PluginStorageError::Changed);
                }
                store.clear_evaluation(vendor_id).await;
                data.installed.remove(vendor_id);
                Ok(())
            }
            PluginStoreBackend::Sqlite(pool) => {
                let mut tx = pool.begin_write().await.map_err(storage_error)?;
                let changed =
                    sqlx::query("DELETE FROM vendor_plugins WHERE vendor_id=$1 AND revision=$2")
                        .bind(vendor_id)
                        .bind(expected_revision)
                        .execute(&mut *tx)
                        .await
                        .map_err(storage_error)?
                        .rows_affected();
                if changed != 1 {
                    return Err(PluginStorageError::Changed);
                }
                automatic::clear_evaluation!(tx, vendor_id);
                tx.commit().await.map_err(storage_error)?;
                Ok(())
            }
            PluginStoreBackend::Postgres(pool) => {
                let mut tx = pool.begin().await.map_err(storage_error)?;
                sqlx::query("SELECT pg_advisory_xact_lock(7342179085017261)")
                    .execute(&mut *tx)
                    .await
                    .map_err(storage_error)?;
                let changed =
                    sqlx::query("DELETE FROM vendor_plugins WHERE vendor_id=$1 AND revision=$2")
                        .bind(vendor_id)
                        .bind(expected_revision)
                        .execute(&mut *tx)
                        .await
                        .map_err(storage_error)?
                        .rows_affected();
                if changed != 1 {
                    return Err(PluginStorageError::Changed);
                }
                automatic::clear_evaluation!(tx, vendor_id);
                tx.commit().await.map_err(storage_error)?;
                Ok(())
            }
        }
    }

    /// 包替换与预览确定的数据重置原子提交；调用者先持有供应商静默凭证。
    pub(crate) async fn install(
        &self,
        next: &InstalledPlugin,
        expected_revision: Option<i64>,
        resets: &[ProviderReset],
    ) -> Result<(), PluginStorageError> {
        self.install_authorized(next, expected_revision, resets, None)
            .await
    }

    /// Commits a same-origin, strictly higher market version without resetting
    /// data. SQL backends recheck policy revision, authorization, source trust
    /// and channel in the installation transaction. The caller must hold the
    /// manager settings lock for the memory backend. A stale authorization or
    /// installation returns `Changed` without modifying the installed package.
    pub(crate) async fn install_automatic(
        &self,
        next: &InstalledPlugin,
        expected_revision: Option<i64>,
        automatic: &AutomaticInstall<'_>,
    ) -> Result<(), PluginStorageError> {
        self.install_authorized(next, expected_revision, &[], Some(automatic))
            .await
    }

    async fn install_authorized(
        &self,
        next: &InstalledPlugin,
        expected_revision: Option<i64>,
        resets: &[ProviderReset],
        automatic: Option<&AutomaticInstall<'_>>,
    ) -> Result<(), PluginStorageError> {
        let volatile = self.volatile_store();
        let guard = match &volatile {
            Some(store) => Some(store.lock().await),
            None => None,
        };
        let previous_epoch = if guard.is_some() {
            self.get(&next.vendor_id)
                .await?
                .map(|plugin| plugin.data_epoch)
        } else {
            None
        };
        let mutation = self
            .config_projection
            .as_ref()
            .map(|projection| projection.begin());
        let result = self
            .install_inner(next, expected_revision, resets, automatic)
            .await;
        if result.is_ok()
            && let Some(guard) = &guard
        {
            if previous_epoch != Some(next.data_epoch) {
                guard.invalidate_vendor(&next.vendor_id).await;
            }
            for reset in resets.iter().filter(|reset| reset.impact.private_state) {
                guard
                    .invalidate_provider(&reset.expected_vendor, &reset.impact.provider_id)
                    .await;
            }
        }
        if let Some(mutation) = mutation {
            mutation.finish();
        }
        drop(guard);
        if result.is_ok()
            && resets.iter().any(|reset| reset.impact.private_state)
            && self.pg18_pool.is_none()
            && self.sweep_atomic_journal().await.is_err()
        {
            tracing::warn!("atomic journal cleanup deferred");
        }
        result
    }

    async fn install_inner(
        &self,
        next: &InstalledPlugin,
        expected_revision: Option<i64>,
        resets: &[ProviderReset],
        automatic: Option<&AutomaticInstall<'_>>,
    ) -> Result<(), PluginStorageError> {
        // 管理器提交后原样发布 next.revision，不能改用独立安装入口的序列号。
        // 复用同一事务的来源复检、自动更新授权和预览重置，仅切换 v2 列投影。
        let pg18 = self.pg18_pool.is_some();
        macro_rules! install {
    ($pool:expr, $lock:literal, $source:literal, $settings:literal, $configuration_lock:expr) => {{
        let mut tx = $pool.begin_write().await.map_err(storage_error)?;
        sqlx::query($lock).execute(&mut *tx).await.map_err(storage_error)?;
        if let Some(automatic) = automatic {
            let settings: Vec<(String, String)> = sqlx::query_as($settings)
                .bind(batch_key(&next.vendor_id))
                .fetch_all(&mut *tx).await.map_err(storage_error)?;
            automatic.validate_settings(&settings, &next.vendor_id)?;
            if next.origin.is_none() || !resets.is_empty() {
                return Err(PluginStorageError::Changed);
            }
            // PostgreSQL 的普通配置写入不取插件门锁；表级共享锁也覆盖新建与改绑。
            // SQLite 的 begin_write 已排除所有并发写入。
            if let Some(lock) = $configuration_lock {
                sqlx::query(lock).execute(&mut *tx).await.map_err(storage_error)?;
            }
            let providers: Vec<(String, Option<String>, i64)> = sqlx::query_as("SELECT id, vendor, revision FROM providers")
                .fetch_all(&mut *tx).await.map_err(storage_error)?;
            automatic.validate_providers(providers.iter().map(|(id, vendor, revision)| {
                (id.as_str(), vendor.as_deref(), *revision)
            }))?;
        }
        if let Some(origin) = parse_install_origin(next)? {
            let source: Option<(String, String, String, i64, bool)> = sqlx::query_as(if pg18 { "SELECT repository_id,fingerprint,source_json::text,trust_revision,enabled FROM vendor_plugin_sources WHERE id=$1 FOR UPDATE" } else { $source })
                .bind(&origin.source_id).fetch_optional(&mut *tx).await.map_err(storage_error)?;
            let Some((repository_id, fingerprint, json, revision, enabled)) = source else {
                return Err(PluginStorageError::Changed);
            };
            let source: crate::plugin::marketplace::PluginSourceSummary = serde_json::from_str(&json).map_err(|_| PluginStorageError::Storage)?;
            if let Some(automatic) = automatic {
                let previous: Option<InstalledPlugin> = sqlx::query_as(if pg18 { PG18_INSTALLED } else { "SELECT vendor_id, version, source, descriptor, digest, revision, data_epoch, installed_at, origin FROM vendor_plugins WHERE vendor_id=$1" })
                    .bind(&next.vendor_id).fetch_optional(&mut *tx).await.map_err(storage_error)?;
                automatic.validate_install(next, previous.as_ref(), &source)?;
            }
            if !enabled || revision != origin.trust_revision || repository_id != origin.repository_id.to_string()
                || fingerprint != origin.public_key_fingerprint {
                return Err(PluginStorageError::Changed);
            }
            if source.error.as_ref().is_some_and(|error| error.code == "key_changed") {
                return Err(PluginStorageError::KeyChanged);
            }
            let seen: Option<(String, bool)> = sqlx::query_as("SELECT digest, conflict FROM vendor_plugin_seen_digests WHERE source_id=$1 AND vendor_id=$2 AND version=$3")
                .bind(&origin.source_id).bind(&next.vendor_id).bind(&next.version)
                .fetch_optional(&mut *tx).await.map_err(storage_error)?;
            if !seen.is_some_and(|(digest, conflict)| !conflict && digest == next.digest) {
                return Err(PluginStorageError::VersionConflict);
            }
        }
        let changed = if let Some(expected) = expected_revision {
            sqlx::query(
                if pg18 {
                    "UPDATE vendor_plugins SET version=$2,source=$3,digest=$4,revision=$5,data_epoch=$6,installed_at=to_timestamp($7::bigint/1000.0),descriptor=$9::text::jsonb,origin=$10 WHERE vendor_id=$1 AND revision=$8 AND data_epoch<=$6"
                } else { "UPDATE vendor_plugins SET version=$2, source=$3, digest=$4, revision=$5, data_epoch=$6, installed_at=$7, descriptor=$9, origin=$10 WHERE vendor_id=$1 AND revision=$8" },
            )
            .bind(&next.vendor_id)
            .bind(&next.version)
            .bind(&next.source)
            .bind(&next.digest)
            .bind(next.revision)
            .bind(next.data_epoch)
            .bind(next.installed_at)
            .bind(expected)
            .bind(&next.descriptor)
            .bind(&next.origin)
            .execute(&mut *tx)
            .await
            .map_err(storage_error)?
            .rows_affected()
        } else {
            sqlx::query(
                if pg18 {
                    "INSERT INTO vendor_plugins(vendor_id,version,source,digest,revision,data_epoch,installed_at,descriptor,origin) VALUES ($1,$2,$3,$4,$5,$6,to_timestamp($7::bigint/1000.0),$8::text::jsonb,$9) ON CONFLICT(vendor_id) DO NOTHING"
                } else { "INSERT INTO vendor_plugins (vendor_id,version,source,digest,revision,data_epoch,installed_at,descriptor,origin) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9) ON CONFLICT(vendor_id) DO NOTHING" },
            )
            .bind(&next.vendor_id)
            .bind(&next.version)
            .bind(&next.source)
            .bind(&next.digest)
            .bind(next.revision)
            .bind(next.data_epoch)
            .bind(next.installed_at)
            .bind(&next.descriptor)
            .bind(&next.origin)
            .execute(&mut *tx)
            .await
            .map_err(storage_error)?
            .rows_affected()
        };
        if changed != 1 {
            return Err(PluginStorageError::Changed);
        }
        if automatic.is_none() {
            if pg18 {
                sqlx::query("DELETE FROM settings WHERE name='vendor_plugin_check:' || $1").bind(&next.vendor_id).execute(&mut *tx).await.map_err(storage_error)?;
            }
            automatic::clear_evaluation!(tx, &next.vendor_id);
        }
        for reset in resets {
            let impact = &reset.impact;
            let owner: Option<String> =
                sqlx::query_scalar("SELECT vendor FROM providers WHERE id=$1")
                    .bind(&impact.provider_id)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(storage_error)?
                    .flatten();
            if owner.as_deref() != Some(reset.expected_vendor.as_str()) {
                return Err(PluginStorageError::Changed);
            }
            if impact.options {
                sqlx::query(if pg18 { "UPDATE providers SET vendor_options=$2::text::jsonb WHERE id=$1" } else { "UPDATE providers SET vendor_options=$2 WHERE id=$1" })
                    .bind(&impact.provider_id)
                    .bind(&reset.retained_options)
                    .execute(&mut *tx)
                    .await
                    .map_err(storage_error)?;
            }
            if impact.options || impact.credentials {
                sqlx::query(if pg18 { "UPDATE providers SET adapter_credentials=$2::text::jsonb WHERE id=$1" } else { "UPDATE providers SET adapter_credentials=$2 WHERE id=$1" })
                    .bind(&impact.provider_id)
                    .bind(&reset.retained_adapter_credentials)
                    .execute(&mut *tx)
                    .await
                    .map_err(storage_error)?;
            }
            if impact.credentials {
                sqlx::query("UPDATE providers SET api_key='' WHERE id=$1")
                    .bind(&impact.provider_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(storage_error)?;
                sqlx::query("DELETE FROM provider_oauth_credentials WHERE provider_id=$1")
                    .bind(&impact.provider_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(storage_error)?;
            }
            if impact.models {
                let models: Vec<(
                    String,
                    String,
                    String,
                    sqlx::types::Json<ProviderModelMetadata>,
                )> = sqlx::query_as(
                    "SELECT model_id, source_kind, presence, metadata_json FROM provider_models WHERE provider_id=$1",
                )
                    .bind(&impact.provider_id)
                    .fetch_all(&mut *tx)
                    .await
                    .map_err(storage_error)?;
                for (model_id, source_kind, presence, mut metadata) in models {
                    if !clear_plugin_model_metadata(&mut metadata.0) {
                        continue;
                    }
                    let presence = if source_kind == "discovered" {
                        "missing"
                    } else {
                        presence.as_str()
                    };
                    sqlx::query(
                        "UPDATE provider_models SET metadata_json=$3, lifecycle_status=NULL, presence=$4, revision=revision+1 WHERE provider_id=$1 AND model_id=$2",
                    )
                    .bind(&impact.provider_id)
                    .bind(model_id)
                    .bind(metadata)
                    .bind(presence)
                    .execute(&mut *tx)
                    .await
                    .map_err(storage_error)?;
                }
            }
            if impact.private_state {
                sqlx::query("UPDATE vendor_atomic_provider_fences SET generation=generation+1 WHERE provider_id=$1").bind(&impact.provider_id).execute(&mut *tx).await.map_err(storage_error)?;
                sqlx::query("DELETE FROM vendor_atomic_journal_pins WHERE node_id IN (SELECT node_id FROM vendor_atomic_journal_nodes WHERE vendor_id=$1 AND provider_id=$2)")
                    .bind(&reset.expected_vendor).bind(&impact.provider_id).execute(&mut *tx).await.map_err(storage_error)?;
                for sql in ["DELETE FROM vendor_atomic_cells WHERE provider_id=$1 AND vendor_id=$2", "DELETE FROM vendor_atomic_checkpoint_cells WHERE provider_id=$1 AND vendor_id=$2"] {
                    sqlx::query(sql).bind(&impact.provider_id).bind(&reset.expected_vendor).execute(&mut *tx).await.map_err(storage_error)?;
                }
                sqlx::query("DELETE FROM vendor_private_state WHERE provider_id=$1 AND vendor_id=$2")
                    .bind(&impact.provider_id)
                    .bind(&reset.expected_vendor)
                    .execute(&mut *tx)
                    .await
                    .map_err(storage_error)?;
            }
            for (kind, reset) in [
                ("options", impact.options),
                ("credentials", impact.credentials),
                ("models", impact.models),
            ] {
                if reset {
                    sqlx::query(if pg18 { "UPDATE providers SET vendor_recovery_kinds=ARRAY(SELECT DISTINCT k FROM unnest(array_append(vendor_recovery_kinds,$2::text)) k ORDER BY k) WHERE id=$1" } else { "INSERT INTO vendor_data_recovery (provider_id,data_kind) VALUES ($1,$2) ON CONFLICT(provider_id,data_kind) DO NOTHING" })
                        .bind(&impact.provider_id)
                        .bind(kind)
                        .execute(&mut *tx)
                        .await
                        .map_err(storage_error)?;
                }
            }
        }
        tx.commit().await.map_err(storage_error)?;
        Ok(())
    }};
            }
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                install_memory(store, next, expected_revision, resets, automatic).await
            }
            PluginStoreBackend::Sqlite(pool) => install!(
                pool,
                "UPDATE vendor_atomic_revision SET revision=revision WHERE id=1",
                "SELECT repository_id, fingerprint, source_json, trust_revision, enabled FROM vendor_plugin_sources WHERE id=$1",
                "SELECT name, value FROM settings WHERE name IN ('vendor_plugin_auto_update_revision',$1)",
                None::<&str>
            ),
            PluginStoreBackend::Postgres(pool) => install!(
                pool,
                "SELECT pg_advisory_xact_lock(7342179085017261)",
                "SELECT repository_id, fingerprint, source_json, trust_revision, enabled FROM vendor_plugin_sources WHERE id=$1 FOR UPDATE",
                "SELECT name, value FROM settings WHERE name IN ('vendor_plugin_auto_update_revision',$1) FOR UPDATE",
                Some("LOCK TABLE providers IN SHARE MODE")
            ),
        }
    }

    pub(crate) async fn read_private_state(
        &self,
        vendor_id: &str,
        provider_id: &str,
    ) -> Result<Option<(String, Vec<u8>)>, PluginStorageError> {
        const SQL: &str = "SELECT s.format_version,s.payload FROM vendor_private_state s JOIN providers p ON p.id=s.provider_id WHERE s.provider_id=$1 AND s.vendor_id=$2 AND p.vendor=$2";
        macro_rules! read {
            ($pool:expr) => {
                sqlx::query_as(SQL)
                    .bind(provider_id)
                    .bind(vendor_id)
                    .fetch_optional($pool)
                    .await
            };
        }
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                let providers = store.providers.read().await;
                if providers
                    .iter()
                    .find(|provider| provider.id == provider_id)
                    .and_then(|provider| provider.vendor.as_deref())
                    != Some(vendor_id)
                {
                    return Ok(None);
                }
                let data = store.data.read().await;
                Ok(data.private_state.get(provider_id).and_then(|state| {
                    (state.vendor_id == vendor_id)
                        .then(|| (state.format_version.clone(), state.payload.clone()))
                }))
            }
            PluginStoreBackend::Sqlite(pool) => read!(pool).map_err(storage_error),
            PluginStoreBackend::Postgres(pool) => read!(pool).map_err(storage_error),
        }
    }

    pub(crate) async fn write_private_state(
        &self,
        vendor_id: &str,
        provider_id: &str,
        data_epoch: i64,
        format_version: &str,
        payload: &[u8],
    ) -> Result<(), PluginStorageError> {
        if let Some(pool) = &self.pg18_pool {
            let state = PrivateState {
                format: format_version.into(),
                payload: payload.to_vec(),
            };
            return Pg18DomainStore::new(pool.as_ref().clone())
                .write_plugin_state(vendor_id, provider_id, data_epoch, &state)
                .await
                .map_err(|e| {
                    if e == PluginError::Stale {
                        PluginStorageError::StaleOperation
                    } else {
                        package_error(e)
                    }
                });
        }
        const SQL: &str = "INSERT INTO vendor_private_state (provider_id,vendor_id,format_version,payload,updated_at)
    SELECT p.id,p.vendor,$4,$5,$6 FROM providers p
    JOIN vendor_plugins v ON v.vendor_id=COALESCE((SELECT d.vendor_id FROM vendor_plugins d WHERE d.vendor_id=p.vendor),(SELECT fb.vendor_id FROM vendor_plugins fb WHERE fb.descriptor LIKE '%\"kind\":\"fallback\"%' LIMIT 1))
    WHERE p.id=$1 AND p.vendor=$2 AND v.data_epoch=$3
    ON CONFLICT(provider_id) DO UPDATE SET vendor_id=excluded.vendor_id,format_version=excluded.format_version,payload=excluded.payload,updated_at=excluded.updated_at";
        macro_rules! write {
            ($pool:expr, $lock:literal) => {{
                let mut tx = $pool.begin_write().await.map_err(storage_error)?;
                // PostgreSQL 的 INSERT ... SELECT 可持有旧 MVCC 快照；
                // 与包切换锁住同一行，确保旧写入在重置之前提交或被拒绝。
                let current: Option<i64> = sqlx::query_scalar($lock)
                    .bind(vendor_id)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(storage_error)?;
                if current != Some(data_epoch) {
                    return Err(PluginStorageError::StaleOperation);
                }
                let changed = sqlx::query(SQL)
                    .bind(provider_id)
                    .bind(vendor_id)
                    .bind(data_epoch)
                    .bind(format_version)
                    .bind(payload)
                    .bind(chrono::Utc::now().timestamp_millis())
                    .execute(&mut *tx)
                    .await
                    .map_err(storage_error)?
                    .rows_affected();
                if changed != 1 {
                    return Err(PluginStorageError::StaleOperation);
                }
                tx.commit().await.map_err(storage_error)?;
                Ok(())
            }};
        }
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                let providers = store.providers.read().await;
                let mut data = store.data.write().await;
                let owner_matches = providers
                    .iter()
                    .find(|provider| provider.id == provider_id)
                    .and_then(|provider| provider.vendor.as_deref())
                    == Some(vendor_id);
                let epoch_matches = resolve_installed_plugin(&data.installed, vendor_id)
                    .is_some_and(|installed| installed.data_epoch == data_epoch);
                if !owner_matches || !epoch_matches {
                    return Err(PluginStorageError::StaleOperation);
                }
                data.private_state.insert(
                    provider_id.to_string(),
                    MemoryPrivateState {
                        vendor_id: vendor_id.to_string(),
                        format_version: format_version.to_string(),
                        payload: payload.to_vec(),
                    },
                );
                Ok(())
            }
            PluginStoreBackend::Sqlite(pool) => write!(
                pool,
                "SELECT data_epoch FROM vendor_plugins WHERE vendor_id=COALESCE((SELECT vendor_id FROM vendor_plugins WHERE vendor_id=$1),(SELECT fb.vendor_id FROM vendor_plugins fb WHERE fb.descriptor LIKE '%\"kind\":\"fallback\"%' LIMIT 1))"
            ),
            PluginStoreBackend::Postgres(pool) => write!(
                pool,
                "SELECT data_epoch FROM vendor_plugins WHERE vendor_id=COALESCE((SELECT vendor_id FROM vendor_plugins WHERE vendor_id=$1),(SELECT fb.vendor_id FROM vendor_plugins fb WHERE fb.descriptor LIKE '%\"kind\":\"fallback\"%' LIMIT 1)) FOR SHARE"
            ),
        }
    }

    pub(crate) async fn recovery(
        &self,
        provider_id: &str,
    ) -> Result<Vec<String>, PluginStorageError> {
        if let Some(pool) = &self.pg18_pool {
            return Pg18DomainStore::new(pool.as_ref().clone())
                .vendor_recovery_kinds(provider_id)
                .await
                .map_err(|_| PluginStorageError::Storage);
        }
        const SQL: &str =
            "SELECT data_kind FROM vendor_data_recovery WHERE provider_id=$1 ORDER BY data_kind";
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => Ok(store
                .data
                .read()
                .await
                .recovery
                .iter()
                .filter(|(candidate, _)| candidate == provider_id)
                .map(|(_, kind)| kind.clone())
                .collect()),
            PluginStoreBackend::Sqlite(pool) => sqlx::query_scalar(SQL)
                .bind(provider_id)
                .fetch_all(pool)
                .await
                .map_err(storage_error),
            PluginStoreBackend::Postgres(pool) => sqlx::query_scalar(SQL)
                .bind(provider_id)
                .fetch_all(pool)
                .await
                .map_err(storage_error),
        }
    }

    pub async fn recovered(&self, provider_id: &str, kind: &str) -> Result<(), PluginStorageError> {
        if let Some(pool) = &self.pg18_pool {
            return Pg18DomainStore::new(pool.as_ref().clone())
                .set_plugin_recovery(provider_id, kind, false)
                .await
                .map(|_| ())
                .map_err(package_error);
        }
        const SQL: &str = "DELETE FROM vendor_data_recovery WHERE provider_id=$1 AND data_kind=$2";
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                store
                    .data
                    .write()
                    .await
                    .recovery
                    .retain(|(candidate, data_kind)| candidate != provider_id || data_kind != kind);
                Ok(())
            }
            PluginStoreBackend::Sqlite(pool) => {
                let mut tx = pool.begin_write().await.map_err(storage_error)?;
                sqlx::query(SQL)
                    .bind(provider_id)
                    .bind(kind)
                    .execute(&mut *tx)
                    .await
                    .map_err(storage_error)?;
                tx.commit().await.map_err(storage_error)
            }
            PluginStoreBackend::Postgres(pool) => sqlx::query(SQL)
                .bind(provider_id)
                .bind(kind)
                .execute(pool)
                .await
                .map(|_| ())
                .map_err(storage_error),
        }
    }
}
