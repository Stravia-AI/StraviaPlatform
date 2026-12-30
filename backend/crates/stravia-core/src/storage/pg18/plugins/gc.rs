//! 每类领取一个有界批次。无外键的日志前驱从叶向根回收；引用在锁后重新检查。
use super::*;
use sqlx::{AssertSqlSafe, Connection as _};
use std::time::Duration;

#[derive(Default, Debug)]
pub struct Collection {
    pub claimed: u64,
    pub deleted: u64,
    pub deferred: u64,
}
struct Target {
    table: &'static str,
    key: &'static str,
    free: &'static str,
}
const JOURNAL: Target = Target {
    table: "vendor_atomic_journal_nodes",
    key: "node_id",
    free: "
    NOT EXISTS(SELECT FROM vendor_atomic_journal_pins WHERE node_id=e.node_id)
    AND NOT EXISTS(SELECT FROM vendor_atomic_cells WHERE journal_head=e.node_id)
    AND NOT EXISTS(SELECT FROM vendor_atomic_checkpoint_cells WHERE journal_head=e.node_id)
    AND NOT EXISTS(SELECT FROM vendor_atomic_journal_nodes WHERE previous_id=e.node_id)",
};
const FACT: Target = Target {
    table: "vendor_atomic_boundary_facts",
    key: "node_id",
    free: "
    NOT EXISTS(SELECT FROM vendor_atomic_lineages WHERE boundary_head=e.node_id)
    AND NOT EXISTS(SELECT FROM vendor_atomic_checkpoints WHERE boundary_head=e.node_id)
    AND NOT EXISTS(SELECT FROM vendor_atomic_boundary_facts WHERE previous_id=e.node_id)",
};
// 只有过期清理拿到租约锁并提交删除后，才允许回收对应状态。
// SKIP LOCKED 留下的行可能正在续约，不能用旧快照上的 expires_at 绕过它。
const LINEAGE: Target = Target {
    table: "vendor_atomic_lineages",
    key: "admission_id",
    free: "
    NOT EXISTS(SELECT FROM prompt_admissions WHERE principal=e.principal AND id=e.admission_id)
    AND NOT EXISTS(SELECT FROM vendor_atomic_leases WHERE principal=e.principal AND \
           admission_id=e.admission_id)",
};
const CHECKPOINT: Target = Target {
    table: "vendor_atomic_checkpoints",
    key: "checkpoint_id",
    free: "
    NOT EXISTS(SELECT FROM prompt_admissions WHERE principal=e.principal AND id=e.admission_id)
    AND NOT EXISTS(SELECT FROM vendor_atomic_leases WHERE principal=e.principal AND \
           admission_id=e.admission_id)
    AND NOT EXISTS(SELECT FROM turn_nodes WHERE atomic_checkpoint_principal=e.principal AND \
           atomic_checkpoint_id=e.checkpoint_id)
    AND NOT EXISTS(SELECT FROM native_compactions WHERE principal=e.principal AND \
           atomic_checkpoint_id=e.checkpoint_id)",
};
impl Target {
    async fn remove(
        &self,
        conn: &mut Connection,
        principal: &str,
        id: &str,
    ) -> sqlx::Result<(bool, Option<i64>)> {
        let Self { table, key, free } = self;
        // 升级行锁不能排队等待正在安装引用的事务。升锁后使用新快照复核。
        let lock = format!("SELECT FROM {table} WHERE principal=$1 AND {key}=$2 FOR UPDATE NOWAIT");
        sqlx::query(AssertSqlSafe(lock.as_str()))
            .bind(principal)
            .bind(id)
            .fetch_one(&mut *conn)
            .await?;
        // Provider 删除可能按相反顺序级联到同一批 cell。先在本行保存点内
        // 无等待地锁齐子行，再显式/级联删除；不能持前序 cell 等待另一事务。
        let cells = match *table {
            "vendor_atomic_lineages" => Some(
                "SELECT FROM vendor_atomic_cells WHERE principal=$1 AND admission_id=$2 AND principal<>'' FOR UPDATE NOWAIT",
            ),
            "vendor_atomic_checkpoints" => Some(
                "SELECT FROM vendor_atomic_checkpoint_cells WHERE principal=$1 AND checkpoint_id=$2 FOR UPDATE NOWAIT",
            ),
            _ => None,
        };
        if let Some(lock_cells) = cells {
            sqlx::query(lock_cells)
                .bind(principal)
                .bind(id)
                .execute(&mut *conn)
                .await?;
        }
        let returning = if self.table == JOURNAL.table {
            "e.content_id"
        } else {
            "NULL::bigint"
        };
        let delete = format!(
            "DELETE FROM {table} e WHERE e.principal=$1 AND e.{key}=$2 AND {free} RETURNING \
             {returning}"
        );
        let Some(body) = sqlx::query_scalar::<_, Option<i64>>(AssertSqlSafe(delete.as_str()))
            .bind(principal)
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?
        else {
            return Ok((false, None));
        };
        if self.table == LINEAGE.table {
            sqlx::query(
                "DELETE FROM vendor_atomic_cells WHERE principal=$1 AND admission_id=$2 AND \
                 principal<>''",
            )
            .bind(principal)
            .bind(id)
            .execute(&mut *conn)
            .await?;
        }
        Ok((true, body))
    }
    async fn collect(
        &self,
        store: &Pg18DomainStore,
        limit: i64,
        age: Option<i64>,
        stats: &mut Collection,
    ) -> Result<()> {
        let Self { table, key, free } = self;
        let mut tx = store.pool.primary().begin().await?;
        sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
            .execute(&mut *tx)
            .await?;
        let cutoff = if age.is_some() {
            "e.created_at<=clock_timestamp()-$2::bigint*interval '1 millisecond' AND"
        } else {
            ""
        };
        // v2 这些表没有 gc_candidate_at；仅异常阻断时记录跨副本退避，不篡改 created_at。
        let query = format!(
            "SELECT e.principal,e.{key},k.name FROM {table} e CROSS JOIN LATERAL
            (SELECT 'vendor_gc:{table}:'||jsonb_build_array(e.principal,e.{key})::text AS name) k
            WHERE {cutoff} {free} AND NOT EXISTS(SELECT FROM settings s WHERE s.name=k.name AND \
             s.updated_at>clock_timestamp()-interval '60 seconds')
            ORDER BY e.principal,e.{key} LIMIT $1 FOR NO KEY UPDATE OF e SKIP LOCKED"
        );
        let mut claim =
            sqlx::query_as::<_, (String, String, String)>(AssertSqlSafe(query.as_str()))
                .bind(limit);
        if let Some(age) = age {
            claim = claim.bind(age);
        }
        let rows = claim.fetch_all(&mut *tx).await?;
        let mut released = Vec::new();
        for (p, id, backoff) in rows {
            // SKIP LOCKED 读取的快照可能早于上一批提交的退避标记。
            if sqlx::query(
                "SELECT FROM settings WHERE name=$1 AND updated_at>clock_timestamp()-interval '60 \
                 seconds'",
            )
            .bind(&backoff)
            .fetch_optional(&mut *tx)
            .await?
            .is_some()
            {
                continue;
            }
            stats.claimed += 1;
            let mut row = tx.begin().await?;
            match self.remove(&mut row, &p, &id).await {
                Ok((deleted, body)) => {
                    row.commit().await?;
                    released.extend(body);
                    stats.deleted += u64::from(deleted);
                    sqlx::query("DELETE FROM settings WHERE name=$1")
                        .bind(backoff)
                        .execute(&mut *tx)
                        .await?;
                }
                Err(sqlx::Error::Database(e))
                    if matches!(e.code().as_deref(), Some("23001" | "23503" | "55P03")) =>
                {
                    row.rollback().await?;
                    sqlx::query(
                        "INSERT INTO settings(name,value,updated_at) \
                         VALUES($1,'blocked',clock_timestamp()) ON CONFLICT(name) DO UPDATE SET \
                         updated_at=clock_timestamp()",
                    )
                    .bind(backoff)
                    .execute(&mut *tx)
                    .await?;
                    stats.deferred += 1;
                }
                Err(e) => return Err(e.into()),
            }
        }
        if !released.is_empty() {
            let scopes: Vec<i64> =
                sqlx::query_scalar("SELECT DISTINCT scope_id FROM contents WHERE id=ANY($1)")
                    .bind(released)
                    .fetch_all(&mut *tx)
                    .await?;
            sqlx::query(crate::content_store::postgres::DIRTY_SCOPES)
                .bind(scopes)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}
impl Pg18DomainStore {
    /// 每类至多 limit 个；只在 deleted 非零时继续排空。
    pub async fn collect_plugin_state(
        &self,
        limit: u32,
        retention: Duration,
    ) -> Result<Collection> {
        if !(1..=256).contains(&limit) {
            return Err(PluginError::Invalid);
        }
        let age = i64::try_from(retention.as_millis()).map_err(|_| PluginError::Invalid)?;
        if age > 3_155_760_000_000 {
            return Err(PluginError::Invalid);
        }
        let limit = i64::from(limit);
        let mut stats = Collection::default();
        sqlx::query(
            "WITH expired AS (SELECT principal,admission_id,lease_id FROM vendor_atomic_leases \
             WHERE expires_at<=clock_timestamp() ORDER BY \
             expires_at,principal,admission_id,lease_id LIMIT $1 FOR UPDATE SKIP LOCKED) DELETE \
             FROM vendor_atomic_leases l USING expired x WHERE \
             (l.principal,l.admission_id,l.lease_id)=(x.principal,x.admission_id,x.lease_id) \
             AND l.expires_at<=clock_timestamp()",
        )
        .bind(limit)
        .execute(self.pool.primary())
        .await?;
        // 过期删除已跳过持锁续约的租约；清 pin 时不能再以旧快照的到期时间越过这把锁。
        sqlx::query(
            "WITH expired AS (SELECT p.ctid FROM vendor_atomic_journal_pins p JOIN \
             vendor_atomic_journal_nodes n USING(node_id)
            WHERE NOT EXISTS(SELECT FROM vendor_atomic_leases l WHERE l.principal=p.principal AND \
             l.admission_id=p.admission_id AND l.lease_id=p.lease_id)
            OR NOT EXISTS(SELECT FROM providers v JOIN vendor_plugins vp ON \
             vp.vendor_id=coalesce((SELECT vendor_id FROM vendor_plugins WHERE \
             vendor_id=v.vendor),(SELECT vendor_id FROM vendor_plugins WHERE \
             descriptor->>'kind'='fallback' ORDER BY vendor_id LIMIT 1)) WHERE v.id=n.provider_id AND v.vendor=n.vendor_id \
             AND vp.data_epoch=n.data_epoch)
            ORDER BY p.principal,p.admission_id,p.lease_id,p.node_id LIMIT $1 FOR UPDATE OF p SKIP LOCKED) DELETE FROM \
             vendor_atomic_journal_pins WHERE ctid IN (SELECT ctid FROM expired)",
        )
        .bind(limit)
        .execute(self.pool.primary())
        .await?;
        for target in [CHECKPOINT, LINEAGE] {
            target.collect(self, limit, Some(age), &mut stats).await?;
        }
        for target in [JOURNAL, FACT] {
            target.collect(self, limit, None, &mut stats).await?;
        }
        Ok(stats)
    }
}
