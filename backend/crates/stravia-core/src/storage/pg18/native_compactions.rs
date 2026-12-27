//! 检查点、确认和回收状态在主记录上；一对多的身份索引仍由 states 保存。
use super::{Pg18DomainStore, turn_nodes::lock_checkpoint};
use anyhow::{Context, ensure};
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::postgres::PgTransaction;
use stravia_runtime_contract::principal::PrincipalScope;

pub struct NativeState<'a> {
    pub identity: Option<&'a str>,
    pub fingerprint: &'a str,
    pub payload: &'a Value,
}

pub struct NewCompaction<'a> {
    pub id: &'a str,
    pub generation: Option<&'a str>,
    pub sources: &'a [&'a str],
    pub operation: &'a str,
    pub payload: &'a Value,
    pub pending_until: DateTime<Utc>,
    pub checkpoint: Option<&'a str>,
    pub states: &'a [NativeState<'a>],
}

#[derive(sqlx::FromRow, Debug)]
pub struct Compaction {
    pub payload: Value,
    pub atomic_checkpoint_id: Option<String>,
    pub pending_until: Option<DateTime<Utc>>,
    pub confirmed_at: Option<DateTime<Utc>>,
}

pub enum ConfirmationClaim {
    Unavailable,
    AlreadyConfirmed,
    Busy,
    Claimed(Confirmation),
}

/// 仅限短事务。认领不是持久租约；失败、取消或断连均恢复原 pending 下限。
/// 认领后应立即完成或回滚，不得跨网络或磁盘慢 I/O 持有连接和行锁。
pub struct Confirmation {
    tx: PgTransaction<'static>,
    id: String,
}

impl Confirmation {
    /// collect_after 仅用于首次调度。实际保留下限由 confirmed_at 与全局保留期决定。
    pub async fn complete(mut self, collect_after: DateTime<Utc>) -> sqlx::Result<DateTime<Utc>> {
        let confirmed = sqlx::query_scalar("UPDATE native_compactions SET pending_until=NULL,confirmed_at=clock_timestamp(),gc_candidate_at=$2
            WHERE id=$1 AND confirmed_at IS NULL RETURNING CASE WHEN OLD.confirmed_at IS NULL THEN NEW.confirmed_at END")
            .bind(self.id).bind(collect_after).fetch_one(&mut *self.tx).await?;
        self.tx.commit().await?;
        Ok(confirmed)
    }
    pub async fn fail(self) -> sqlx::Result<()> {
        self.tx.rollback().await
    }
}

impl Pg18DomainStore {
    pub async fn insert_compaction(
        &self,
        scope: &PrincipalScope,
        record: &NewCompaction<'_>,
    ) -> anyhow::Result<()> {
        Self::insert_compaction_for(
            &sqlx::PgPool::from_native(self.pool.primary().clone()),
            &scope.canonical_storage_key(),
            record,
        )
        .await
    }
    pub(crate) async fn insert_compaction_for(
        pool: &sqlx::PgPool,
        principal: &str,
        record: &NewCompaction<'_>,
    ) -> anyhow::Result<()> {
        let mut tx = pool.migration_pool().begin().await?;
        lock_checkpoint(&mut tx, principal, record.checkpoint).await?;
        if let Some(id) = record.generation {
            sqlx::query(
                "SELECT n.id FROM turn_nodes n JOIN content_scopes s ON s.id=n.scope_id
                WHERE n.id=$1 AND s.principal=$2 AND n.kind='response' AND NOT n.deleting FOR KEY SHARE OF n",
            )
            .bind(id)
            .bind(principal)
            .fetch_optional(&mut *tx)
            .await?
            .context("source generation unavailable")?;
        }
        let sources = sqlx::query("SELECT id FROM native_compactions WHERE principal=$1 AND id=ANY($2) ORDER BY id FOR KEY SHARE")
            .bind(principal).bind(record.sources).fetch_all(&mut *tx).await?;
        ensure!(
            sources.len() == record.sources.len(),
            "duplicate or unavailable compaction sources"
        );
        sqlx::query("INSERT INTO native_compactions(id,principal,source_generation_id,operation_id,payload,created_at,pending_until,gc_candidate_at,atomic_checkpoint_id)
            VALUES($1,$2,$3,$4,$5,clock_timestamp(),$6,$6,$7)")
            .bind(record.id).bind(principal).bind(record.generation).bind(record.operation).bind(record.payload)
            .bind(record.pending_until).bind(record.checkpoint).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO native_compaction_sources(record_id,source_id) SELECT $1,unnest($2::text[])")
            .bind(record.id).bind(record.sources).execute(&mut *tx).await?;
        for state in record.states {
            sqlx::query("INSERT INTO native_compaction_states(record_id,principal,native_identity,fingerprint,state_payload) VALUES($1,$2,$3,$4,$5)")
                .bind(record.id).bind(principal).bind(state.identity).bind(state.fingerprint).bind(state.payload).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn compaction(
        &self,
        scope: &PrincipalScope,
        id: &str,
    ) -> sqlx::Result<Option<Compaction>> {
        sqlx::query_as("SELECT payload,atomic_checkpoint_id,pending_until,confirmed_at FROM native_compactions WHERE principal=$1 AND id=$2")
            .bind(scope.canonical_storage_key()).bind(id).fetch_optional(self.pool.primary()).await
    }

    pub async fn match_compactions(
        &self,
        scope: &PrincipalScope,
        fingerprint: &str,
        identity: Option<&str>,
    ) -> sqlx::Result<Vec<(Value, Value)>> {
        Self::match_compactions_for(
            &sqlx::PgPool::from_native(self.pool.primary().clone()),
            &scope.canonical_storage_key(),
            fingerprint,
            identity,
        )
        .await
    }
    pub(crate) async fn match_compactions_for(
        pool: &sqlx::PgPool,
        principal: &str,
        fingerprint: &str,
        identity: Option<&str>,
    ) -> sqlx::Result<Vec<(Value, Value)>> {
        sqlx::query_as("SELECT c.payload,s.state_payload FROM native_compaction_states s JOIN native_compactions c ON c.id=s.record_id
            WHERE s.principal=$1 AND c.principal=$1 AND (s.fingerprint=$2 OR s.native_identity=$3) LIMIT 257")
            .bind(principal).bind(fingerprint).bind(identity).fetch_all(pool).await
    }

    pub async fn claim_confirmation(
        &self,
        scope: &PrincipalScope,
        id: &str,
    ) -> sqlx::Result<ConfirmationClaim> {
        let mut tx = self.pool.primary().begin().await?;
        let principal = scope.canonical_storage_key();
        let claim = sqlx::query_scalar(
            "SELECT id FROM native_compactions WHERE principal=$1 AND id=$2 AND confirmed_at IS NULL
             FOR NO KEY UPDATE SKIP LOCKED",
        )
        .bind(&principal)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(id) = claim {
            return Ok(ConfirmationClaim::Claimed(Confirmation { tx, id }));
        }
        // 新快照区分已提交的确认与仍在进行的竞争；不跨主体探测。
        let confirmed = sqlx::query_scalar::<_, bool>(
            "SELECT confirmed_at IS NOT NULL FROM native_compactions WHERE principal=$1 AND id=$2",
        )
        .bind(principal)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        Ok(match confirmed {
            None => ConfirmationClaim::Unavailable,
            Some(true) => ConfirmationClaim::AlreadyConfirmed,
            Some(false) => ConfirmationClaim::Busy,
        })
    }
}
