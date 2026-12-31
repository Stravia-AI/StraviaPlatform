//! 不可变生成节点。正文已由调用方编码，写入时不再压缩。
use super::{Connection, Pg18DomainStore};
use anyhow::{Context, ensure};
use chrono::{DateTime, Utc};
use std::time::Duration;
use stravia_runtime_contract::principal::PrincipalScope;

pub struct Projection<'a> {
    pub version: i64,
    pub controls: &'a str,
    pub context: &'a str,
}

pub struct Prefix<'a> {
    pub namespace: &'a str,
    pub fingerprint: &'a str,
    pub items: i64,
    pub completed_at: DateTime<Utc>,
    pub projection: Option<Projection<'a>>,
}

pub struct NewTurn<'a> {
    pub id: &'a str,
    pub kind: &'a str,
    pub parent: Option<&'a str>,
    pub payload_version: i64,
    pub payload: &'a [u8],
    pub prefix: Option<Prefix<'a>>,
    pub checkpoint: Option<&'a str>,
    /// 首次可领取时间；全局保留期仍是不可缩短的下限。
    pub collect_after: DateTime<Utc>,
}

#[derive(sqlx::FromRow, Debug)]
pub struct StoredTurn {
    pub node_pk: i64,
    pub kind: String,
    pub parent_pk: Option<i64>,
    pub payload_version: i64,
    pub payload: Vec<u8>,
    pub atomic_checkpoint_id: Option<String>,
}

// JOIN 按执行计划锁定匹配租约和检查点，再检查当前时间（取锁可能等待）。
pub(super) async fn lock_checkpoint(
    conn: &mut Connection,
    principal: &str,
    checkpoint: Option<&str>,
) -> anyhow::Result<()> {
    if let Some(id) = checkpoint {
        let valid: Option<bool> = sqlx::query_scalar(
            "WITH locked AS MATERIALIZED (
                SELECT l.expires_at FROM vendor_atomic_leases l
                JOIN vendor_atomic_checkpoints c USING (principal,admission_id,lease_id)
                WHERE c.principal=$1 AND c.checkpoint_id=$2 FOR UPDATE OF l FOR KEY SHARE OF c
            ) SELECT expires_at > clock_timestamp() FROM locked",
        )
        .bind(principal)
        .bind(id)
        .fetch_optional(conn)
        .await?;
        ensure!(valid == Some(true), "atomic checkpoint unavailable");
    }
    Ok(())
}

// 与 v1 resolve_scope 一样，冲突后重新锁定读取：获胜者创建的空 scope 可能刚被清理。
pub(super) async fn resolve_scope(conn: &mut Connection, principal: &str) -> sqlx::Result<i64> {
    for _ in 0..4 {
        if let Some(id) =
            sqlx::query_scalar("SELECT id FROM content_scopes WHERE principal=$1 FOR KEY SHARE")
                .bind(principal)
                .fetch_optional(&mut *conn)
                .await?
        {
            return Ok(id);
        }
        if let Some(id) = sqlx::query_scalar("INSERT INTO content_scopes(principal) VALUES($1) ON CONFLICT(principal) DO NOTHING RETURNING id")
            .bind(principal).fetch_optional(&mut *conn).await? {
            return Ok(id);
        }
    }
    Err(sqlx::Error::RowNotFound)
}

impl Pg18DomainStore {
    /// 返回内部键和是否首次写入。只有完全相同的不可变记录才能重放。
    pub async fn append_turn(
        &self,
        scope: &PrincipalScope,
        turn: &NewTurn<'_>,
    ) -> anyhow::Result<(i64, bool)> {
        let principal = scope.canonical_storage_key();
        let mut tx = self.pool.primary().begin().await?;
        lock_checkpoint(&mut tx, &principal, turn.checkpoint).await?;
        let scope_id = resolve_scope(&mut tx, &principal)
            .await
            .context("content scope could not be resolved")?;
        // 允许分支并行。父行键共享锁与删除方的 FOR UPDATE 互斥，但不阻塞保留期更新。
        let parent_pk = if let Some(parent) = turn.parent {
            Some(sqlx::query_scalar::<_,i64>(
                "WITH RECURSIVE seed AS (
                    SELECT node_pk,parent_pk FROM turn_nodes WHERE id=$1 AND scope_id=$2 AND kind=$3 AND NOT deleting FOR KEY SHARE
                ), ancestors AS (
                    SELECT * FROM seed UNION
                    SELECT n.node_pk,n.parent_pk FROM ancestors a JOIN turn_nodes n ON n.node_pk=a.parent_pk
                    WHERE n.scope_id=$2 AND n.kind=$3 AND NOT n.deleting
                ) SELECT node_pk FROM seed WHERE EXISTS (SELECT FROM ancestors WHERE parent_pk IS NULL)")
                .bind(parent).bind(scope_id).bind(turn.kind).fetch_optional(&mut *tx).await?.context("turn parent unavailable")?)
        } else {
            None
        };
        let prefix = turn.prefix.as_ref();
        let projection = prefix.and_then(|p| p.projection.as_ref());
        let result = sqlx::query_as::<_,(i64,bool)>(
            "INSERT INTO turn_nodes AS n (id,scope_id,kind,parent_pk,payload_version,payload,created_at,
                prefix_namespace,prefix_fingerprint,prefix_item_count,prefix_completed_at,
                prefix_projection_version,prefix_controls_fingerprint,prefix_context_fingerprint,
                atomic_checkpoint_principal,atomic_checkpoint_id,gc_candidate_at)
             VALUES ($1,$2,$3,$4,$5,$6,clock_timestamp(),$7,stravia_prefix_bytes($8),$9,$10,$11,stravia_prefix_bytes($12),stravia_prefix_bytes($13),$14,$15,$16)
             ON CONFLICT(id) DO UPDATE SET gc_candidate_at=CASE WHEN n.gc_candidate_at IS NOT NULL
                THEN greatest(n.gc_candidate_at,excluded.gc_candidate_at) END
             WHERE NOT n.deleting AND (n.scope_id,n.kind,n.parent_pk,n.payload_version,n.payload,n.prefix_namespace,
                n.prefix_fingerprint,n.prefix_item_count,n.prefix_completed_at,n.prefix_projection_version,
                n.prefix_controls_fingerprint,n.prefix_context_fingerprint,n.atomic_checkpoint_id)
             IS NOT DISTINCT FROM (excluded.scope_id,excluded.kind,excluded.parent_pk,excluded.payload_version,
                excluded.payload,excluded.prefix_namespace,excluded.prefix_fingerprint,excluded.prefix_item_count,
                excluded.prefix_completed_at,excluded.prefix_projection_version,excluded.prefix_controls_fingerprint,
                excluded.prefix_context_fingerprint,excluded.atomic_checkpoint_id)
             RETURNING NEW.node_pk, OLD.node_pk IS NULL")
            .bind(turn.id).bind(scope_id).bind(turn.kind).bind(parent_pk).bind(turn.payload_version).bind(turn.payload)
            .bind(prefix.map(|p|p.namespace)).bind(prefix.map(|p|p.fingerprint)).bind(prefix.map(|p|p.items))
            .bind(prefix.map(|p|p.completed_at)).bind(projection.map(|p|p.version)).bind(projection.map(|p|p.controls))
            .bind(projection.map(|p|p.context)).bind(turn.checkpoint.map(|_|principal.as_str())).bind(turn.checkpoint)
            .bind(turn.collect_after).fetch_optional(&mut *tx).await?.context("turn id conflict")?;
        tx.commit().await?;
        Ok(result)
    }

    pub async fn turn(&self, scope: &PrincipalScope, id: &str) -> sqlx::Result<Option<StoredTurn>> {
        sqlx::query_as(
            "SELECT n.node_pk,n.kind,n.parent_pk,n.payload_version,n.payload,n.atomic_checkpoint_id
            FROM turn_nodes n JOIN content_scopes s ON n.scope_id=s.id
            WHERE s.principal=$1 AND n.id=$2 AND NOT n.deleting",
        )
        .bind(scope.canonical_storage_key())
        .bind(id)
        .fetch_optional(self.pool.primary())
        .await
    }

    /// 指纹仅是候选证据，不是唯一键；保持相同长度下最新完成者优先。
    pub async fn prefix_turns(
        &self,
        scope: &PrincipalScope,
        kind: &str,
        namespace: &str,
        fingerprint: &str,
        items: i64,
    ) -> sqlx::Result<Vec<String>> {
        sqlx::query_scalar("SELECT n.id FROM turn_nodes n JOIN content_scopes s ON n.scope_id=s.id
            WHERE s.principal=$1 AND n.kind=$2 AND n.prefix_namespace=$3 AND n.prefix_fingerprint=stravia_prefix_bytes($4)
            AND n.prefix_item_count=$5 AND NOT n.deleting ORDER BY n.prefix_completed_at DESC,n.id DESC")
            .bind(scope.canonical_storage_key()).bind(kind).bind(namespace).bind(fingerprint).bind(items).fetch_all(self.pool.primary()).await
    }

    /// 设置最早复查时间，不能绕过全局保留期。GC 只清除已到期且仍被引用的标记，
    /// 释放引用时仅补空标记，因此未来的复查时间不会被提前。
    pub async fn retain_turn_until(
        &self,
        scope: &PrincipalScope,
        id: &str,
        until: DateTime<Utc>,
    ) -> sqlx::Result<bool> {
        Ok(sqlx::query(
            "UPDATE turn_nodes n SET gc_candidate_at=$3 FROM content_scopes s
            WHERE n.scope_id=s.id AND s.principal=$1 AND n.id=$2 AND NOT n.deleting",
        )
        .bind(scope.canonical_storage_key())
        .bind(id)
        .bind(until)
        .execute(self.pool.primary())
        .await?
        .rows_affected()
            == 1)
    }

    /// 将已到期的叶节点从读取和续接中撤下。先锁再复查，防止等待期间出现新分支。
    pub async fn retire_turn(
        &self,
        scope: &PrincipalScope,
        id: &str,
        retention: Duration,
    ) -> anyhow::Result<bool> {
        let mut tx = self.pool.primary().begin().await?;
        let Some(pk) = sqlx::query_scalar::<_, i64>(
            "SELECT n.node_pk FROM turn_nodes n JOIN content_scopes s ON n.scope_id=s.id
             WHERE s.principal=$1 AND n.id=$2 AND NOT n.deleting AND n.gc_candidate_at<=clock_timestamp()
             AND n.created_at + $3::bigint * interval '1 millisecond' <= clock_timestamp()
             FOR UPDATE OF n",
        )
        .bind(scope.canonical_storage_key())
        .bind(id)
        .bind(i64::try_from(retention.as_millis())?)
        .fetch_optional(&mut *tx)
        .await? else {
            return Ok(false);
        };
        let changed = sqlx::query_scalar::<_, bool>(
            "UPDATE turn_nodes n SET deleting=true WHERE n.node_pk=$1
             AND NOT EXISTS (SELECT FROM turn_nodes child WHERE child.parent_pk=n.node_pk)
             AND NOT EXISTS (SELECT FROM native_compactions c WHERE c.source_generation_id=n.id)
             RETURNING NOT OLD.deleting AND NEW.deleting",
        )
        .bind(pk)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(changed.unwrap_or(false))
    }

    /// 仅当当前检查点等于 expected 且实际改变时返回 true。
    pub async fn cas_turn_checkpoint(
        &self,
        scope: &PrincipalScope,
        id: &str,
        expected: Option<&str>,
        next: Option<&str>,
    ) -> anyhow::Result<bool> {
        if expected == next {
            return Ok(false);
        }
        let principal = scope.canonical_storage_key();
        let mut tx = self.pool.primary().begin().await?;
        lock_checkpoint(&mut tx, &principal, next).await?;
        let changed = sqlx::query_scalar::<_,bool>("UPDATE turn_nodes n SET atomic_checkpoint_principal=CASE WHEN $4::text IS NOT NULL THEN $1 END,
            atomic_checkpoint_id=$4 FROM content_scopes s WHERE n.scope_id=s.id AND s.principal=$1 AND n.id=$2
            AND NOT n.deleting AND n.atomic_checkpoint_id IS NOT DISTINCT FROM $3
            RETURNING OLD.atomic_checkpoint_id IS DISTINCT FROM NEW.atomic_checkpoint_id")
            .bind(principal).bind(id).bind(expected).bind(next).fetch_optional(&mut *tx).await?;
        tx.commit().await?;
        Ok(changed.unwrap_or(false))
    }
}
