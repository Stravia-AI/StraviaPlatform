use super::*;
use crate::storage::PromptAdmission;

#[derive(Clone, Copy)]
pub struct Lease<'a> {
    pub principal: &'a str,
    pub admission: &'a str,
    pub id: &'a str,
}
impl Lease<'_> {
    // 原生 PG18 连接与 PluginStore 的诊断连接共用锁序。返回值是签租约后才需更新的父节点。
    pub(crate) async fn insert_lineage<'a, C>(
        &self,
        conn: &mut C,
        epoch: i64,
        parent: Option<&'a str>,
    ) -> Result<Option<&'a str>>
    where
        for<'e> &'e mut C: sqlx::Executor<'e, Database = sqlx::Postgres>,
    {
        let (head, cursor, count): (Option<String>, Option<String>, i64) = match parent {
            Some(id) => sqlx::query_as(
                "SELECT boundary_head,model_turn_cursor,fork_count FROM vendor_atomic_checkpoints \
                 WHERE principal=$1 AND checkpoint_id=$2",
            )
            .bind(self.principal)
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(PluginError::MissingLineage)?,
            None => (None, None, 0),
        };
        // 饱和后只防 GC；未饱和时不能先持键共享锁再升级，末尾的 UPDATE 会再次确认父行存在。
        let branched = count >= 2;
        if branched {
            sqlx::query(
                "SELECT 1 FROM vendor_atomic_checkpoints WHERE principal=$1 AND checkpoint_id=$2 \
                 FOR KEY SHARE",
            )
            .bind(self.principal)
            .bind(parent)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(PluginError::MissingLineage)?;
        }
        sqlx::query(
            "INSERT INTO vendor_atomic_lineages(principal,admission_id,created_at,history_epoch,\
             boundary_head,model_turn_cursor,branched) VALUES($1,$2,clock_timestamp(),$3,$4,$5,$6)",
        )
        .bind(self.principal)
        .bind(self.admission)
        .bind(epoch)
        .bind(head)
        .bind(cursor)
        .bind(branched)
        .execute(conn)
        .await?;
        Ok(parent.filter(|_| !branched))
    }

    pub(crate) async fn finish_fork<C>(&self, conn: &mut C, parent: &str) -> Result<()>
    where
        for<'e> &'e mut C: sqlx::Executor<'e, Database = sqlx::Postgres>,
    {
        // 最后一条语句只在父行仍存在且计数饱和时标记分叉；线性首叉也必须返回父行。
        sqlx::query(
            "WITH parent AS ( \
                UPDATE vendor_atomic_checkpoints SET fork_count=LEAST(fork_count+1,2) \
                WHERE principal=$1 AND checkpoint_id=$2 RETURNING fork_count \
             ), branch AS ( \
                UPDATE vendor_atomic_lineages SET branched=true FROM parent \
                WHERE principal=$1 AND admission_id=$3 AND parent.fork_count>1 \
             ) SELECT fork_count FROM parent",
        )
        .bind(self.principal)
        .bind(parent)
        .bind(self.admission)
        .fetch_optional(conn)
        .await?
        .ok_or(PluginError::MissingLineage)?;
        Ok(())
    }

    pub(crate) const RETURN_LINEAR_FORK: &str = "UPDATE vendor_atomic_checkpoints SET fork_count=0 \
        WHERE principal=$1 AND checkpoint_id=$2 AND fork_count=1";
    pub(crate) const SATURATED_FORK: &str = "SELECT 1 FROM vendor_atomic_checkpoints \
        WHERE principal=$1 AND checkpoint_id=$2 AND fork_count>=2";

    async fn lock_lineage(&self, conn: &mut Connection) -> Result<()> {
        required(&[self.principal, self.admission, self.id])?;
        let epoch: i64 =
            sqlx::query_scalar("SELECT epoch FROM prompt_admission_epoch WHERE id=1 FOR SHARE")
                .fetch_one(&mut *conn)
                .await?;
        sqlx::query(
            "SELECT FROM vendor_atomic_lineages WHERE principal=$1 AND admission_id=$2 AND \
             history_epoch=$3 FOR UPDATE",
        )
        .bind(self.principal)
        .bind(self.admission)
        .bind(epoch)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(PluginError::Stale)?;
        Ok(())
    }
    pub(super) async fn lock(&self, conn: &mut Connection) -> Result<()> {
        self.lock_lineage(conn).await?;
        let live: Option<bool> = sqlx::query_scalar(
            "WITH held AS MATERIALIZED (SELECT expires_at FROM vendor_atomic_leases WHERE \
             principal=$1 AND admission_id=$2 AND lease_id=$3 FOR NO KEY UPDATE) SELECT \
             expires_at>clock_timestamp() FROM held",
        )
        .bind(self.principal)
        .bind(self.admission)
        .bind(self.id)
        .fetch_optional(conn)
        .await?;
        if live != Some(true) {
            return Err(PluginError::Stale);
        }
        Ok(())
    }
}
impl Pg18DomainStore {
    /// 首次准入才消耗父分支计数；复制、租约和 prompt 在同一事务内可见。
    pub async fn admit_plugin(
        &self,
        a: &PromptAdmission,
        epoch: i64,
        parent: Option<&str>,
        lease: &str,
        limit: u32,
    ) -> anyhow::Result<bool> {
        // 保留 AdmissionParentMissing 等领域错误，但不让失败行或 SQL 详情越过插件边界。
        self.admit_inner(a, epoch, parent, lease, limit)
            .await
            .map_err(|error| match error.downcast::<sqlx::Error>() {
                Ok(db) => PluginError::from(db).into(),
                Err(domain) => domain,
            })
    }
    async fn admit_inner(
        &self,
        a: &PromptAdmission,
        epoch: i64,
        parent: Option<&str>,
        lease: &str,
        limit: u32,
    ) -> anyhow::Result<bool> {
        required(&[lease])?;
        if let Some(id) = parent {
            required(&[id])?;
        }
        if !a.atomic_lineage_created || !(1..=1024).contains(&limit) {
            return Err(PluginError::Invalid.into());
        }
        let mut tx = self.pool.primary().begin().await?;
        let inserted = super::super::prompt_admissions::publish(&mut tx, a, epoch, true).await?;
        let scope = Lease {
            principal: &a.principal,
            admission: &a.id,
            id: lease,
        };
        let pending = if inserted {
            scope.insert_lineage(&mut *tx, epoch, parent).await?
        } else {
            sqlx::query(
                "SELECT FROM vendor_atomic_lineages WHERE principal=$1 AND admission_id=$2 AND \
                 history_epoch=$3 FOR UPDATE",
            )
            .bind(&a.principal)
            .bind(&a.id)
            .bind(epoch)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(PluginError::Stale)?;
            if sqlx::query(
                "SELECT FROM vendor_atomic_leases WHERE principal=$1 AND admission_id=$2 AND \
                 lease_id=$3",
            )
            .bind(&a.principal)
            .bind(&a.id)
            .bind(lease)
            .fetch_optional(&mut *tx)
            .await?
            .is_some()
            {
                scope.lock(&mut tx).await?;
                tx.commit().await?;
                return Ok(false);
            }
            None
        };
        // 已有准入不得再次复制。FK 触发器延至整条语句末尾，须先按原顺序锁住复制涉及
        // 的 provider，避免阻塞在 provider 时已经起租。RETURNING 聚合保证空集也按序执行。
        let granted = sqlx::query(
            "WITH copied AS (
                INSERT INTO vendor_atomic_cells(vendor_id,provider_id,principal,admission_id,
                    cell_key,revision,payload,journal_head)
                SELECT vendor_id,provider_id,principal,$2,cell_key,revision,payload,journal_head
                FROM vendor_atomic_checkpoint_cells WHERE principal=$1 AND checkpoint_id=$4
                ORDER BY provider_id,vendor_id,cell_key RETURNING provider_id
             ), protected AS (
                SELECT id FROM providers WHERE id IN (SELECT provider_id FROM copied)
                ORDER BY id FOR KEY SHARE
             ), cleared AS (
                DELETE FROM vendor_atomic_journal_pins
                WHERE principal=$1 AND admission_id=$2 AND lease_id=$3
                  AND (SELECT count(*) FROM protected)>=0 RETURNING 1
             ), active AS (
                SELECT count(*) AS leases FROM vendor_atomic_leases
                WHERE principal=$1 AND admission_id=$2 AND expires_at>clock_timestamp()
                  AND (SELECT count(*) FROM cleared)>=0
             )
             INSERT INTO vendor_atomic_leases(principal,admission_id,lease_id,expires_at)
             SELECT $1,$2,$3,clock_timestamp()+interval '120 seconds' FROM active WHERE leases<$5",
        )
        .bind(&a.principal)
        .bind(&a.id)
        .bind(lease)
        .bind(parent.filter(|_| inserted))
        .bind(i64::from(limit))
        .execute(&mut *tx)
        .await?;
        if granted.rows_affected() == 0 {
            return Err(PluginError::Limit.into());
        }
        if let Some(id) = pending {
            scope.finish_fork(&mut *tx, id).await?;
        }
        tx.commit().await?;
        Ok(inserted)
    }
    pub async fn renew_plugin_lease(&self, l: Lease<'_>, ms: i64) -> Result<()> {
        let mut tx = self.pool.primary().begin().await?;
        l.lock(&mut tx).await?;
        sqlx::query(
            "UPDATE vendor_atomic_leases SET expires_at=clock_timestamp()+$4::bigint*interval '1 \
             millisecond' WHERE principal=$1 AND admission_id=$2 AND lease_id=$3",
        )
        .bind(l.principal)
        .bind(l.admission)
        .bind(l.id)
        .bind(ttl(ms)?)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn release_plugin_lease(&self, l: Lease<'_>) -> Result<()> {
        let mut tx = self.pool.primary().begin().await?;
        l.lock_lineage(&mut tx).await?;
        sqlx::query(
            "WITH held AS MATERIALIZED (SELECT expires_at FROM vendor_atomic_leases WHERE \
             principal=$1 AND admission_id=$2 AND lease_id=$3 FOR UPDATE)
             DELETE FROM vendor_atomic_leases WHERE principal=$1 AND admission_id=$2 AND \
             lease_id=$3 AND (SELECT expires_at>clock_timestamp() FROM held) RETURNING lease_id",
        )
        .bind(l.principal)
        .bind(l.admission)
        .bind(l.id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(PluginError::Stale)?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn abandon_plugin_fork(&self, l: Lease<'_>, parent: &str) -> Result<()> {
        required(&[parent])?;
        let mut tx = self.pool.primary().begin().await?;
        // 归还尚未发布的分叉不需要活跃租约，过期但未回收时仍可且仅可归还一次。
        l.lock_lineage(&mut tx).await?;
        sqlx::query(
            "DELETE FROM vendor_atomic_leases WHERE principal=$1 AND admission_id=$2 AND \
             lease_id=$3 AND NOT EXISTS(SELECT FROM vendor_atomic_checkpoints WHERE principal=$1 \
             AND admission_id=$2) RETURNING lease_id",
        )
        .bind(l.principal)
        .bind(l.admission)
        .bind(l.id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(PluginError::Stale)?;
        if sqlx::query(Lease::RETURN_LINEAR_FORK)
            .bind(l.principal)
            .bind(parent)
            .execute(&mut *tx)
            .await?
            .rows_affected()
            == 0
        {
            // 已分叉时只归还租约；缺失或从未分叉的父节点仍拒绝归还。
            sqlx::query(Lease::SATURATED_FORK)
                .bind(l.principal)
                .bind(parent)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(PluginError::Stale)?;
        }
        tx.commit().await?;
        Ok(())
    }
    pub async fn cas_model_turn(
        &self,
        l: Lease<'_>,
        expected: Option<&str>,
        next: &str,
    ) -> Result<()> {
        let mut tx = self.pool.primary().begin().await?;
        l.lock(&mut tx).await?;
        if next.trim().is_empty()
            || next.contains('\0')
            || expected.is_some_and(|v| v.contains('\0'))
        {
            return Err(PluginError::Invalid);
        }
        sqlx::query(
            "UPDATE vendor_atomic_lineages SET model_turn_cursor=$4 WHERE principal=$1 AND \
             admission_id=$2 AND model_turn_cursor IS NOT DISTINCT FROM $3 RETURNING admission_id",
        )
        .bind(l.principal)
        .bind(l.admission)
        .bind(expected)
        .bind(next)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(PluginError::Stale)?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn checkpoint_plugin(&self, l: Lease<'_>, checkpoint: &str) -> Result<()> {
        required(&[checkpoint])?;
        let mut tx = self.pool.primary().begin().await?;
        l.lock(&mut tx).await?;
        sqlx::query(
            "INSERT INTO \
             vendor_atomic_checkpoints(principal,checkpoint_id,admission_id,lease_id,created_at,\
             boundary_head,model_turn_cursor) SELECT \
             principal,$3,admission_id,$4,clock_timestamp(),boundary_head,model_turn_cursor FROM \
             vendor_atomic_lineages WHERE principal=$1 AND admission_id=$2",
        )
        .bind(l.principal)
        .bind(l.admission)
        .bind(checkpoint)
        .bind(l.id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO \
             vendor_atomic_checkpoint_cells(principal,checkpoint_id,vendor_id,provider_id,\
             cell_key,revision,payload,journal_head) SELECT \
             principal,$3,vendor_id,provider_id,cell_key,revision,payload,journal_head FROM \
             vendor_atomic_cells WHERE principal=$1 AND admission_id=$2 ORDER BY \
             provider_id,vendor_id,cell_key",
        )
        .bind(l.principal)
        .bind(l.admission)
        .bind(checkpoint)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}
