//! 不可变准入。发布和分批回收共享 epoch 行，全清独占；EE 的键共享锁仍由 stravia-db 取得。
use super::{
    Connection, Pg18DomainStore,
    plugins::{PluginError, required},
};
use crate::storage::traits::{AdmissionParentMissing, PromptAdmission, PromptAdmissionStore};
use anyhow::ensure;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::{Row, postgres::PgRow};

fn time(ms: i64) -> Result<DateTime<Utc>, PluginError> {
    DateTime::from_timestamp_millis(ms)
        .filter(|t| t.timestamp() >= -210866803200)
        .ok_or(PluginError::Invalid)
}
fn decode(r: PgRow) -> anyhow::Result<PromptAdmission> {
    Ok(PromptAdmission {
        id: r.try_get("id")?,
        principal: r.try_get("principal")?,
        parent_id: r.try_get("parent_id")?,
        atomic_lineage_created: r.try_get("atomic_lineage_created")?,
        ordinal: r.try_get("ordinal")?,
        user_turn_index: r.try_get("user_turn_index")?,
        dialogue_prompt_index: r.try_get("dialogue_prompt_index")?,
        context_window_id: r
            .try_get::<Option<String>, _>("context_window_id")?
            .map(|s| s.parse())
            .transpose()?,
        context_window_index: r
            .try_get::<Option<i64>, _>("context_window_index")?
            .map(u64::try_from)
            .transpose()?,
        created_at_ms: r
            .try_get::<DateTime<Utc>, _>("created_at")?
            .timestamp_millis(),
        conversation_id: r.try_get("conversation_id")?,
        conversation_created_at_ms: r
            .try_get::<DateTime<Utc>, _>("conversation_created_at")?
            .timestamp_millis(),
        user_prompt_id: r.try_get("user_prompt_id")?,
        user_prompt_created_at_ms: r
            .try_get::<Option<DateTime<Utc>>, _>("user_prompt_created_at")?
            .map(|t| t.timestamp_millis()),
        logical_turn_id: r.try_get("logical_turn_id")?,
        logical_turn_created_at_ms: r
            .try_get::<DateTime<Utc>, _>("logical_turn_created_at")?
            .timestamp_millis(),
        history_count: r.try_get("history_count")?,
        prefix_digest: r.try_get("prefix_digest")?,
        controls_digest: r.try_get("controls_digest")?,
    })
}

pub(super) async fn publish(
    conn: &mut Connection,
    a: &PromptAdmission,
    epoch: i64,
    create_lineage: bool,
) -> anyhow::Result<bool> {
    required(&[
        &a.principal,
        &a.id,
        &a.conversation_id,
        &a.logical_turn_id,
        &a.controls_digest,
        &a.prefix_digest,
    ])?;
    for id in a.parent_id.iter().chain(&a.user_prompt_id) {
        required(&[id])?;
    }
    let idx = crate::storage::validate_admission(a).map_err(|_| PluginError::Invalid)?;
    ensure!(
        a.history_count >= 0
            && a.user_turn_index.is_none_or(|n| n >= 0)
            && a.dialogue_prompt_index.is_none_or(|n| n >= 0)
            && a.parent_id.as_ref() != Some(&a.id),
        PluginError::Invalid
    );
    let current: i64 =
        sqlx::query_scalar("SELECT epoch FROM prompt_admission_epoch WHERE id=1 FOR SHARE")
            .fetch_one(&mut *conn)
            .await?;
    ensure!(epoch == current, PluginError::Stale);
    if let Some(parent) = &a.parent_id {
        let p = decode(
            sqlx::query(
                "SELECT * FROM prompt_admissions WHERE principal=$1 AND id=$2 FOR KEY SHARE",
            )
            .bind(&a.principal)
            .bind(parent)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(AdmissionParentMissing)?,
        )?;
        ensure!(
            p.conversation_id == a.conversation_id
                && p.conversation_created_at_ms == a.conversation_created_at_ms
                && p.user_turn_index
                    .zip(a.user_turn_index)
                    .is_none_or(|(x, y)| x <= y)
                && p.dialogue_prompt_index
                    .zip(a.dialogue_prompt_index)
                    .is_none_or(|(x, y)| x <= y)
                && (p.ordinal < a.ordinal
                    || (p.ordinal == a.ordinal
                        && p.logical_turn_id == a.logical_turn_id
                        && p.logical_turn_created_at_ms == a.logical_turn_created_at_ms)),
            PluginError::Invalid
        );
    }
    let inserted = sqlx::query(
        "INSERT INTO \
         prompt_admissions(id,principal,parent_id,ordinal,history_count,prefix_digest,\
         controls_digest,created_at,conversation_id,conversation_created_at,user_prompt_id,\
         user_prompt_created_at,user_turn_index,dialogue_prompt_index,atomic_lineage_created,\
         context_window_id,context_window_index,logical_turn_id,logical_turn_created_at)
        VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19) ON CONFLICT(id) \
         DO NOTHING",
    )
    .bind(&a.id)
    .bind(&a.principal)
    .bind(&a.parent_id)
    .bind(a.ordinal)
    .bind(a.history_count)
    .bind(&a.prefix_digest)
    .bind(&a.controls_digest)
    .bind(time(a.created_at_ms)?)
    .bind(&a.conversation_id)
    .bind(time(a.conversation_created_at_ms)?)
    .bind(&a.user_prompt_id)
    .bind(a.user_prompt_created_at_ms.map(time).transpose()?)
    .bind(a.user_turn_index)
    .bind(a.dialogue_prompt_index)
    .bind(a.atomic_lineage_created)
    .bind(a.context_window_id.map(|id| id.to_string()))
    .bind(idx)
    .bind(&a.logical_turn_id)
    .bind(time(a.logical_turn_created_at_ms)?)
    .execute(&mut *conn)
    .await?
    .rows_affected()
        == 1;
    if !inserted {
        // 普通插入遵循 PromptAdmissionStore 的唯一冲突契约；只有插件准入允许重入。
        ensure!(create_lineage, PluginError::Conflict);
        let mut old = sqlx::query(
            "SELECT * FROM prompt_admissions WHERE principal=$1 AND id=$2 FOR NO KEY UPDATE",
        )
        .bind(&a.principal)
        .bind(&a.id)
        .fetch_optional(&mut *conn)
        .await?
        .map(decode)
        .transpose()?
        .ok_or(PluginError::Conflict)?;
        // 仅允许同事务补建血统时提升标志；对话、位置和历史摘要始终不可变。
        if !old.atomic_lineage_created && a.atomic_lineage_created {
            old.atomic_lineage_created = true;
            ensure!(&old == a, PluginError::Conflict);
            sqlx::query(
                "UPDATE prompt_admissions SET atomic_lineage_created=true WHERE principal=$1 AND \
                 id=$2 AND NOT atomic_lineage_created RETURNING OLD.atomic_lineage_created, \
                 NEW.atomic_lineage_created",
            )
            .bind(&a.principal)
            .bind(&a.id)
            .fetch_one(conn)
            .await?;
            return Ok(true);
        }
        ensure!(&old == a, PluginError::Conflict);
    }
    Ok(inserted)
}

async fn exclusive(conn: &mut Connection) -> sqlx::Result<()> {
    sqlx::query("SELECT epoch FROM prompt_admission_epoch WHERE id=1 FOR NO KEY UPDATE")
        .fetch_one(conn)
        .await?;
    Ok(())
}
impl Pg18DomainStore {
    pub async fn delete_admission(&self, principal: &str, id: &str) -> Result<bool, PluginError> {
        required(&[principal, id])?;
        let mut tx = self.pool.primary().begin().await?;
        exclusive(&mut tx).await?;
        let removed = sqlx::query("DELETE FROM prompt_admissions WHERE principal=$1 AND id=$2")
            .bind(principal)
            .bind(id)
            .execute(&mut *tx)
            .await?
            .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(removed)
    }
}
#[async_trait]
impl PromptAdmissionStore for Pg18DomainStore {
    fn shares_sql_database(&self) -> bool {
        true
    }
    async fn history_epoch(&self) -> anyhow::Result<i64> {
        Ok(
            sqlx::query_scalar("SELECT epoch FROM prompt_admission_epoch WHERE id=1")
                .fetch_one(self.pool.primary())
                .await?,
        )
    }
    async fn insert_at_epoch(
        &self,
        a: &PromptAdmission,
        expected_epoch: i64,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.primary().begin().await?;
        publish(&mut tx, a, expected_epoch, false).await?;
        Ok(tx.commit().await?)
    }
    async fn get(&self, principal: &str, id: &str) -> anyhow::Result<Option<PromptAdmission>> {
        required(&[principal, id])?;
        sqlx::query("SELECT * FROM prompt_admissions WHERE principal=$1 AND id=$2")
            .bind(principal)
            .bind(id)
            .fetch_optional(self.pool.primary())
            .await?
            .map(decode)
            .transpose()
    }
    async fn find_prefixes(
        &self,
        principal: &str,
        controls: &str,
        prefixes: &[(i64, String)],
    ) -> anyhow::Result<Vec<PromptAdmission>> {
        required(&[principal, controls])?;
        for (n, s) in prefixes {
            ensure!(*n >= 0, PluginError::Invalid);
            required(&[s])?;
        }
        let (counts, digests): (Vec<_>, Vec<_>) =
            prefixes.iter().map(|(n, d)| (*n, d.as_str())).unzip();
        sqlx::query(
            "SELECT * FROM prompt_admissions WHERE principal=$1 AND controls_digest=$2 AND \
             (history_count,prefix_digest) IN (SELECT * FROM unnest($3::bigint[],$4::text[])) \
             ORDER BY id",
        )
        .bind(principal)
        .bind(controls)
        .bind(counts)
        .bind(digests)
        .fetch_all(self.pool.primary())
        .await?
        .into_iter()
        .map(decode)
        .collect()
    }
    async fn prune_before(&self, cutoff_ms: i64) -> anyhow::Result<u64> {
        let cutoff = time(cutoff_ms)?;
        let mut total = 0;
        loop {
            let mut tx = self.pool.primary().begin().await?;
            // 与全清、整主体删除互斥，但不阻塞发布。正在接入子节点或被 EE 固定的行留待下次。
            sqlx::query("SELECT epoch FROM prompt_admission_epoch WHERE id=1 FOR SHARE")
                .fetch_one(&mut *tx)
                .await?;
            let victims: Vec<String> = sqlx::query_scalar(
                "SELECT a.id FROM prompt_admissions a WHERE a.created_at<$1 AND \
                 NOT EXISTS(SELECT FROM prompt_admissions c WHERE c.parent_id=a.id) \
                 ORDER BY a.created_at,a.id LIMIT 256 FOR UPDATE OF a SKIP LOCKED",
            )
            .bind(cutoff)
            .fetch_all(&mut *tx)
            .await?;
            if victims.is_empty() {
                tx.commit().await?;
                return Ok(total);
            }
            // 候选快照与取得行锁之间可能已有子节点提交。用新语句快照复核，避免 FK 拒绝整批。
            let count = sqlx::query(
                "DELETE FROM prompt_admissions a WHERE a.id=ANY($1) AND \
                 NOT EXISTS(SELECT FROM prompt_admissions c WHERE c.parent_id=a.id)",
            )
            .bind(&victims)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            tx.commit().await?;
            total += count;
        }
    }
    async fn purge_principal(&self, principal: &str) -> anyhow::Result<u64> {
        required(&[principal])?;
        let mut tx = self.pool.primary().begin().await?;
        exclusive(&mut tx).await?;
        let n = sqlx::query("DELETE FROM prompt_admissions WHERE principal=$1")
            .bind(principal)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        tx.commit().await?;
        Ok(n)
    }
    async fn clear(&self) -> anyhow::Result<u64> {
        let mut tx = self.pool.primary().begin().await?;
        sqlx::query(
            "UPDATE prompt_admission_epoch SET epoch=epoch+1 WHERE id=1 AND \
             epoch<9223372036854775807 RETURNING OLD.epoch,NEW.epoch",
        )
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(PluginError::Limit)?;
        let n = sqlx::query("DELETE FROM prompt_admissions")
            .execute(&mut *tx)
            .await?
            .rows_affected();
        sqlx::query("DELETE FROM vendor_atomic_leases")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(n)
    }
}
