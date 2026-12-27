use std::collections::BTreeSet;

#[cfg(any(test, feature = "test-support"))]
use super::MemoryPluginStore;
use super::{
    InstalledPlugin, PluginStorageError, PluginStore, PluginStoreBackend, parse_install_origin,
};
use crate::plugin::marketplace::PluginSourceSummary;
use crate::plugin::types::PluginSource;

const STATUS_PREFIX: &str = "vendor_plugin_auto_update_status:";
pub(super) const BATCH_PREFIX: &str = "vendor_plugin_auto_update_status:batch:";
pub(in crate::plugin) const FAILED_BATCH: &str = "failed";

pub(in crate::plugin) fn batch_key(vendor: &str) -> String {
    format!("{BATCH_PREFIX}{vendor}")
}

pub(in crate::plugin) fn status_key(vendor: &str) -> String {
    format!("{STATUS_PREFIX}{vendor}")
}

#[derive(sqlx::FromRow)]
pub(in crate::plugin) struct EvaluationSnapshot {
    pub vendor_id: String,
    pub version: String,
    pub origin: String,
    pub batch: Option<String>,
    pub status: Option<String>,
}

impl PluginStore {
    /// 刷新完成后在安装门锁内交接批次，不重建被卸载、被接管或已关闭的成员。
    pub(in crate::plugin) async fn begin_evaluation(
        &self,
        refresh: &str,
        next: &str,
    ) -> anyhow::Result<()> {
        self.transition_batch(refresh, next).await
    }

    /// 仅收尾尚未提交终态的成员。不依赖失败的安装同步、目录或状态反序列化路径。
    pub(in crate::plugin) async fn fail_evaluation(&self, batch: &str) -> anyhow::Result<()> {
        self.transition_batch(batch, FAILED_BATCH).await
    }

    async fn transition_batch(&self, batch: &str, next: &str) -> anyhow::Result<()> {
        const SQL: &str = "UPDATE settings SET value=$1,updated_at=CURRENT_TIMESTAMP
            WHERE value=$2 AND substr(name,1,length($3))=$3 RETURNING name";
        macro_rules! transition {
            ($pool:expr, $sql:expr $(, $gate:literal)?) => {{
                let mut tx = $pool.begin_write().await?;
                $(sqlx::query($gate).execute(&mut *tx).await?;)?
                let keys: Vec<String> = sqlx::query_scalar($sql).bind(next).bind(batch).bind(BATCH_PREFIX).fetch_all(&mut *tx).await?;
                // 批次锁已持有。清除旧 preparing 或导致读取失败的坏记录，下一次刷新可以重新评估。
                if next == FAILED_BATCH {
                    for key in keys {
                        sqlx::query("DELETE FROM settings WHERE name=$1").bind(status_key(&key[BATCH_PREFIX.len()..])).execute(&mut *tx).await?;
                    }
                }
                tx.commit().await?;
            }};
        }
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                let mut settings = store.settings.write().await;
                let mut stale = BTreeSet::new();
                for (key, value) in settings.iter_mut() {
                    if let Some(vendor) = key.strip_prefix(BATCH_PREFIX)
                        && value == batch
                    {
                        if next == FAILED_BATCH {
                            stale.insert(status_key(vendor));
                        }
                        value.clear();
                        value.push_str(next);
                    }
                }
                settings.retain(|(key, _)| !stale.contains(key));
            }
            PluginStoreBackend::Sqlite(pool) => transition!(
                pool,
                SQL,
                "UPDATE vendor_atomic_revision SET revision=revision WHERE id=1"
            ),
            // 批次状态和 vendor_plugin_check: 租约分别由安装与检查流程消费。
            // 按安装清理顺序锁定本批次，不串行化无关插件。
            PluginStoreBackend::Postgres(pool) => transition!(
                pool,
                "WITH locked AS MATERIALIZED (SELECT name FROM settings
                 WHERE value=$2 AND starts_with(name,$3) ORDER BY name FOR UPDATE)
                 UPDATE settings SET value=$1,updated_at=CURRENT_TIMESTAMP
                 WHERE name IN (SELECT name FROM locked) AND value=$2 RETURNING name"
            ),
        }
        Ok(())
    }

    /// 一次读取共享安装、批次和结果；另一实例的运行时缓存可能还没有同步安装。
    pub(in crate::plugin) async fn evaluation_snapshots(
        &self,
    ) -> anyhow::Result<Vec<EvaluationSnapshot>> {
        const SQL: &str = "SELECT p.vendor_id,p.version,p.origin,b.value AS batch,s.value AS status
            FROM vendor_plugins p LEFT JOIN settings b ON b.name=($1 || p.vendor_id)
            LEFT JOIN settings s ON s.name=($2 || p.vendor_id)
            WHERE p.source='marketplace' AND p.origin IS NOT NULL";
        macro_rules! load {
            ($pool:expr) => {
                sqlx::query_as(SQL)
                    .bind(BATCH_PREFIX)
                    .bind(STATUS_PREFIX)
                    .fetch_all($pool)
                    .await?
            };
        }
        Ok(match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                let data = store.data.read().await;
                let settings = store.settings.read().await;
                let get = |key: String| {
                    settings
                        .iter()
                        .find(|(k, _)| *k == key)
                        .map(|(_, v)| v.clone())
                };
                data.installed
                    .values()
                    .filter(|p| p.source == "marketplace")
                    .filter_map(|p| {
                        Some(EvaluationSnapshot {
                            origin: p.origin.clone()?,
                            vendor_id: p.vendor_id.clone(),
                            version: p.version.clone(),
                            batch: get(batch_key(&p.vendor_id)),
                            status: get(status_key(&p.vendor_id)),
                        })
                    })
                    .collect()
            }
            PluginStoreBackend::Sqlite(pool) => load!(pool),
            PluginStoreBackend::Postgres(pool) => load!(pool),
        })
    }
}

#[cfg(any(test, feature = "test-support"))]
impl MemoryPluginStore {
    // 调用方持有安装写锁。与 SQL 一样，手动安装或卸载同时撤销旧批次写入资格。
    pub(super) async fn clear_evaluation(&self, vendor: &str) {
        let batch = batch_key(vendor);
        let status = status_key(vendor);
        self.settings
            .write()
            .await
            .retain(|(key, _)| key != &batch && key != &status);
    }
}

macro_rules! clear_evaluation {
    ($tx:expr, $vendor:expr) => {
        // 与 SettingsStore::compare_and_set 主键、伴随键的行锁顺序一致。
        for key in [batch_key($vendor), status_key($vendor)] {
            sqlx::query("DELETE FROM settings WHERE name=$1")
                .bind(key)
                .execute(&mut *$tx)
                .await
                .map_err(storage_error)?;
        }
    };
}
pub(super) use clear_evaluation;

/// Continuous authorization captured before preparing an automatic update.
/// Any write to a plugin source's automatic-update switch advances the revision.
/// Persistent backends compare it inside the installation transaction; the
/// manager owns the equivalent settings lock for the memory backend.
pub(crate) struct AutomaticInstall<'a> {
    pub revision: &'a str,
    pub batch: &'a str,
    pub include_prerelease: bool,
    pub scope_ids: &'a BTreeSet<String>,
    /// 按 ID 排序的连接行代际；与最终配置指纹来自同一快照。
    pub providers: &'a [(&'a str, i64)],
}

impl AutomaticInstall<'_> {
    /// 安装事务锁住配置写入后复检；同时拒绝新增、删除和跨 Vendor 改绑。
    pub(super) fn validate_providers<'a>(
        &self,
        providers: impl Iterator<Item = (&'a str, Option<&'a str>, i64)>,
    ) -> Result<(), PluginStorageError> {
        let mut count = 0;
        for (id, vendor, revision) in providers {
            if !vendor.is_some_and(|vendor| self.scope_ids.contains(vendor)) {
                continue;
            }
            count += 1;
            let index = self
                .providers
                .binary_search_by_key(&id, |(id, _)| *id)
                .map_err(|_| PluginStorageError::Changed)?;
            if self.providers[index].1 != revision {
                return Err(PluginStorageError::Changed);
            }
        }
        if count != self.providers.len() {
            return Err(PluginStorageError::Changed);
        }
        Ok(())
    }

    pub(super) fn validate_settings(
        &self,
        settings: &[(String, String)],
        vendor: &str,
    ) -> Result<(), PluginStorageError> {
        let revision = settings
            .iter()
            .find(|(key, _)| key == "vendor_plugin_auto_update_revision")
            .map(|(_, value)| value.as_str());
        let key = batch_key(vendor);
        if revision.unwrap_or("0") != self.revision
            || !settings.iter().any(|(k, v)| k == &key && v == self.batch)
        {
            return Err(PluginStorageError::Changed);
        }
        Ok(())
    }

    pub(super) fn validate_install(
        &self,
        next: &InstalledPlugin,
        previous: Option<&InstalledPlugin>,
        source: &PluginSourceSummary,
    ) -> Result<(), PluginStorageError> {
        let previous = previous.ok_or(PluginStorageError::Changed)?;
        let old_origin = parse_install_origin(previous)?.ok_or(PluginStorageError::Changed)?;
        let origin = parse_install_origin(next)?.ok_or(PluginStorageError::Changed)?;
        let old_version =
            semver::Version::parse(&previous.version).map_err(|_| PluginStorageError::Storage)?;
        let new_version =
            semver::Version::parse(&next.version).map_err(|_| PluginStorageError::Storage)?;
        if let Some(error) = &source.error {
            return Err(if error.code == "key_changed" {
                PluginStorageError::KeyChanged
            } else {
                PluginStorageError::Changed
            });
        }
        if !source.auto_update
            || source.public_key.is_empty()
            || source.fingerprint.is_empty()
            || previous.source != PluginSource::Marketplace.as_str()
            || next.source != PluginSource::Marketplace.as_str()
            || previous.vendor_id != next.vendor_id
            || old_origin.source_id != origin.source_id
            || old_origin.repository_id != origin.repository_id
            || source.include_prerelease != self.include_prerelease
            || (!self.include_prerelease && !new_version.pre.is_empty())
            || new_version.cmp_precedence(&old_version) != std::cmp::Ordering::Greater
            || next.data_epoch != previous.data_epoch
        {
            return Err(PluginStorageError::Changed);
        }
        Ok(())
    }
}
