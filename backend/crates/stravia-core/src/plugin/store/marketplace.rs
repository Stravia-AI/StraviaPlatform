#[cfg(any(test, feature = "test-support"))]
use std::collections::BTreeMap;
use std::collections::HashMap;

use super::{PluginStorageError, PluginStore, PluginStoreBackend};
use crate::plugin::marketplace::{CachedCatalog, MarketError, PluginSourceSummary};
use anyhow::{Context, Result};

#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
pub(super) struct MemoryMarketplace {
    pub(super) sources: BTreeMap<String, PluginSourceSummary>,
    catalogs: HashMap<String, Vec<CachedCatalog>>,
    incomplete: HashMap<String, bool>,
    pub(super) seen: HashMap<(String, String, String), (String, bool)>,
    next_generation: i64,
    generations: HashMap<String, i64>,
}

fn ensure_current(source: &PluginSourceSummary, revision: i64) -> Result<()> {
    anyhow::ensure!(
        source.trust_revision == revision,
        PluginStorageError::Changed
    );
    Ok(())
}

#[derive(Debug, thiserror::Error)]
#[error("Automatic evaluation commit was not acknowledged")]
pub(in crate::plugin) struct EvaluationCommitUnknown;

// 授权开关影响所有自动更新安装；目录刷新只影响目标来源。门锁内复查开关，
// 不能根据请求开始时的来源快照给已关闭的安装分派新批次。
const ENQUEUE_SQLITE: &str = "INSERT INTO settings(name,value)
    SELECT $1 || p.vendor_id, $2 FROM vendor_plugins p
    JOIN vendor_plugin_sources s ON s.id=json_extract(p.origin,'$.source_id')
    WHERE p.source='marketplace' AND json_extract(s.source_json,'$.auto_update')=1
    AND ($3 IS NULL OR s.id IN (SELECT value FROM json_each($3))) ORDER BY p.vendor_id
    ON CONFLICT(name) DO UPDATE SET value=excluded.value, updated_at=CURRENT_TIMESTAMP
    WHERE $3 IS NOT NULL OR settings.value NOT LIKE 'refresh:%'";
const ENQUEUE_POSTGRES: &str = "INSERT INTO settings(name,value)
    SELECT $1 || p.vendor_id, $2 FROM vendor_plugins p
    JOIN vendor_plugin_sources s ON s.id=(p.origin::jsonb->>'source_id')
    WHERE p.source='marketplace' AND s.source_json::jsonb->'auto_update'='true'::jsonb
    AND ($3::text IS NULL OR s.id IN (SELECT jsonb_array_elements_text($3::text::jsonb))) ORDER BY p.vendor_id
    ON CONFLICT(name) DO UPDATE SET value=excluded.value, updated_at=CURRENT_TIMESTAMP
    WHERE $3 IS NOT NULL OR settings.value NOT LIKE 'refresh:%'";

#[cfg(any(test, feature = "test-support"))]
fn enqueue_memory(
    data: &super::MemoryPluginData,
    settings: &mut Vec<(String, String)>,
    batch: &str,
    targets: Option<&[&str]>,
    patch: Option<&PluginSourceSummary>,
) -> Result<()> {
    let mut keys = BTreeMap::new();
    for plugin in data
        .installed
        .values()
        .filter(|p| p.source == "marketplace")
    {
        let Some(origin) = super::parse_install_origin(plugin)? else {
            continue;
        };
        if targets.is_some_and(|ids| !ids.contains(&origin.source_id.as_str())) {
            continue;
        }
        let source = patch
            .filter(|s| s.id == origin.source_id)
            .or_else(|| data.marketplace.sources.get(&origin.source_id));
        keys.insert(
            super::batch_key(&plugin.vendor_id),
            source.is_some_and(|s| s.auto_update),
        );
    }
    // 全局重评不能跳过其他来源的刷新；复合 PATCH 由目标来源接替自己的旧刷新。
    settings.retain(|(key, value)| {
        if keys.get(key) == Some(&true) && targets.is_none() && value.starts_with("refresh:") {
            keys.remove(key);
        }
        !keys.contains_key(key)
    });
    settings.extend(
        keys.into_iter()
            .filter(|(_, enabled)| *enabled)
            .map(|(key, _)| (key, batch.to_owned())),
    );
    Ok(())
}

impl PluginStore {
    pub async fn list_sources(&self) -> Result<Vec<PluginSourceSummary>> {
        macro_rules! load {
            ($pool:expr) => {{
                let rows: Vec<String> = sqlx::query_scalar(
                    "SELECT CAST(source_json AS TEXT) FROM vendor_plugin_sources ORDER BY id",
                )
                .fetch_all($pool)
                .await?;
                rows.into_iter()
                    .map(|row| {
                        serde_json::from_str(&row).context("invalid persisted plugin source")
                    })
                    .collect()
            }};
        }
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => Ok(store
                .data
                .read()
                .await
                .marketplace
                .sources
                .values()
                .cloned()
                .collect()),
            PluginStoreBackend::Sqlite(pool) => load!(pool),
            PluginStoreBackend::Postgres(pool) => load!(pool),
        }
    }

    pub async fn get_source(&self, id: &str) -> Result<Option<PluginSourceSummary>> {
        macro_rules! load {
            ($pool:expr) => {{
                let row: Option<String> = sqlx::query_scalar(
                    "SELECT CAST(source_json AS TEXT) FROM vendor_plugin_sources WHERE id=$1",
                )
                .bind(id)
                .fetch_optional($pool)
                .await?;
                row.map(|s| serde_json::from_str(&s).context("invalid persisted plugin source"))
                    .transpose()
            }};
        }
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                Ok(store.data.read().await.marketplace.sources.get(id).cloned())
            }
            PluginStoreBackend::Sqlite(pool) => load!(pool),
            PluginStoreBackend::Postgres(pool) => load!(pool),
        }
    }

    pub(in crate::plugin) async fn enqueue_evaluation(
        &self,
        batch: &str,
        targets: &[&str],
    ) -> Result<()> {
        macro_rules! enqueue {
            ($pool:expr, $gate:literal, $sql:expr) => {{
                let mut tx = $pool.begin_write().await?;
                sqlx::query($gate).execute(&mut *tx).await?;
                sqlx::query($sql)
                    .bind(super::automatic::BATCH_PREFIX)
                    .bind(batch)
                    .bind(serde_json::to_string(targets)?)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await.context(EvaluationCommitUnknown)?;
            }};
        }
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                let data = store.data.read().await;
                enqueue_memory(
                    &data,
                    &mut *store.settings.write().await,
                    batch,
                    Some(targets),
                    None,
                )?;
            }
            PluginStoreBackend::Sqlite(pool) => enqueue!(
                pool,
                "UPDATE vendor_atomic_revision SET revision=revision WHERE id=1",
                ENQUEUE_SQLITE
            ),
            PluginStoreBackend::Postgres(pool) => {
                enqueue!(
                    pool,
                    "SELECT pg_advisory_xact_lock(7342179085017261)",
                    ENQUEUE_POSTGRES
                )
            }
        }
        Ok(())
    }

    /// 在最新刷新结果上修改来源开关；来源身份、信任或开关已变则拒绝整笔写入。
    /// 显式保存自动更新时，即使值不变也推进授权代际。返回写入后的来源和代际是否已持久化；
    /// 内存后端的代际由调用方在管理器锁内推进。
    pub(crate) async fn patch_source_settings(
        &self,
        expected: &PluginSourceSummary,
        enabled: Option<bool>,
        include_prerelease: Option<bool>,
        auto_update: Option<bool>,
        batch: Option<&str>,
    ) -> Result<(PluginSourceSummary, bool)> {
        fn key_change(source: &PluginSourceSummary) -> Option<&str> {
            source
                .error
                .as_ref()
                .filter(|error| error.code == "key_changed")
                .map(|error| error.message.as_str())
        }
        let apply = |current: &mut PluginSourceSummary| -> Result<()> {
            anyhow::ensure!(
                current.id == expected.id
                    && current.repository_id == expected.repository_id
                    && current.repository == expected.repository
                    && current.url == expected.url
                    && current.official == expected.official
                    && current.trust_revision == expected.trust_revision
                    && current.public_key == expected.public_key
                    && current.fingerprint == expected.fingerprint
                    && key_change(current) == key_change(expected)
                    && current.enabled == expected.enabled
                    && current.include_prerelease == expected.include_prerelease
                    && current.auto_update == expected.auto_update,
                PluginStorageError::Changed
            );
            current.enabled = enabled.unwrap_or(current.enabled);
            if let Some(value) = include_prerelease
                && value != current.include_prerelease
            {
                current.include_prerelease = value;
                current.succeeded_at = None;
            }
            current.auto_update = auto_update.unwrap_or(current.auto_update);
            Ok(())
        };
        let ids = [expected.id.as_str()];
        let targets = auto_update.is_none().then_some(ids.as_slice());
        let supersede =
            auto_update == Some(true) && batch.is_some_and(|b| b.starts_with("refresh:"));
        macro_rules! patch { ($pool:expr, $enqueue:expr, $clear:literal, $gate:literal, $revision:literal, $lock:literal) => {{
            let mut tx = $pool.begin_write().await?;
            if batch.is_some() || auto_update.is_some() {
                // 与安装事务同序：门锁 → 授权代际 → 来源行；条件写入失败时整笔回滚。
                sqlx::query($gate).execute(&mut *tx).await?;
            }
            if auto_update.is_some() {
                sqlx::query($revision).execute(&mut *tx).await?;
            }
            let row: Option<String> = sqlx::query_scalar($lock).bind(&expected.id).fetch_optional(&mut *tx).await?;
            let mut source: PluginSourceSummary = serde_json::from_str(&row.ok_or(PluginStorageError::Changed)?)?;
            apply(&mut source)?;
            sqlx::query(if self.pg18_pool.is_some() { "UPDATE vendor_plugin_sources SET source_json=$2::text::jsonb, enabled=$3 WHERE id=$1" } else { "UPDATE vendor_plugin_sources SET source_json=$2, enabled=$3 WHERE id=$1" })
                .bind(&source.id).bind(serde_json::to_string(&source)?).bind(source.enabled).execute(&mut *tx).await?;
            if auto_update == Some(false) || supersede {
                sqlx::query($clear).bind(super::automatic::BATCH_PREFIX).bind(&source.id).execute(&mut *tx).await?;
            }
            if let Some(batch) = batch {
                sqlx::query($enqueue).bind(super::automatic::BATCH_PREFIX).bind(batch)
                    .bind(targets.map(serde_json::to_string).transpose()?).execute(&mut *tx).await?;
            }
            tx.commit().await.context(EvaluationCommitUnknown)?;
            Ok((source, auto_update.is_some()))
        }} }
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                let mut data = store.data.write().await;
                let mut source = data
                    .marketplace
                    .sources
                    .get(&expected.id)
                    .ok_or(PluginStorageError::Changed)?
                    .clone();
                apply(&mut source)?;
                let mut settings = store.settings.write().await;
                if let Some(batch) = batch {
                    enqueue_memory(&data, &mut settings, batch, targets, Some(&source))?;
                    if supersede {
                        enqueue_memory(&data, &mut settings, batch, Some(&ids), Some(&source))?;
                    }
                }
                data.marketplace
                    .sources
                    .insert(source.id.clone(), source.clone());
                Ok((source, false))
            }
            PluginStoreBackend::Sqlite(pool) => patch!(
                pool,
                ENQUEUE_SQLITE,
                "DELETE FROM settings WHERE name IN (SELECT $1 || vendor_id FROM vendor_plugins WHERE source='marketplace' AND json_extract(origin,'$.source_id')=$2)",
                "UPDATE vendor_atomic_revision SET revision=revision WHERE id=1",
                "INSERT INTO settings (name,value,updated_at) VALUES ('vendor_plugin_auto_update_revision','1',datetime('now')) ON CONFLICT(name) DO UPDATE SET value=CAST(COALESCE(CAST(settings.value AS INTEGER),0)+1 AS TEXT),updated_at=excluded.updated_at",
                "SELECT source_json FROM vendor_plugin_sources WHERE id=$1"
            ),
            PluginStoreBackend::Postgres(pool) => patch!(
                pool,
                ENQUEUE_POSTGRES,
                "DELETE FROM settings WHERE name IN (SELECT $1 || vendor_id FROM vendor_plugins WHERE source='marketplace' AND origin::jsonb->>'source_id'=$2)",
                "SELECT pg_advisory_xact_lock(7342179085017261)",
                "INSERT INTO settings (name,value,updated_at) VALUES ('vendor_plugin_auto_update_revision','1',CURRENT_TIMESTAMP) ON CONFLICT(name) DO UPDATE SET value=(CASE WHEN settings.value ~ '^[0-9]+$' THEN settings.value::bigint ELSE 0 END+1)::text,updated_at=EXCLUDED.updated_at",
                "SELECT source_json::text FROM vendor_plugin_sources WHERE id=$1 FOR UPDATE"
            ),
        }
    }

    /// 读取自动更新授权代际，缺失为 `0`；`None` 表示内存存储，由调用方读取其设置。
    pub(crate) async fn get_automatic_revision(&self) -> Result<Option<String>> {
        macro_rules! load {
            ($pool:expr) => {{
                let revision: Option<String> = sqlx::query_scalar(
                    "SELECT value FROM settings WHERE name='vendor_plugin_auto_update_revision'",
                )
                .fetch_optional($pool)
                .await?;
                Ok(Some(revision.unwrap_or_else(|| "0".to_owned())))
            }};
        }
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(_) => Ok(None),
            PluginStoreBackend::Sqlite(pool) => load!(pool),
            PluginStoreBackend::Postgres(pool) => load!(pool),
        }
    }

    /// 创建来源或以完整快照为条件替换来源，信任变更同时使旧目录失效。
    pub async fn put_source(
        &self,
        source: &PluginSourceSummary,
        expected: Option<&PluginSourceSummary>,
    ) -> Result<()> {
        anyhow::ensure!(
            expected.is_none_or(|old| old.id == source.id),
            "source identity mismatch"
        );
        if let Some(old) = expected
            && old
                .error
                .as_ref()
                .is_some_and(|error| error.code == "key_changed")
        {
            anyhow::ensure!(
                source.trust_revision > old.trust_revision
                    || source
                        .error
                        .as_ref()
                        .is_some_and(|error| error.code == "key_changed"),
                "key change requires explicit retrust"
            );
        }
        let invalidate = expected.is_some_and(|old| {
            old.trust_revision != source.trust_revision
                || old.public_key != source.public_key
                || old.fingerprint != source.fingerprint
        });
        let mut stored = source.clone();
        stored.refreshing = false;
        if invalidate {
            stored.succeeded_at = None;
        }
        let json = serde_json::to_string(&stored)?;
        let expected_json = expected
            .map(|old| {
                let mut normalized = old.clone();
                normalized.refreshing = false;
                serde_json::to_string(&normalized)
            })
            .transpose()?;
        macro_rules! put { ($pool:expr) => {{
            let mut tx = $pool.begin_write().await?;
            let result = if let Some(old) = &expected_json {
                sqlx::query(if self.pg18_pool.is_some() { "UPDATE vendor_plugin_sources SET source_json=$2::text::jsonb, repository_id=$3, repository=$4, fingerprint=$5, trust_revision=$6, enabled=$7 WHERE id=$1 AND source_json=$8::text::jsonb" } else { "UPDATE vendor_plugin_sources SET source_json=$2, repository_id=$3, repository=$4, fingerprint=$5, trust_revision=$6, enabled=$7 WHERE id=$1 AND source_json=$8" })
                    .bind(&source.id).bind(&json).bind(source.repository_id.to_string()).bind(&source.repository).bind(&source.fingerprint).bind(source.trust_revision).bind(source.enabled).bind(old).execute(&mut *tx).await?
            } else {
                sqlx::query(if self.pg18_pool.is_some() { "INSERT INTO vendor_plugin_sources (id,source_json,repository_id,repository,fingerprint,trust_revision,enabled) VALUES ($1,$2::text::jsonb,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING" } else { "INSERT INTO vendor_plugin_sources (id,source_json,repository_id,repository,fingerprint,trust_revision,enabled) VALUES ($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING" })
                    .bind(&source.id).bind(&json).bind(source.repository_id.to_string()).bind(&source.repository).bind(&source.fingerprint).bind(source.trust_revision).bind(source.enabled).execute(&mut *tx).await?
            };
            anyhow::ensure!(result.rows_affected() == 1, PluginStorageError::Changed);
            if invalidate {
                sqlx::query("DELETE FROM vendor_plugin_catalogs WHERE source_id=$1").bind(&source.id).execute(&mut *tx).await?;
                sqlx::query("UPDATE vendor_plugin_sources SET incomplete=$2 WHERE id=$1").bind(&source.id).bind(false).execute(&mut *tx).await?;
            }
            tx.commit().await?;
            Ok(())
        }} }
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                let mut data = store.data.write().await;
                let current = data
                    .marketplace
                    .sources
                    .get(&source.id)
                    .map(serde_json::to_string)
                    .transpose()?;
                anyhow::ensure!(current == expected_json, PluginStorageError::Changed);
                anyhow::ensure!(
                    !data
                        .marketplace
                        .sources
                        .values()
                        .any(|other| other.id != source.id
                            && other.repository_id == source.repository_id),
                    PluginStorageError::Changed
                );
                if invalidate {
                    data.marketplace.catalogs.remove(&source.id);
                    data.marketplace.incomplete.remove(&source.id);
                }
                data.marketplace.sources.insert(source.id.clone(), stored);
                Ok(())
            }
            PluginStoreBackend::Sqlite(pool) => put!(pool),
            PluginStoreBackend::Postgres(pool) => put!(pool),
        }
    }

    pub async fn delete_source(&self, id: &str, expected: &PluginSourceSummary) -> Result<()> {
        anyhow::ensure!(
            id == expected.id && !expected.official,
            "cannot delete plugin source"
        );
        let mut normalized = expected.clone();
        normalized.refreshing = false;
        let json = serde_json::to_string(&normalized)?;
        macro_rules! delete {
            ($pool:expr) => {{
                let mut tx = $pool.begin_write().await?;
                let result = sqlx::query(if self.pg18_pool.is_some() {
                    "DELETE FROM vendor_plugin_sources WHERE id=$1 AND source_json=$2::text::jsonb"
                } else {
                    "DELETE FROM vendor_plugin_sources WHERE id=$1 AND source_json=$2"
                })
                .bind(id)
                .bind(&json)
                .execute(&mut *tx)
                .await?;
                anyhow::ensure!(result.rows_affected() == 1, PluginStorageError::Changed);
                tx.commit().await?;
                Ok(())
            }};
        }
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                let mut data = store.data.write().await;
                let current = data
                    .marketplace
                    .sources
                    .get(id)
                    .map(serde_json::to_string)
                    .transpose()?;
                anyhow::ensure!(
                    current.as_deref() == Some(json.as_str()),
                    PluginStorageError::Changed
                );
                data.marketplace.sources.remove(id);
                data.marketplace.catalogs.remove(id);
                data.marketplace.incomplete.remove(id);
                data.marketplace.generations.remove(id);
                Ok(())
            }
            PluginStoreBackend::Sqlite(pool) => delete!(pool),
            PluginStoreBackend::Postgres(pool) => delete!(pool),
        }
    }

    pub async fn list_catalogs(&self, source_id: &str) -> Result<Vec<CachedCatalog>> {
        macro_rules! load { ($pool:expr) => {{
            let rows: Vec<String> = sqlx::query_scalar("SELECT CAST(catalog_json AS TEXT) FROM vendor_plugin_catalogs WHERE source_id=$1 ORDER BY release_id").bind(source_id).fetch_all($pool).await?;
            rows.into_iter().map(|row| serde_json::from_str(&row).context("invalid persisted catalog")).collect()
        }} }
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => Ok(store
                .data
                .read()
                .await
                .marketplace
                .catalogs
                .get(source_id)
                .cloned()
                .unwrap_or_default()),
            PluginStoreBackend::Sqlite(pool) => load!(pool),
            PluginStoreBackend::Postgres(pool) => load!(pool),
        }
    }

    pub async fn begin_source_check(&self, expected: &PluginSourceSummary) -> Result<i64> {
        self.begin_refresh_check(expected, None, None).await
    }

    /// 周期任务在安装门锁内复查来源及每个成员的租约，整源认领后才推进检查代次。
    pub(in crate::plugin) async fn begin_refresh_check(
        &self,
        expected: &PluginSourceSummary,
        batch: Option<&str>,
        periodic: Option<&mut crate::plugin::marketplace::PeriodicClaim>,
    ) -> Result<i64> {
        let guarded = batch.is_some() || periodic.is_some();
        let claim =
            |source: &PluginSourceSummary, leases: &[Option<String>]| -> Result<Option<&str>> {
                check(source, expected)?;
                if let Some(periodic) = periodic {
                    anyhow::ensure!(
                        crate::plugin::marketplace::source_is_due(source, periodic.scanned_at)
                            && source.auto_update == expected.auto_update,
                        PluginStorageError::Changed
                    );
                    if source.auto_update && !leases.is_empty() {
                        periodic.acquire(leases)?;
                        return Ok(periodic.batch.as_deref());
                    }
                } else if let Some(batch) = batch
                    && source.auto_update
                    && leases.iter().any(Option::is_some)
                {
                    anyhow::ensure!(
                        leases.iter().any(|value| value.as_deref() == Some(batch)),
                        PluginStorageError::Changed
                    );
                }
                Ok(None)
            };
        fn check(source: &PluginSourceSummary, expected: &PluginSourceSummary) -> Result<()> {
            ensure_current(source, expected.trust_revision)?;
            anyhow::ensure!(
                source.enabled == expected.enabled
                    && source.include_prerelease == expected.include_prerelease,
                PluginStorageError::Changed
            );
            Ok(())
        }
        macro_rules! begin { ($pool:expr, $gate:literal, $leases:literal, $enqueue:expr, $lock:literal) => {{
            let mut tx = $pool.begin_write().await?;
            if guarded { sqlx::query($gate).execute(&mut *tx).await?; }
            let row: Option<String> = sqlx::query_scalar($lock).bind(&expected.id).fetch_optional(&mut *tx).await?;
            let source: PluginSourceSummary = serde_json::from_str(&row.ok_or(PluginStorageError::Changed)?)?;
            let leases: Vec<Option<String>> = if source.auto_update && guarded {
                sqlx::query_scalar($leases).bind(super::automatic::BATCH_PREFIX).bind(&source.id).fetch_all(&mut *tx).await?
            } else { Vec::new() };
            if let Some(batch) = claim(&source, &leases)? {
                sqlx::query($enqueue).bind(super::automatic::BATCH_PREFIX).bind(batch)
                    .bind(serde_json::to_string(&[&source.id])?).execute(&mut *tx).await?;
            }
            let generation: i64 = sqlx::query_scalar(if self.pg18_pool.is_some() { "SELECT nextval('vendor_plugin_check_seq')" } else { "UPDATE vendor_plugin_check_sequence SET generation=generation+1 WHERE id=1 RETURNING generation" }).fetch_one(&mut *tx).await?;
            sqlx::query("UPDATE vendor_plugin_sources SET check_generation=$2 WHERE id=$1").bind(&expected.id).bind(generation).execute(&mut *tx).await?;
            tx.commit().await?; Ok(generation)
        }} }
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                let mut data = store.data.write().await;
                let source = data
                    .marketplace
                    .sources
                    .get(&expected.id)
                    .ok_or(PluginStorageError::Changed)?;
                let mut settings = store.settings.write().await;
                let mut leases = Vec::new();
                if source.auto_update && guarded {
                    for plugin in data
                        .installed
                        .values()
                        .filter(|p| p.source == "marketplace")
                    {
                        if super::parse_install_origin(plugin)?
                            .is_some_and(|origin| origin.source_id == source.id)
                        {
                            let key = super::batch_key(&plugin.vendor_id);
                            leases.push(
                                settings
                                    .iter()
                                    .find(|(k, _)| k == &key)
                                    .map(|(_, v)| v.clone()),
                            );
                        }
                    }
                }
                if let Some(batch) = claim(source, &leases)? {
                    enqueue_memory(&data, &mut settings, batch, Some(&[&source.id]), None)?;
                }
                let market = &mut data.marketplace;
                market.next_generation = market
                    .next_generation
                    .checked_add(1)
                    .context("refresh generation exhausted")?;
                let generation = market.next_generation;
                market.generations.insert(expected.id.clone(), generation);
                Ok(generation)
            }
            PluginStoreBackend::Sqlite(pool) => begin!(
                pool,
                "UPDATE vendor_atomic_revision SET revision=revision WHERE id=1",
                "SELECT b.value FROM vendor_plugins p LEFT JOIN settings b ON b.name=($1 || p.vendor_id) WHERE p.source='marketplace' AND json_extract(p.origin,'$.source_id')=$2",
                ENQUEUE_SQLITE,
                "SELECT source_json, check_generation FROM vendor_plugin_sources WHERE id=$1"
            ),
            PluginStoreBackend::Postgres(pool) => begin!(
                pool,
                "SELECT pg_advisory_xact_lock(7342179085017261)",
                "SELECT b.value FROM vendor_plugins p LEFT JOIN settings b ON b.name=($1 || p.vendor_id) WHERE p.source='marketplace' AND p.origin::jsonb->>'source_id'=$2",
                ENQUEUE_POSTGRES,
                "SELECT source_json::text, check_generation FROM vendor_plugin_sources WHERE id=$1 FOR UPDATE"
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn replace_catalogs(
        &self,
        source_id: &str,
        expected: &PluginSourceSummary,
        generation: i64,
        checked_at: i64,
        catalogs: &[CachedCatalog],
        incomplete: bool,
        mirrored: bool,
    ) -> Result<()> {
        anyhow::ensure!(expected.id == source_id, "source identity mismatch");
        // Keep at most ten pages of 100 releases, each bounded like the fetcher.
        anyhow::ensure!(
            catalogs.len() <= 1000
                && catalogs.iter().all(|c| c.source_id == source_id
                    && c.catalog.len() <= 256 * 1024
                    && c.signature.len() <= 4096),
            "catalog cache limit or source mismatch"
        );
        let encoded: Vec<_> = catalogs
            .iter()
            .map(|c| Ok((c.release_id.to_string(), serde_json::to_string(c)?)))
            .collect::<Result<_>>()?;
        macro_rules! replace { ($pool:expr, $lock:literal) => {{
            let mut tx = $pool.begin_write().await?;
            let row: Option<(String, i64)> = sqlx::query_as($lock).bind(source_id).fetch_optional(&mut *tx).await?;
            let (json, current_generation) = row.ok_or(PluginStorageError::Changed)?;
            anyhow::ensure!(generation == current_generation, PluginStorageError::Changed);
            let mut source: PluginSourceSummary = serde_json::from_str(&json)?;
            ensure_current(&source, expected.trust_revision)?;
            anyhow::ensure!(source.enabled == expected.enabled && source.include_prerelease == expected.include_prerelease, PluginStorageError::Changed);
            source.checked_at = Some(checked_at); source.succeeded_at = Some(checked_at); source.mirrored = Some(mirrored); if !source.error.as_ref().is_some_and(|error| error.code == "key_changed") { source.error = None; }
            sqlx::query(if self.pg18_pool.is_some() { "UPDATE vendor_plugin_sources SET source_json=$2::text::jsonb, incomplete=$3 WHERE id=$1" } else { "UPDATE vendor_plugin_sources SET source_json=$2, incomplete=$3 WHERE id=$1" }).bind(source_id).bind(serde_json::to_string(&source)?).bind(incomplete).execute(&mut *tx).await?;
            sqlx::query("DELETE FROM vendor_plugin_catalogs WHERE source_id=$1").bind(source_id).execute(&mut *tx).await?;
            for (id, json) in &encoded { sqlx::query(if self.pg18_pool.is_some() { "INSERT INTO vendor_plugin_catalogs (source_id,release_id,catalog_json) VALUES ($1,$2,$3::text::jsonb)" } else { "INSERT INTO vendor_plugin_catalogs (source_id,release_id,catalog_json) VALUES ($1,$2,$3)" }).bind(source_id).bind(id).bind(json).execute(&mut *tx).await?; }
            tx.commit().await?; Ok(())
        }} }
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                let mut data = store.data.write().await;
                let market = &mut data.marketplace;
                anyhow::ensure!(
                    market.generations.get(source_id) == Some(&generation),
                    PluginStorageError::Changed
                );
                let source = market
                    .sources
                    .get_mut(source_id)
                    .ok_or(PluginStorageError::Changed)?;
                ensure_current(source, expected.trust_revision)?;
                anyhow::ensure!(
                    source.enabled == expected.enabled
                        && source.include_prerelease == expected.include_prerelease,
                    PluginStorageError::Changed
                );
                source.checked_at = Some(checked_at);
                source.succeeded_at = Some(checked_at);
                source.mirrored = Some(mirrored);
                if !source
                    .error
                    .as_ref()
                    .is_some_and(|error| error.code == "key_changed")
                {
                    source.error = None;
                }
                market
                    .catalogs
                    .insert(source_id.to_owned(), catalogs.to_vec());
                market.incomplete.insert(source_id.to_owned(), incomplete);
                Ok(())
            }
            PluginStoreBackend::Sqlite(pool) => replace!(
                pool,
                "SELECT source_json, check_generation FROM vendor_plugin_sources WHERE id=$1"
            ),
            PluginStoreBackend::Postgres(pool) => replace!(
                pool,
                "SELECT source_json::text, check_generation FROM vendor_plugin_sources WHERE id=$1 FOR UPDATE"
            ),
        }
    }

    pub async fn record_source_check(
        &self,
        source_id: &str,
        expected_trust_revision: i64,
        generation: i64,
        checked_at: i64,
        mirrored: Option<bool>,
        error: Option<&MarketError>,
    ) -> Result<()> {
        fn update(
            source: &mut PluginSourceSummary,
            checked_at: i64,
            mirrored: Option<bool>,
            error: Option<&MarketError>,
        ) {
            source.checked_at = Some(checked_at);
            if let Some(mirrored) = mirrored {
                source.mirrored = Some(mirrored);
            }
            if error.is_none() {
                source.succeeded_at = Some(checked_at);
            }
            if !source
                .error
                .as_ref()
                .is_some_and(|error| error.code == "key_changed")
            {
                source.error = error.cloned();
            }
        }
        macro_rules! record {
            ($pool:expr, $lock:literal) => {{
                let mut tx = $pool.begin_write().await?;
                let row: Option<(String, i64)> = sqlx::query_as($lock)
                    .bind(source_id)
                    .fetch_optional(&mut *tx)
                    .await?;
                let (json, current_generation) = row.ok_or(PluginStorageError::Changed)?;
                anyhow::ensure!(
                    generation == current_generation
                        || error.is_some_and(|error| error.code == "key_changed"),
                    PluginStorageError::Changed
                );
                let mut source: PluginSourceSummary = serde_json::from_str(&json)?;
                ensure_current(&source, expected_trust_revision)?;
                update(&mut source, checked_at, mirrored, error);
                sqlx::query(if self.pg18_pool.is_some() {
                    "UPDATE vendor_plugin_sources SET source_json=$2::text::jsonb WHERE id=$1"
                } else {
                    "UPDATE vendor_plugin_sources SET source_json=$2 WHERE id=$1"
                })
                .bind(source_id)
                .bind(serde_json::to_string(&source)?)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                Ok(())
            }};
        }
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                let mut data = store.data.write().await;
                anyhow::ensure!(
                    data.marketplace.generations.get(source_id) == Some(&generation)
                        || error.is_some_and(|error| error.code == "key_changed"),
                    PluginStorageError::Changed
                );
                let source = data
                    .marketplace
                    .sources
                    .get_mut(source_id)
                    .ok_or(PluginStorageError::Changed)?;
                ensure_current(source, expected_trust_revision)?;
                update(source, checked_at, mirrored, error);
                Ok(())
            }
            PluginStoreBackend::Sqlite(pool) => record!(
                pool,
                "SELECT source_json, check_generation FROM vendor_plugin_sources WHERE id=$1"
            ),
            PluginStoreBackend::Postgres(pool) => record!(
                pool,
                "SELECT source_json::text, check_generation FROM vendor_plugin_sources WHERE id=$1 FOR UPDATE"
            ),
        }
    }

    pub async fn mark_source_key_changed(
        &self,
        source_id: &str,
        expected_revision: i64,
        old_fingerprint: &str,
        new_fingerprint: &str,
    ) -> Result<()> {
        anyhow::ensure!(
            old_fingerprint != new_fingerprint,
            "signing key did not change"
        );
        fn mark(
            source: &mut PluginSourceSummary,
            revision: i64,
            old: &str,
            new: &str,
        ) -> Result<()> {
            ensure_current(source, revision)?;
            anyhow::ensure!(source.fingerprint == old, PluginStorageError::Changed);
            source.error = Some(MarketError::new(
                "key_changed",
                format!("Publisher key changed: {old} -> {new}"),
            ));
            Ok(())
        }
        macro_rules! mark_sql {
            ($pool:expr, $lock:literal) => {{
                let mut tx = $pool.begin_write().await?;
                let json: Option<String> = sqlx::query_scalar($lock)
                    .bind(source_id)
                    .fetch_optional(&mut *tx)
                    .await?;
                let mut source: PluginSourceSummary =
                    serde_json::from_str(&json.ok_or(PluginStorageError::Changed)?)?;
                mark(
                    &mut source,
                    expected_revision,
                    old_fingerprint,
                    new_fingerprint,
                )?;
                sqlx::query(if self.pg18_pool.is_some() {
                    "UPDATE vendor_plugin_sources SET source_json=$2::text::jsonb WHERE id=$1"
                } else {
                    "UPDATE vendor_plugin_sources SET source_json=$2 WHERE id=$1"
                })
                .bind(source_id)
                .bind(serde_json::to_string(&source)?)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                Ok(())
            }};
        }
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                let mut data = store.data.write().await;
                let source = data
                    .marketplace
                    .sources
                    .get_mut(source_id)
                    .ok_or(PluginStorageError::Changed)?;
                mark(source, expected_revision, old_fingerprint, new_fingerprint)
            }
            PluginStoreBackend::Sqlite(pool) => mark_sql!(
                pool,
                "SELECT source_json FROM vendor_plugin_sources WHERE id=$1"
            ),
            PluginStoreBackend::Postgres(pool) => mark_sql!(
                pool,
                "SELECT source_json::text FROM vendor_plugin_sources WHERE id=$1 FOR UPDATE"
            ),
        }
    }

    pub async fn record_seen_digests(
        &self,
        source_id: &str,
        entries: &[(String, String, String)],
    ) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        macro_rules! record { ($pool:expr, $lock:literal) => {{
            let mut tx = $pool.begin_write().await?;
            let source: Option<String> = sqlx::query_scalar($lock).bind(source_id).fetch_optional(&mut *tx).await?;
            source.ok_or(PluginStorageError::Changed)?;
            for (vendor_id, version, digest) in entries {
                sqlx::query("INSERT INTO vendor_plugin_seen_digests (source_id,vendor_id,version,digest) VALUES ($1,$2,$3,$4) ON CONFLICT(source_id,vendor_id,version) DO UPDATE SET conflict = vendor_plugin_seen_digests.conflict OR vendor_plugin_seen_digests.digest <> excluded.digest")
                    .bind(source_id)
                    .bind(vendor_id)
                    .bind(version)
                    .bind(digest)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            Ok(())
        }} }
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                let mut data = store.data.write().await;
                anyhow::ensure!(
                    data.marketplace.sources.contains_key(source_id),
                    "plugin source not found"
                );
                for (vendor_id, version, digest) in entries {
                    let existing = data
                        .marketplace
                        .seen
                        .entry((source_id.to_owned(), vendor_id.clone(), version.clone()))
                        .or_insert_with(|| (digest.clone(), false));
                    existing.1 |= existing.0 != *digest;
                }
                Ok(())
            }
            PluginStoreBackend::Sqlite(pool) => {
                record!(pool, "SELECT id FROM vendor_plugin_sources WHERE id=$1")
            }
            PluginStoreBackend::Postgres(pool) => record!(
                pool,
                "SELECT id FROM vendor_plugin_sources WHERE id=$1 FOR UPDATE"
            ),
        }
    }

    pub async fn record_seen_digest(
        &self,
        source_id: &str,
        vendor_id: &str,
        version: &str,
        digest: &str,
    ) -> Result<bool> {
        macro_rules! record { ($pool:expr, $lock:literal) => {{
            let mut tx = $pool.begin_write().await?;
            let source: Option<String> = sqlx::query_scalar($lock).bind(source_id).fetch_optional(&mut *tx).await?;
            source.ok_or(PluginStorageError::Changed)?;
            let conflict: bool = sqlx::query_scalar("INSERT INTO vendor_plugin_seen_digests (source_id,vendor_id,version,digest) VALUES ($1,$2,$3,$4) ON CONFLICT(source_id,vendor_id,version) DO UPDATE SET conflict = vendor_plugin_seen_digests.conflict OR vendor_plugin_seen_digests.digest <> excluded.digest RETURNING conflict").bind(source_id).bind(vendor_id).bind(version).bind(digest).fetch_one(&mut *tx).await?;
            tx.commit().await?;
            Ok(conflict)
        }} }
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                let mut data = store.data.write().await;
                anyhow::ensure!(
                    data.marketplace.sources.contains_key(source_id),
                    "plugin source not found"
                );
                let existing = data
                    .marketplace
                    .seen
                    .entry((
                        source_id.to_owned(),
                        vendor_id.to_owned(),
                        version.to_owned(),
                    ))
                    .or_insert_with(|| (digest.to_owned(), false));
                existing.1 |= existing.0 != digest;
                Ok(existing.1)
            }
            PluginStoreBackend::Sqlite(pool) => {
                record!(pool, "SELECT id FROM vendor_plugin_sources WHERE id=$1")
            }
            PluginStoreBackend::Postgres(pool) => record!(
                pool,
                "SELECT id FROM vendor_plugin_sources WHERE id=$1 FOR UPDATE"
            ),
        }
    }

    pub async fn list_seen_digests(
        &self,
        source_id: &str,
    ) -> Result<HashMap<(String, String), (String, bool)>> {
        macro_rules! load { ($pool:expr) => {{
            let rows: Vec<(String, String, String, bool)> = sqlx::query_as(
                "SELECT vendor_id, version, digest, conflict FROM vendor_plugin_seen_digests WHERE source_id=$1"
            ).bind(source_id).fetch_all($pool).await?;
            Ok(rows.into_iter().map(|(vendor, version, digest, conflict)| {
                ((vendor, version), (digest, conflict))
            }).collect())
        }} }
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => Ok(store
                .data
                .read()
                .await
                .marketplace
                .seen
                .iter()
                .filter(|((source, _, _), _)| source == source_id)
                .map(|((_, vendor, version), value)| {
                    ((vendor.clone(), version.clone()), value.clone())
                })
                .collect()),
            PluginStoreBackend::Sqlite(pool) => load!(pool),
            PluginStoreBackend::Postgres(pool) => load!(pool),
        }
    }

    pub async fn source_incomplete(&self, source_id: &str) -> Result<bool> {
        macro_rules! load {
            ($pool:expr) => {{
                Ok(sqlx::query_scalar::<_, bool>(
                    "SELECT incomplete FROM vendor_plugin_sources WHERE id=$1",
                )
                .bind(source_id)
                .fetch_optional($pool)
                .await?
                .unwrap_or(false))
            }};
        }
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => Ok(*store
                .data
                .read()
                .await
                .marketplace
                .incomplete
                .get(source_id)
                .unwrap_or(&false)),
            PluginStoreBackend::Sqlite(pool) => load!(pool),
            PluginStoreBackend::Postgres(pool) => load!(pool),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::store::InstalledPlugin;
    use crate::plugin::types::PluginInstallOrigin;
    use bytes::Bytes;

    fn source() -> PluginSourceSummary {
        PluginSourceSummary {
            id: "source".into(),
            repository_id: 42,
            repository: "owner/repo".into(),
            url: "https://github.com/owner/repo".into(),
            official: false,
            public_key: "key".into(),
            fingerprint: "fingerprint".into(),
            trust_revision: 1,
            enabled: true,
            include_prerelease: false,
            auto_update: false,
            mirrored: None,
            checked_at: None,
            succeeded_at: None,
            error: None,
            refreshing: false,
        }
    }

    async fn cache_and_ledger_regressions(store: &PluginStore) -> Result<()> {
        let old = source();
        store.put_source(&old, None).await?;
        let mut other = old.clone();
        other.id = "other".into();
        let duplicate = store.put_source(&other, None).await.unwrap_err();
        assert!(matches!(
            duplicate.downcast_ref::<PluginStorageError>(),
            Some(PluginStorageError::Changed)
        ));
        assert!(store.get_source("other").await?.is_none());
        other.repository_id = 43;
        store.put_source(&other, None).await?;
        store
            .record_seen_digest("source", "vendor", "1", "first")
            .await?;
        store
            .record_seen_digest("source", "vendor", "1", "second")
            .await?;
        store
            .record_seen_digest("other", "vendor", "1", "other")
            .await?;
        let ledger = store.list_seen_digests("source").await?;
        assert_eq!(ledger.len(), 1);
        assert_eq!(
            ledger.get(&("vendor".into(), "1".into())),
            Some(&("first".into(), true))
        );
        assert!(store.list_seen_digests("missing").await?.is_empty());
        // 模拟读完开关、写回之前，后台刷新已提交。不能丢失刷新结果，也不能覆盖并发配置。
        let check = store.begin_source_check(&other).await?;
        store
            .record_source_check("other", 1, check, 7, Some(true), None)
            .await?;
        let (updated, _) = store
            .patch_source_settings(&other, None, None, Some(true), None)
            .await?;
        assert!(updated.auto_update);
        assert_eq!(updated.succeeded_at, Some(7));
        let revision = store.get_automatic_revision().await?;
        let stale = store
            .patch_source_settings(&other, None, None, Some(false), None)
            .await
            .unwrap_err();
        assert!(matches!(
            stale.downcast_ref::<PluginStorageError>(),
            Some(PluginStorageError::Changed)
        ));
        assert_eq!(store.get_automatic_revision().await?, revision);
        let saved = store.get_source("other").await?.unwrap();
        assert!(saved.auto_update);
        assert_eq!(saved.mirrored, Some(true));
        assert_eq!(saved.checked_at, Some(7));
        let (other, _) = store
            .patch_source_settings(&saved, None, Some(true), None, None)
            .await?;
        assert!(other.include_prerelease);
        assert_eq!(other.succeeded_at, None);
        let generation = store.begin_source_check(&old).await?;
        let catalog = CachedCatalog {
            source_id: old.id.clone(),
            release_id: 1,
            release_tag: "v1".into(),
            release_url: "url".into(),
            prerelease: false,
            catalog: vec![1],
            signature: "sig".into(),
            catalog_asset_id: None,
            signature_asset_id: None,
            public_key_asset_id: None,
            public_key_size: None,
            catalog_updated_at: None,
            signature_updated_at: None,
            public_key_updated_at: None,
        };
        store
            .replace_catalogs("source", &old, generation, 10, &[catalog], true, false)
            .await?;
        let current = store.get_source("source").await?.unwrap();
        let mut rotated = current.clone();
        rotated.trust_revision += 1;
        rotated.public_key = "new key".into();
        rotated.fingerprint = "new fingerprint".into();
        let stale = store.put_source(&rotated, Some(&old)).await.unwrap_err();
        assert!(matches!(
            stale.downcast_ref::<PluginStorageError>(),
            Some(PluginStorageError::Changed)
        ));
        assert_eq!(store.list_catalogs("source").await?.len(), 1);
        store.put_source(&rotated, Some(&current)).await?;
        assert!(store.list_catalogs("source").await?.is_empty());
        assert!(!store.source_incomplete("source").await?);
        assert_eq!(
            store.get_source("source").await?.unwrap().succeeded_at,
            None
        );
        assert_eq!(store.list_seen_digests("source").await?, ledger);
        let stale = store
            .replace_catalogs("source", &old, generation, 11, &[], false, false)
            .await
            .unwrap_err();
        assert!(matches!(
            stale.downcast_ref::<PluginStorageError>(),
            Some(PluginStorageError::Changed)
        ));
        let stale = store.begin_source_check(&old).await.unwrap_err();
        assert!(matches!(
            stale.downcast_ref::<PluginStorageError>(),
            Some(PluginStorageError::Changed)
        ));
        let next = store.begin_source_check(&rotated).await?;
        assert!(next > generation);
        let stale = store
            .replace_catalogs("source", &rotated, generation, 12, &[], false, false)
            .await
            .unwrap_err();
        assert!(matches!(
            stale.downcast_ref::<PluginStorageError>(),
            Some(PluginStorageError::Changed)
        ));
        store.delete_source("other", &other).await?;
        let missing = store.begin_source_check(&other).await.unwrap_err();
        assert!(matches!(
            missing.downcast_ref::<PluginStorageError>(),
            Some(PluginStorageError::Changed)
        ));
        Ok(())
    }

    async fn transactional_trust_regressions(store: PluginStore) -> Result<()> {
        use crate::plugin::store::PluginStorageError;
        let original = source();
        store.put_source(&original, None).await?;
        let origin = PluginInstallOrigin {
            source_id: original.id.clone(),
            repository_id: original.repository_id,
            repository: original.repository.clone(),
            public_key_fingerprint: original.fingerprint.clone(),
            trust_revision: 1,
            release_id: 1,
            release_tag: "v1".into(),
            release_url: "https://example.com".into(),
            catalog_sha256: "catalog".into(),
            artifact_sha256: "artifact".into(),
        };
        let mut plugin = InstalledPlugin {
            vendor_id: "vendor".into(),
            version: "1.0.0".into(),
            source: "marketplace".into(),
            descriptor: "{}".into(),
            component: Bytes::new(),
            digest: "first".into(),
            revision: 1,
            data_epoch: 0,
            installed_at: 1,
            origin: Some(serde_json::to_string(&origin)?),
        };
        store
            .record_seen_digest("source", "vendor", "1.0.0", "first")
            .await?;
        let mut renamed = original.clone();
        renamed.repository = "new-owner/new-name".into();
        store.put_source(&renamed, Some(&original)).await?;
        store
            .record_seen_digest("source", "vendor", "1.0.0", "second")
            .await?;
        assert!(matches!(
            store.install(&plugin, None, &[]).await,
            Err(PluginStorageError::VersionConflict)
        ));
        plugin.version = "2.0.0".into();
        store
            .record_seen_digest("source", "vendor", "2.0.0", "first")
            .await?;
        let stale_generation = store.begin_source_check(&renamed).await?;
        let generation = store.begin_source_check(&renamed).await?;
        store
            .record_source_check(
                "source",
                1,
                stale_generation,
                2,
                None,
                Some(&MarketError::new("key_changed", "observed")),
            )
            .await?;
        assert!(matches!(
            store.install(&plugin, None, &[]).await,
            Err(PluginStorageError::KeyChanged)
        ));
        store
            .mark_source_key_changed("source", 1, "fingerprint", "new")
            .await?;
        store
            .record_source_check(
                "source",
                1,
                generation,
                3,
                None,
                Some(&MarketError::new("network", "offline")),
            )
            .await?;
        store
            .replace_catalogs("source", &renamed, generation, 4, &[], false, false)
            .await?;
        assert!(matches!(
            store.install(&plugin, None, &[]).await,
            Err(PluginStorageError::KeyChanged)
        ));
        let stale = store
            .patch_source_settings(&renamed, None, None, Some(true), None)
            .await
            .unwrap_err();
        assert!(matches!(
            stale.downcast_ref::<PluginStorageError>(),
            Some(PluginStorageError::Changed)
        ));
        let blocked = store.get_source("source").await?.unwrap();
        assert_eq!(
            blocked.error.as_ref().map(|e| e.code.as_str()),
            Some("key_changed")
        );
        let mut unsafe_clear = blocked.clone();
        unsafe_clear.error = None;
        assert!(
            store
                .put_source(&unsafe_clear, Some(&blocked))
                .await
                .is_err()
        );
        let mut retrusted = unsafe_clear;
        retrusted.trust_revision = 2;
        store.put_source(&retrusted, Some(&blocked)).await?;
        assert!(
            store
                .mark_source_key_changed("source", 1, "fingerprint", "new")
                .await
                .is_err()
        );
        assert!(
            store
                .record_source_check(
                    "source",
                    1,
                    stale_generation,
                    5,
                    None,
                    Some(&MarketError::new("key_changed", "stale"))
                )
                .await
                .is_err()
        );
        let mut new_origin = origin;
        new_origin.trust_revision = 2;
        plugin.origin = Some(serde_json::to_string(&new_origin)?);
        store.install(&plugin, None, &[]).await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "pg18"]
    async fn pg18_cache_and_ledger_regressions() -> Result<()> {
        let db = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[]).await?;
        let store = PluginStore::pg18(db.pool().clone());
        cache_and_ledger_regressions(&store).await?;
        db.cleanup().await
    }

    #[tokio::test]
    async fn memory_cache_and_ledger_regressions() -> Result<()> {
        use std::sync::Arc;
        use tokio::sync::RwLock;
        let store = PluginStore::memory(
            Arc::new(RwLock::new(Vec::new())),
            Arc::new(RwLock::new(Vec::new())),
            Arc::new(crate::storage::memory::MemoryOAuthCredentialStore {
                credentials: RwLock::new(HashMap::new()),
            }),
            Arc::new(std::sync::atomic::AtomicI64::new(0)),
            Default::default(),
        );
        cache_and_ledger_regressions(&store).await
    }

    #[tokio::test]
    async fn sqlite_cache_and_ledger_regressions() -> Result<()> {
        let pool = crate::test_support::migrated_sqlite_pool().await?;
        cache_and_ledger_regressions(&PluginStore::sqlite(pool)).await
    }

    #[tokio::test]
    async fn memory_transactional_trust_regressions() -> Result<()> {
        use std::sync::Arc;
        use tokio::sync::RwLock;
        let store = PluginStore::memory(
            Arc::new(RwLock::new(Vec::new())),
            Arc::new(RwLock::new(Vec::new())),
            Arc::new(crate::storage::memory::MemoryOAuthCredentialStore {
                credentials: RwLock::new(HashMap::new()),
            }),
            Arc::new(std::sync::atomic::AtomicI64::new(0)),
            Default::default(),
        );
        transactional_trust_regressions(store).await
    }

    #[tokio::test]
    async fn sqlite_transactional_trust_regressions() -> Result<()> {
        let pool = crate::test_support::migrated_sqlite_pool().await?;
        transactional_trust_regressions(PluginStore::sqlite(pool)).await
    }

    #[tokio::test]
    async fn sqlite_source_cas_conflicts_and_install_rollback() -> Result<()> {
        let pool = crate::test_support::migrated_sqlite_pool().await?;
        let store = PluginStore::sqlite(pool);
        let old = source();
        store.put_source(&old, None).await?;
        assert!(
            !store
                .record_seen_digest("source", "other", "1.0.0", "first")
                .await?
        );
        assert!(
            store
                .record_seen_digest("source", "other", "1.0.0", "second")
                .await?
        );
        assert!(
            store
                .record_seen_digest("source", "other", "1.0.0", "first")
                .await?
        );
        store
            .record_seen_digest("source", "vendor", "1.0.0", "first")
            .await?;
        let origin = PluginInstallOrigin {
            source_id: old.id.clone(),
            repository_id: old.repository_id,
            repository: old.repository.clone(),
            public_key_fingerprint: old.fingerprint.clone(),
            trust_revision: 1,
            release_id: 1,
            release_tag: "v1".into(),
            release_url: "https://example.com".into(),
            catalog_sha256: "catalog".into(),
            artifact_sha256: "artifact".into(),
        };
        let plugin = InstalledPlugin {
            vendor_id: "vendor".into(),
            version: "1.0.0".into(),
            source: "marketplace".into(),
            descriptor: "{}".into(),
            component: Bytes::new(),
            digest: "first".into(),
            revision: 1,
            data_epoch: 0,
            installed_at: 1,
            origin: Some(serde_json::to_string(&origin)?),
        };
        store.install(&plugin, None, &[]).await?;
        let stale_generation = store.begin_source_check(&old).await?;
        let mut rotated = old.clone();
        rotated.trust_revision = 2;
        rotated.fingerprint = "new".into();
        store.put_source(&rotated, Some(&old)).await?;
        assert!(store.put_source(&old, Some(&old)).await.is_err());
        assert!(
            store
                .replace_catalogs("source", &old, stale_generation, 10, &[], false, false)
                .await
                .is_err()
        );
        assert!(
            store
                .record_source_check("source", 1, stale_generation, 10, None, None)
                .await
                .is_err()
        );
        let mut replacement = plugin.clone();
        replacement.version = "2.0.0".into();
        replacement.revision = 2;
        assert!(store.install(&replacement, Some(1), &[]).await.is_err());
        let installed = store.list().await?;
        assert_eq!(installed[0].version, "1.0.0");
        assert_eq!(installed[0].origin, plugin.origin);
        let first = store.begin_source_check(&rotated).await?;
        let second = store.begin_source_check(&rotated).await?;
        assert!(second > first);
        store
            .record_source_check("source", 2, second, 20, None, None)
            .await?;
        assert!(
            store
                .record_source_check("source", 2, first, 20, None, None)
                .await
                .is_err()
        );
        Ok(())
    }
}
