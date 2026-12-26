use super::*;
use crate::plugin::marketplace::{CachedCatalog, PluginSourceSummary};
use sqlx::types::Json;

// 来源已上锁，按安装顺序撤销检查；停用来源不卸载现有组件。
async fn revoke_checks(conn: &mut Connection, id: &str) -> Result<()> {
    sqlx::query(
        "WITH vendors AS MATERIALIZED (SELECT vendor_id FROM vendor_plugins WHERE \
         source='marketplace' AND origin::jsonb->>'source_id'=$1 ORDER BY vendor_id FOR SHARE),
         locked AS MATERIALIZED (SELECT name FROM settings WHERE name IN
             (SELECT 'vendor_plugin_check:'||vendor_id FROM vendors) ORDER BY name FOR UPDATE)
         DELETE FROM settings WHERE name IN (SELECT name FROM locked)",
    )
    .bind(id)
    .execute(conn)
    .await?;
    Ok(())
}

pub struct CatalogRefresh<'a> {
    pub source: &'a str,
    pub generation: i64,
    pub catalogs: &'a [CachedCatalog],
    pub incomplete: bool,
}
impl Pg18DomainStore {
    pub async fn plugin_source(&self, id: &str) -> Result<Option<PluginSourceSummary>> {
        required(&[id])?;
        Ok(sqlx::query_scalar::<_, Json<PluginSourceSummary>>(
            "SELECT source_json FROM vendor_plugin_sources WHERE id=$1",
        )
        .bind(id)
        .fetch_optional(self.pool.primary())
        .await?
        .map(|Json(s)| s))
    }
    pub async fn plugin_catalogs(&self, id: &str) -> Result<Vec<CachedCatalog>> {
        required(&[id])?;
        Ok(sqlx::query_scalar::<_, Json<CachedCatalog>>(
            "SELECT catalog_json FROM vendor_plugin_catalogs WHERE source_id=$1 ORDER BY \
             release_id",
        )
        .bind(id)
        .fetch_all(self.pool.primary())
        .await?
        .into_iter()
        .map(|Json(c)| c)
        .collect())
    }
    pub async fn delete_plugin_source(&self, expected: &PluginSourceSummary) -> Result<()> {
        required(&[&expected.id])?;
        let mut tx = self.pool.primary().begin().await?;
        sqlx::query(
            "DELETE FROM vendor_plugin_sources WHERE id=$1 AND source_json=$2 RETURNING id",
        )
        .bind(&expected.id)
        .bind(Json(expected))
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(PluginError::Stale)?;
        revoke_checks(&mut tx, &expected.id).await?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn put_plugin_source(
        &self,
        s: &PluginSourceSummary,
        expected: Option<&PluginSourceSummary>,
    ) -> Result<()> {
        required(&[&s.id, &s.repository, &s.fingerprint, &s.public_key])?;
        if s.repository_id == 0
            || s.trust_revision < 1
            || expected.is_some_and(|e| {
                e.id != s.id
                    || e.repository_id != s.repository_id
                    || e.trust_revision > s.trust_revision
                    || ((s.fingerprint != e.fingerprint || s.public_key != e.public_key)
                        && s.trust_revision == e.trust_revision)
            })
        {
            return Err(PluginError::Invalid);
        }
        let mut tx = self.pool.primary().begin().await?;
        if let Some(old) = expected {
            sqlx::query(
                "UPDATE vendor_plugin_sources SET \
                 source_json=$2,repository=$3,fingerprint=$4,trust_revision=$5,enabled=$6,\
                 check_generation=0,incomplete=false WHERE id=$1 AND source_json=$7 RETURNING id",
            )
            .bind(&s.id)
            .bind(Json(s))
            .bind(&s.repository)
            .bind(&s.fingerprint)
            .bind(s.trust_revision)
            .bind(s.enabled)
            .bind(Json(old))
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(PluginError::Stale)?;
            revoke_checks(&mut tx, &s.id).await?;
            if old.trust_revision != s.trust_revision {
                sqlx::query("DELETE FROM vendor_plugin_catalogs WHERE source_id=$1")
                    .bind(&s.id)
                    .execute(&mut *tx)
                    .await?;
            }
        } else {
            sqlx::query(
                "INSERT INTO \
                 vendor_plugin_sources(id,source_json,repository_id,repository,fingerprint,\
                 trust_revision,enabled) VALUES($1,$2,$3,$4,$5,$6,$7)",
            )
            .bind(&s.id)
            .bind(Json(s))
            .bind(s.repository_id.to_string())
            .bind(&s.repository)
            .bind(&s.fingerprint)
            .bind(s.trust_revision)
            .bind(s.enabled)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }
    pub async fn begin_catalog_refresh(&self, id: &str, trust: i64) -> Result<i64> {
        required(&[id])?;
        if trust <= 0 {
            return Err(PluginError::Invalid);
        }
        sqlx::query_scalar(
            "UPDATE vendor_plugin_sources SET check_generation=nextval('vendor_plugin_check_seq') \
             WHERE id=$1 AND trust_revision=$2 AND enabled RETURNING NEW.check_generation",
        )
        .bind(id)
        .bind(trust)
        .fetch_optional(self.pool.primary())
        .await?
        .ok_or(PluginError::Stale)
    }
    /// 先按数据库排序一次性锁住全部来源；过期的检查不能覆盖更新快照。
    pub async fn replace_catalogs(&self, changes: &[CatalogRefresh<'_>]) -> Result<()> {
        if changes.is_empty() {
            return Err(PluginError::Invalid);
        }
        let mut ids = Vec::new();
        for c in changes {
            required(&[c.source])?;
            if c.generation <= 0
                || c.catalogs
                    .iter()
                    .any(|r| r.source_id != c.source || r.release_id == 0)
            {
                return Err(PluginError::Invalid);
            }
            ids.push(c.source);
        }
        let mut tx = self.pool.primary().begin().await?;
        let locked: std::collections::HashMap<String, i64> = sqlx::query_as::<_, (String, i64)>(
            "SELECT id,check_generation FROM vendor_plugin_sources WHERE id=ANY($1) AND enabled \
             ORDER BY id FOR NO KEY UPDATE",
        )
        .bind(ids)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .collect();
        if changes.len() != locked.len()
            || changes
                .iter()
                .any(|c| locked.get(c.source) != Some(&c.generation))
        {
            return Err(PluginError::Stale);
        }
        for c in changes {
            sqlx::query("DELETE FROM vendor_plugin_catalogs WHERE source_id=$1")
                .bind(c.source)
                .execute(&mut *tx)
                .await?;
            for catalog in c.catalogs {
                sqlx::query(
                    "INSERT INTO vendor_plugin_catalogs(source_id,release_id,catalog_json) \
                     VALUES($1,$2,$3)",
                )
                .bind(c.source)
                .bind(catalog.release_id.to_string())
                .bind(Json(catalog))
                .execute(&mut *tx)
                .await?;
            }
            sqlx::query(
                "UPDATE vendor_plugin_sources SET \
                 incomplete=$2,check_generation=0,source_json=(source_json-'refreshing'\
                 )||jsonb_build_object('checked_at',floor(extract(epoch FROM \
                 clock_timestamp()))::bigint,'succeeded_at',floor(extract(epoch FROM \
                 clock_timestamp()))::bigint,'error',NULL) WHERE id=$1",
            )
            .bind(c.source)
            .bind(c.incomplete)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }
    /// 冲突粘滞：即使后来重新观察到旧摘要，也不允许自动解除。
    pub async fn record_plugin_digest(
        &self,
        source: &str,
        vendor: &str,
        version: &str,
        digest: &str,
    ) -> Result<bool> {
        required(&[source, vendor, version, digest])?;
        let mut tx = self.pool.primary().begin().await?;
        sqlx::query("SELECT id FROM vendor_plugin_sources WHERE id=$1 FOR NO KEY UPDATE")
            .bind(source)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(PluginError::Stale)?;
        let conflict = sqlx::query_scalar(
            "INSERT INTO vendor_plugin_seen_digests(source_id,vendor_id,version,digest) \
             VALUES($1,$2,$3,$4) ON CONFLICT(source_id,vendor_id,version) DO UPDATE SET \
             conflict=vendor_plugin_seen_digests.conflict OR \
             vendor_plugin_seen_digests.digest<>excluded.digest RETURNING conflict",
        )
        .bind(source)
        .bind(vendor)
        .bind(version)
        .bind(digest)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(conflict)
    }
}
