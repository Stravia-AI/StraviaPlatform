//! 每表一批，按依赖关系释放边。领取和复查分两条语句，READ COMMITTED 下
//! 第二条语句能看见刚提交的引用；持有行锁后新的 FK 引用不能越过删除。
use super::{Connection, Pg18DomainStore};
use anyhow::Context;
use chrono::{DateTime, Utc};
use sqlx::{AssertSqlSafe, Connection as _};
use std::time::Duration;
use stravia_credential_protection::store::RENEWAL_GRANULARITY;

#[derive(Default, Debug)]
pub struct GcStats {
    pub claimed: usize,
    pub deleted: usize,
    pub referenced: usize,
    pub deferred: usize,
    pub blocked: usize,
    /// 数据库不负责删除对象存储中的字节。仅返回已成功删除元数据的对象。
    pub external_keys: Vec<String>,
}

impl GcStats {
    /// 排空循环仅在取得进展时继续；全批受阻时等待下一轮维护调度。
    pub fn made_progress(&self) -> bool {
        self.deleted + self.referenced + self.deferred > 0
    }
}

// 仅复查本批释放的 scope。锁定和判空必须分语句，以观察刚提交的新引用。
async fn prune_scopes(conn: &mut Connection, scopes: &[i64]) -> sqlx::Result<()> {
    if scopes.is_empty() {
        return Ok(());
    }
    let locked: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM content_scopes WHERE id=ANY($1) ORDER BY id FOR UPDATE SKIP LOCKED",
    )
    .bind(scopes)
    .fetch_all(&mut *conn)
    .await?;
    sqlx::query(
        "DELETE FROM content_scopes s WHERE s.id=ANY($1)
         AND NOT EXISTS (SELECT FROM turn_nodes WHERE scope_id=s.id)
         AND NOT EXISTS (SELECT FROM contents WHERE scope_id=s.id)",
    )
    .bind(&locked)
    .execute(conn)
    .await?;
    Ok(())
}

// 全部 SQL 片段均为静态 schema 常量；候选键和保留时间只通过绑定参数传入。
struct Entity {
    table: &'static str,
    key: &'static str,
    id_type: &'static str,
    referenced: &'static str,
    deadline: &'static str,
    releases: &'static [(&'static str, &'static str, &'static str)],
}

const TURN_NODE: Entity = Entity {
    table: "turn_nodes",
    key: "node_pk",
    id_type: "bigint",
    referenced: "EXISTS(SELECT FROM turn_nodes WHERE parent_pk=e.node_pk)
                 OR EXISTS(SELECT FROM native_compactions WHERE source_generation_id=e.id)",
    deadline: "CASE WHEN e.deleting THEN e.gc_candidate_at ELSE e.created_at + $2::bigint * interval '1 millisecond' END",
    releases: &[
        (
            "turn_nodes",
            "node_pk",
            "SELECT parent_pk FROM turn_nodes WHERE node_pk=$1::text::bigint",
        ),
        (
            "native_compactions",
            "id",
            "SELECT record_id FROM turn_node_compactions WHERE node_pk=$1::text::bigint",
        ),
        (
            "history_markers",
            "reference",
            "SELECT reference FROM turn_node_markers WHERE node_pk=$1::text::bigint",
        ),
        (
            "reversible_redaction_mappings",
            "reference",
            "SELECT reference FROM turn_node_redaction_mappings WHERE node_pk=$1::text::bigint",
        ),
        (
            "contents",
            "id",
            "SELECT content_id FROM turn_node_contents WHERE node_pk=$1::text::bigint",
        ),
    ],
};
const COMPACTION: Entity = Entity {
    table: "native_compactions",
    key: "id",
    id_type: "text",
    referenced: "EXISTS(SELECT FROM turn_node_compactions WHERE record_id=e.id)
                 OR EXISTS(SELECT FROM native_compaction_sources WHERE source_id=e.id)",
    deadline: "coalesce(e.pending_until,e.confirmed_at + $2::bigint * interval '1 millisecond')",
    releases: &[
        (
            "turn_nodes",
            "id",
            "SELECT source_generation_id FROM native_compactions WHERE id=$1",
        ),
        (
            "native_compactions",
            "id",
            "SELECT source_id FROM native_compaction_sources WHERE record_id=$1",
        ),
    ],
};
const ENTITIES: &[Entity] = &[TURN_NODE, COMPACTION,
    Entity {
        table:"history_markers",key:"reference",id_type:"text",
        referenced:"EXISTS(SELECT FROM turn_node_markers WHERE reference=e.reference)
                 OR EXISTS(SELECT FROM public_tool_executions WHERE marker_reference=e.reference)",
        deadline:"CASE WHEN e.pending_until IS NOT NULL OR e.published_at IS NOT NULL THEN
            greatest(coalesce(e.pending_until,e.published_at + $2::bigint * interval '1 millisecond'),
            CASE WHEN e.execution_state IN ('pending','running') THEN greatest(e.lease_expires_at,e.execution_deadline) END) END",
        releases:&[("contents","id","SELECT content_id FROM history_marker_contents WHERE reference=$1")],
    },
    Entity {
        table:"reversible_redaction_mappings",key:"reference",id_type:"text",
        referenced:"EXISTS(SELECT FROM turn_node_redaction_mappings WHERE reference=e.reference)",
        deadline:"CASE WHEN e.published_at IS NULL THEN e.pending_until ELSE e.last_detected_at + $2::bigint * interval '1 millisecond' END",
        releases:&[],
    },
    Entity {
        table:"contents",key:"id",id_type:"bigint",
        referenced:"EXISTS(SELECT FROM turn_node_contents WHERE content_id=e.id)
                 OR EXISTS(SELECT FROM history_marker_contents WHERE content_id=e.id)
                 OR EXISTS(SELECT FROM vendor_atomic_journal_nodes WHERE content_id=e.id)
                 OR EXISTS(SELECT FROM observation_event_contents WHERE content_id=e.id)",
        deadline:"e.gc_candidate_at",releases:&[],
    },
];

impl Entity {
    async fn collect(
        &self,
        conn: &mut Connection,
        id: &str,
        now: DateTime<Utc>,
        retention_ms: i64,
        stats: &mut GcStats,
    ) -> sqlx::Result<Option<i64>> {
        let filter = format!("{}=$1::text::{}", self.key, self.id_type);
        let check = format!(
            "SELECT ({}),({}) FROM {} e WHERE {filter}",
            self.referenced, self.deadline, self.table
        );
        let mut query =
            sqlx::query_as::<_, (bool, Option<DateTime<Utc>>)>(AssertSqlSafe(check.as_str()))
                .bind(id);
        if self.table != "contents" {
            query = query.bind(retention_ms);
        }
        let (referenced, deadline) = query.fetch_one(&mut *conn).await?;
        if referenced || deadline.is_none_or(|at| at > now) {
            let update = format!(
                "UPDATE {} SET gc_candidate_at=$2 WHERE {filter}",
                self.table
            );
            sqlx::query(AssertSqlSafe(update.as_str()))
                .bind(id)
                .bind(if referenced { None } else { deadline })
                .execute(&mut *conn)
                .await?;
            if referenced {
                stats.referenced += 1;
            } else {
                stats.deferred += 1;
            }
            return Ok(None);
        }

        // 仅在同一保存点内补标即将释放的引用。与别批次相遇时不等待,
        // 不能跳过补标直接删边，否则另一个事务可能已按旧引用清空标记。
        for &(table, key, targets) in self.releases {
            let mark=format!("WITH locked AS MATERIALIZED (
                SELECT {key} FROM {table} WHERE {key} IN ({targets}) ORDER BY {key} FOR NO KEY UPDATE NOWAIT
            ) UPDATE {table} SET gc_candidate_at=coalesce(gc_candidate_at,$2)
              WHERE {key} IN (SELECT {key} FROM locked)");
            sqlx::query(AssertSqlSafe(mark.as_str()))
                .bind(id)
                .bind(now)
                .execute(&mut *conn)
                .await?;
        }
        let external = if self.table == "contents" {
            "external_key"
        } else {
            "NULL::text"
        };
        let scope = match self.table {
            "turn_nodes" | "contents" => "scope_id",
            _ => "NULL::bigint",
        };
        let delete = format!(
            "DELETE FROM {} WHERE {filter} RETURNING {external},{scope}",
            self.table
        );
        let (key, scope): (Option<String>, Option<i64>) =
            sqlx::query_as(AssertSqlSafe(delete.as_str()))
                .bind(id)
                .fetch_one(conn)
                .await?;
        if let Some(key) = key {
            stats.external_keys.push(key);
        }
        stats.deleted += 1;
        Ok(scope)
    }
}

impl Pg18DomainStore {
    /// 每类至多领取 limit 条。跨表反向引用（生成节点与原生压缩）由后续批次收敛。
    pub async fn collect_domain3(
        &self,
        limit: u32,
        retention: Duration,
    ) -> anyhow::Result<GcStats> {
        Self::collect(
            &sqlx::PgPool::from_native(self.pool.primary().clone()),
            limit,
            retention,
            ENTITIES,
            None,
        )
        .await
    }
    pub(crate) async fn collect_compactions(
        pool: &sqlx::PgPool,
        now: i64,
        retention: Duration,
    ) -> anyhow::Result<u64> {
        Self::collect_history(pool, now, retention, &COMPACTION).await
    }
    pub(crate) async fn collect_turns(
        pool: &sqlx::PgPool,
        now: i64,
        retention: Duration,
    ) -> anyhow::Result<u64> {
        Self::collect_history(pool, now, retention, &TURN_NODE).await
    }

    async fn collect_history(
        pool: &sqlx::PgPool,
        now: i64,
        retention: Duration,
        entity: &Entity,
    ) -> anyhow::Result<u64> {
        const BATCH: u32 = 256;
        let now =
            DateTime::from_timestamp_millis(now).context("invalid history sweep timestamp")?;
        let mut deleted = 0;
        loop {
            let stats = Self::collect(
                pool,
                BATCH,
                retention,
                std::slice::from_ref(entity),
                Some(now),
            )
            .await?;
            deleted += stats.deleted as u64;
            // 整批都仍被引用也会清空候选，不能让后面的到期行留到下次维护。
            if stats.claimed < BATCH as usize {
                return Ok(deleted);
            }
        }
    }

    async fn collect(
        pool: &sqlx::PgPool,
        limit: u32,
        retention: Duration,
        entities: &[Entity],
        history_now: Option<DateTime<Utc>>,
    ) -> anyhow::Result<GcStats> {
        let mut stats = GcStats::default();
        for entity in entities {
            // 与凭据保护的 expiry_cutoff 共用检出续期节流宽限窗。
            let floor = if entity.table == "reversible_redaction_mappings" {
                retention.saturating_add(RENEWAL_GRANULARITY)
            } else {
                retention
            };
            let retention_ms = i64::try_from(floor.as_millis())?;
            let mut tx = pool.migration_pool().begin().await?;
            // 让延迟外键也在 DELETE 的保存点内报错，而不是等外层提交。
            sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
                .execute(&mut *tx)
                .await?;
            let mut scopes = Vec::new();
            // 历史维护按本轮保留期筛选，不能把尚未到期的行推迟到旧保留期末，否则缩短保留期会漏删。
            let (now, due) = match history_now {
                Some(now) => (
                    now,
                    format!("gc_candidate_at <= $3 AND ({}) <= $3", entity.deadline),
                ),
                None => (
                    sqlx::query_scalar("SELECT clock_timestamp()")
                        .fetch_one(&mut *tx)
                        .await?,
                    "gc_candidate_at <= $2".to_owned(),
                ),
            };
            let claim = format!(
                "SELECT {key}::text FROM {table} e WHERE {due}
                ORDER BY gc_candidate_at, e.{key}
                LIMIT $1 FOR UPDATE SKIP LOCKED",
                key = entity.key,
                table = entity.table
            );
            let mut query =
                sqlx::query_scalar(AssertSqlSafe(claim.as_str())).bind(i64::from(limit));
            if history_now.is_some() {
                query = query.bind(retention_ms);
            }
            let ids: Vec<String> = query.bind(now).fetch_all(&mut *tx).await?;
            stats.claimed += ids.len();
            for id in ids {
                let mut row = tx.begin().await?;
                match entity
                    .collect(&mut row, &id, now, retention_ms, &mut stats)
                    .await
                {
                    Ok(scope) => {
                        row.commit().await?;
                        scopes.extend(scope);
                    }
                    Err(sqlx::Error::Database(error))
                        if matches!(error.code().as_deref(), Some("23001" | "23503" | "55P03")) =>
                    {
                        row.rollback().await?;
                        // 锁争用短退避，外键钉住时降低重试频率，避免排空循环空转。
                        let seconds = if error.code().as_deref() == Some("55P03") {
                            5
                        } else {
                            60
                        };
                        let defer = format!(
                            "UPDATE {} SET gc_candidate_at=$3::timestamptz+$2::integer*interval '1 second' WHERE {}=$1::text::{}",
                            entity.table, entity.key, entity.id_type
                        );
                        sqlx::query(AssertSqlSafe(defer.as_str()))
                            .bind(id)
                            .bind(seconds)
                            .bind(now)
                            .execute(&mut *tx)
                            .await?;
                        stats.blocked += 1;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            prune_scopes(&mut tx, &scopes).await?;
            tx.commit().await?;
        }
        Ok(stats)
    }
}
