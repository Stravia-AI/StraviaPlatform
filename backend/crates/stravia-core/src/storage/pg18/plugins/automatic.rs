use super::*;

#[derive(Debug)]
pub struct Check {
    pub vendor: String,
    pub revision: i64,
    pub generation: i64,
}

impl Pg18DomainStore {
    /// 来源即使关闭自动安装也可巡检。已认领的任务不被重复入队撤销。
    pub async fn enqueue_plugin_checks(&self, source: &str) -> Result<u64> {
        required(&[source])?;
        let mut tx = self.pool.primary().begin().await?;
        sqlx::query("SELECT id FROM vendor_plugin_sources WHERE id=$1 AND enabled FOR SHARE")
            .bind(source)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(PluginError::Stale)?;
        // 等待安装行时可能发生并发停用。EPQ 不会刷新子查询快照，
        // 必须在锁齐候选后用新语句查设置，且只处理已经上锁的安装。
        let vendors: Vec<String> = sqlx::query_scalar(
            "SELECT vendor_id FROM vendor_plugins WHERE source='marketplace' AND \
             origin::jsonb->>'source_id'=$1 ORDER BY vendor_id FOR SHARE",
        )
        .bind(source)
        .fetch_all(&mut *tx)
        .await?;
        let n = sqlx::query(
            "INSERT INTO settings(name,value)
             SELECT 'vendor_plugin_check:'||v,'{}' FROM unnest($1::text[]) v
             WHERE NOT EXISTS(SELECT FROM settings WHERE name='vendor_plugin_disabled:'||v)
             ORDER BY v ON CONFLICT DO NOTHING",
        )
        .bind(vendors)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(n)
    }
    pub async fn claim_plugin_check(&self, lease_ms: i64) -> Result<Option<Check>> {
        let ms = ttl(lease_ms)?;
        let mut tx = self.pool.primary().begin().await?;
        let claim: Option<(String, i64)> = sqlx::query_as(
            "SELECT p.vendor_id,p.revision FROM vendor_plugin_sources s
            JOIN vendor_plugins p ON p.source='marketplace' AND p.origin::jsonb->>'source_id'=s.id
            JOIN settings q ON q.name='vendor_plugin_check:'||p.vendor_id WHERE s.enabled
            AND NOT EXISTS(SELECT FROM settings WHERE name='vendor_plugin_disabled:'||p.vendor_id)
            AND CASE WHEN starts_with(q.name,'vendor_plugin_check:') THEN \
             coalesce((q.value::jsonb->>'lease_until')::numeric,0)<=extract(epoch FROM \
             clock_timestamp()) ELSE false END
            ORDER BY q.updated_at,p.vendor_id LIMIT 1 FOR SHARE OF s,p SKIP LOCKED \
             FOR NO KEY UPDATE OF q SKIP LOCKED",
        )
        .fetch_optional(&mut *tx)
        .await?;
        let Some((vendor, revision)) = claim else {
            return Ok(None);
        };
        let generation = sqlx::query_scalar(
            "UPDATE settings SET \
             value=jsonb_build_object('generation',nextval('vendor_plugin_check_seq'),'\
             lease_until',extract(epoch FROM \
             clock_timestamp())+$2::bigint/1000.0)::text,updated_at=clock_timestamp() WHERE \
             name='vendor_plugin_check:'||$1 RETURNING (NEW.value::jsonb->>'generation')::bigint",
        )
        .bind(&vendor)
        .bind(ms)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(Check {
            vendor,
            revision,
            generation,
        }))
    }
    pub async fn finish_plugin_check(&self, c: &Check) -> Result<()> {
        required(&[&c.vendor])?;
        if c.revision <= 0 || c.generation <= 0 {
            return Err(PluginError::Invalid);
        }
        let mut tx = self.pool.primary().begin().await?;
        sqlx::query(
            "SELECT vendor_id FROM vendor_plugins WHERE vendor_id=$1 AND revision=$2 FOR SHARE",
        )
        .bind(&c.vendor)
        .bind(c.revision)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(PluginError::Stale)?;
        sqlx::query(
            "DELETE FROM settings WHERE name='vendor_plugin_check:'||$1 AND \
             (value::jsonb->>'generation')::bigint=$2 AND \
             (value::jsonb->>'lease_until')::numeric>extract(epoch FROM clock_timestamp()) \
             RETURNING name",
        )
        .bind(&c.vendor)
        .bind(c.generation)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(PluginError::Stale)?;
        tx.commit().await?;
        Ok(())
    }
}
