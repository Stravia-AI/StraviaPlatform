//! PG18 插件事务。写入顺序为来源 → 安装 → 设置 → 连接 → 围栏 → 血统 → 租约 → 日志。
//! 启停独立于签名描述符，巡检租约和回收退避使用 settings 的保留键，不修改基线。
use super::{Connection, Pg18DomainStore};
use crate::plugin::{PluginInstallOrigin, PluginSource};
use serde_json::Value;
use sqlx::Row;

mod admission;
mod atomic_journal;
mod automatic;
mod gc;
mod marketplace;
pub use admission::Lease;
pub use atomic_journal::{Journal, Snapshot};
pub use automatic::Check;
pub use gc::Collection;
pub use marketplace::CatalogRefresh;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum PluginError {
    #[error("invalid plugin storage input")]
    Invalid,
    #[error("plugin state changed or unavailable")]
    Stale,
    #[error("duplicate or conflicting publication")]
    Conflict,
    #[error("referenced or missing dependency")]
    Reference,
    #[error("quota exceeded")]
    Limit,
    #[error("plugin storage failure ({0})")]
    Storage(String),
}
// 数据库错误详情可能含失败行（包括私有状态），只透传 SQLSTATE。
impl From<sqlx::Error> for PluginError {
    fn from(e: sqlx::Error) -> Self {
        match e.as_database_error().and_then(|e| e.code()).as_deref() {
            Some("23001" | "23503") => Self::Reference,
            Some("23505") => Self::Conflict,
            Some("23514" | "22003") => Self::Invalid,
            code => Self::Storage(code.unwrap_or("sqlx").to_owned()),
        }
    }
}
type Result<T> = std::result::Result<T, PluginError>;
pub(super) fn required(fields: &[&str]) -> Result<()> {
    if fields
        .iter()
        .any(|s| s.trim().is_empty() || s.len() > 1024 || s.contains('\0'))
    {
        return Err(PluginError::Invalid);
    }
    Ok(())
}
fn ttl(ms: i64) -> Result<i64> {
    if (1..=86_400_000).contains(&ms) {
        Ok(ms)
    } else {
        Err(PluginError::Invalid)
    }
}

pub struct Package<'a> {
    pub vendor: &'a str,
    pub version: &'a str,
    pub source: PluginSource,
    pub descriptor: &'a Value,
    pub digest: &'a str,
    pub data_epoch: i64,
    pub origin: Option<&'a PluginInstallOrigin>,
}
#[derive(Debug, PartialEq, Eq)]
pub struct Revision {
    pub previous: Option<i64>,
    pub current: i64,
}
pub struct PrivateState {
    pub format: String,
    pub payload: Vec<u8>,
}

async fn owner(conn: &mut Connection, vendor: &str, provider: &str, epoch: i64) -> Result<()> {
    required(&[vendor, provider])?;
    if epoch < 0 {
        return Err(PluginError::Invalid);
    }
    let (id, current): (String, i64) = sqlx::query_as(
        "SELECT vendor_id,data_epoch FROM vendor_plugins WHERE vendor_id=$1 OR \
         descriptor->>'kind'='fallback' ORDER BY vendor_id=$1 DESC,vendor_id LIMIT 1 FOR SHARE",
    )
    .bind(vendor)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(PluginError::Stale)?;
    if current != epoch {
        return Err(PluginError::Stale);
    }
    sqlx::query(
        "SELECT id FROM providers WHERE id=$1 AND vendor=$2 AND NOT EXISTS (SELECT FROM settings \
         WHERE name='vendor_plugin_disabled:'||$3) FOR SHARE",
    )
    .bind(provider)
    .bind(vendor)
    .bind(id)
    .fetch_optional(conn)
    .await?
    .ok_or(PluginError::Stale)?;
    Ok(())
}
// 调用方持有安装行。覆盖安装只清理旧任务及评估结果，不能顺带重新启用插件。
async fn clear_evaluation(conn: &mut Connection, vendor: &str, uninstall: bool) -> Result<()> {
    sqlx::query(
        "WITH locked AS MATERIALIZED (
            SELECT name FROM settings WHERE name IN ('vendor_plugin_check:'||$1,
                'vendor_plugin_auto_update_status:'||$1,'vendor_plugin_auto_update_status:batch:'||$1)
                OR ($2 AND name='vendor_plugin_disabled:'||$1)
            ORDER BY name FOR UPDATE
        ) DELETE FROM settings WHERE name IN (SELECT name FROM locked)",
    )
    .bind(vendor)
    .bind(uninstall)
    .execute(conn)
    .await?;
    Ok(())
}
impl Pg18DomainStore {
    /// 调用者已完成组件准入、签名和影响预览；提交时复检来源与已见摘要。
    pub async fn install_plugin(&self, p: &Package<'_>, expected: Option<i64>) -> Result<Revision> {
        required(&[p.vendor, p.version, p.digest])?;
        if p.data_epoch < 0
            || expected.is_some_and(|n| n <= 0)
            || !p.descriptor.is_object()
            || p.origin.is_some() != (p.source == PluginSource::Marketplace)
        {
            return Err(PluginError::Invalid);
        }
        let mut tx = self.pool.primary().begin().await?;
        if let Some(origin) = p.origin {
            required(&[
                &origin.source_id,
                &origin.public_key_fingerprint,
                &origin.artifact_sha256,
            ])?;
            sqlx::query(
                "SELECT id FROM vendor_plugin_sources WHERE id=$1 AND repository_id=$2 AND \
                 fingerprint=$3 AND trust_revision=$4 AND enabled AND \
                 (source_json#>>'{error,code}') IS DISTINCT FROM 'key_changed' FOR SHARE",
            )
            .bind(&origin.source_id)
            .bind(origin.repository_id.to_string())
            .bind(&origin.public_key_fingerprint)
            .bind(origin.trust_revision)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(PluginError::Stale)?;
            sqlx::query(
                "SELECT digest FROM vendor_plugin_seen_digests WHERE source_id=$1 AND \
                 vendor_id=$2 AND version=$3 AND digest=$4 AND NOT conflict",
            )
            .bind(&origin.source_id)
            .bind(p.vendor)
            .bind(p.version)
            .bind(p.digest)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(PluginError::Conflict)?;
        }
        let origin = p
            .origin
            .map(serde_json::to_string)
            .transpose()
            .map_err(|_| PluginError::Invalid)?;
        let row = if let Some(rev) = expected {
            sqlx::query(
                "UPDATE vendor_plugins SET \
                 version=$2,source=$3,descriptor=$4,digest=$5,data_epoch=$6,origin=$7,\
                 installed_at=clock_timestamp(),revision=greatest(revision+1,nextval('\
                 vendor_plugin_check_seq')) WHERE vendor_id=$1 AND revision=$8 AND data_epoch<=$6 \
                 RETURNING OLD.revision AS previous,NEW.revision AS current",
            )
            .bind(p.vendor)
            .bind(p.version)
            .bind(p.source.as_str())
            .bind(p.descriptor)
            .bind(p.digest)
            .bind(p.data_epoch)
            .bind(origin)
            .bind(rev)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(PluginError::Stale)?
        } else {
            sqlx::query(
                "INSERT INTO \
                 vendor_plugins(vendor_id,version,source,descriptor,digest,data_epoch,origin,\
                 installed_at,revision) \
                 VALUES($1,$2,$3,$4,$5,$6,$7,clock_timestamp(),nextval('vendor_plugin_check_seq'\
                 )) RETURNING OLD.revision AS previous,NEW.revision AS current",
            )
            .bind(p.vendor)
            .bind(p.version)
            .bind(p.source.as_str())
            .bind(p.descriptor)
            .bind(p.digest)
            .bind(p.data_epoch)
            .bind(origin)
            .fetch_one(&mut *tx)
            .await?
        };
        if expected.is_some() {
            clear_evaluation(&mut tx, p.vendor, false).await?;
        }
        let result = Revision {
            previous: row.try_get("previous")?,
            current: row.try_get("current")?,
        };
        tx.commit().await?;
        Ok(result)
    }
    pub async fn set_plugin_enabled(
        &self,
        vendor: &str,
        expected: i64,
        enabled: bool,
    ) -> Result<i64> {
        required(&[vendor])?;
        if expected <= 0 {
            return Err(PluginError::Invalid);
        }
        let mut tx = self.pool.primary().begin().await?;
        let next = sqlx::query_scalar(
            "UPDATE vendor_plugins SET \
             revision=greatest(revision+1,nextval('vendor_plugin_check_seq')) WHERE vendor_id=$1 \
             AND revision=$2 RETURNING NEW.revision",
        )
        .bind(vendor)
        .bind(expected)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(PluginError::Stale)?;
        if enabled {
            sqlx::query("DELETE FROM settings WHERE name='vendor_plugin_disabled:'||$1")
                .bind(vendor)
                .execute(&mut *tx)
                .await?;
        } else {
            sqlx::query(
                "INSERT INTO settings(name,value) VALUES('vendor_plugin_disabled:'||$1,'1') ON \
                 CONFLICT DO NOTHING",
            )
            .bind(vendor)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(next)
    }
    pub async fn uninstall_plugin(&self, vendor: &str, expected: i64) -> Result<()> {
        required(&[vendor])?;
        if expected <= 0 {
            return Err(PluginError::Invalid);
        }
        let mut tx = self.pool.primary().begin().await?;
        sqlx::query(
            "DELETE FROM vendor_plugins WHERE vendor_id=$1 AND revision=$2 RETURNING OLD.revision",
        )
        .bind(vendor)
        .bind(expected)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(PluginError::Stale)?;
        clear_evaluation(&mut tx, vendor, true).await?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn write_plugin_state(
        &self,
        vendor: &str,
        provider: &str,
        epoch: i64,
        state: &PrivateState,
    ) -> Result<()> {
        required(&[&state.format])?;
        if state.payload.len() > 262144 {
            return Err(PluginError::Limit);
        }
        serde_json::from_slice::<serde::de::IgnoredAny>(&state.payload)
            .map_err(|_| PluginError::Invalid)?;
        let mut tx = self.pool.primary().begin().await?;
        owner(&mut tx, vendor, provider, epoch).await?;
        sqlx::query(
            "INSERT INTO \
             vendor_private_state(provider_id,vendor_id,format_version,payload,updated_at) \
             VALUES($1,$2,$3,$4,clock_timestamp()) ON CONFLICT(provider_id) DO UPDATE SET \
             vendor_id=$2,format_version=$3,payload=$4,updated_at=clock_timestamp()",
        )
        .bind(provider)
        .bind(vendor)
        .bind(&state.format)
        .bind(&state.payload)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn read_plugin_state(
        &self,
        vendor: &str,
        provider: &str,
        epoch: i64,
    ) -> Result<Option<PrivateState>> {
        let mut tx = self.pool.primary().begin().await?;
        owner(&mut tx, vendor, provider, epoch).await?;
        let row: Option<(String, Vec<u8>)> = sqlx::query_as(
            "SELECT format_version,payload FROM vendor_private_state WHERE vendor_id=$1 AND \
             provider_id=$2",
        )
        .bind(vendor)
        .bind(provider)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(row.map(|(format, payload)| PrivateState { format, payload }))
    }
    pub async fn set_plugin_recovery(
        &self,
        provider: &str,
        kind: &str,
        pending: bool,
    ) -> Result<Vec<String>> {
        required(&[provider])?;
        if !matches!(kind, "credentials" | "models" | "options") {
            return Err(PluginError::Invalid);
        }
        sqlx::query_scalar(
            "UPDATE providers SET vendor_recovery_kinds=ARRAY(SELECT DISTINCT k FROM \
             unnest(array_append(vendor_recovery_kinds,$2)) k WHERE k<>$2 OR $3 ORDER BY k) WHERE \
             id=$1 RETURNING vendor_recovery_kinds",
        )
        .bind(provider)
        .bind(kind)
        .bind(pending)
        .fetch_optional(self.pool.primary())
        .await?
        .ok_or(PluginError::Stale)
    }
}
