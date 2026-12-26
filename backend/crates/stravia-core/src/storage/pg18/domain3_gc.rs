//! 每表一批，按依赖关系释放边。领取和复查分两条语句，READ COMMITTED 下
//! 第二条语句能看见刚提交的引用；持有行锁后新的 FK 引用不能越过删除。
use super::{Connection, Pg18DomainStore};
use chrono::{DateTime, Utc};
use sqlx::{AssertSqlSafe, Connection as _};
use std::time::Duration;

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

// 全部 SQL 片段均为静态 schema 常量；候选键和保留时间只通过绑定参数传入。
struct Entity {
    table: &'static str,
    key: &'static str,
    id_type: &'static str,
    referenced: &'static str,
    deadline: &'static str,
    releases: &'static [(&'static str, &'static str, &'static str)],
}

const ENTITIES: &[Entity] = &[
    Entity {
        table:"turn_nodes",key:"node_pk",id_type:"bigint",
        referenced:"EXISTS(SELECT FROM turn_nodes WHERE parent_pk=e.node_pk)
                 OR EXISTS(SELECT FROM native_compactions WHERE source_generation_id=e.id)",
        deadline:"e.created_at + $2::bigint * interval '1 millisecond'",
        releases:&[
            ("turn_nodes","node_pk","SELECT parent_pk FROM turn_nodes WHERE node_pk=$1::text::bigint"),
            ("native_compactions","id","SELECT record_id FROM turn_node_compactions WHERE node_pk=$1::text::bigint"),
            ("history_markers","reference","SELECT reference FROM turn_node_markers WHERE node_pk=$1::text::bigint"),
            ("reversible_redaction_mappings","reference","SELECT reference FROM turn_node_redaction_mappings WHERE node_pk=$1::text::bigint"),
            ("contents","id","SELECT content_id FROM turn_node_contents WHERE node_pk=$1::text::bigint"),
        ],
    },
    Entity {
        table:"native_compactions",key:"id",id_type:"text",
        referenced:"EXISTS(SELECT FROM turn_node_compactions WHERE record_id=e.id)
                 OR EXISTS(SELECT FROM native_compaction_sources WHERE source_id=e.id)",
        deadline:"coalesce(e.pending_until,e.confirmed_at + $2::bigint * interval '1 millisecond')",
        releases:&[
            ("turn_nodes","id","SELECT source_generation_id FROM native_compactions WHERE id=$1"),
            ("native_compactions","id","SELECT source_id FROM native_compaction_sources WHERE record_id=$1"),
        ],
    },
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
        retention_ms: i64,
        stats: &mut GcStats,
    ) -> sqlx::Result<()> {
        let filter = format!("{}=$1::text::{}", self.key, self.id_type);
        let check = format!(
            "SELECT ({}),({}),clock_timestamp() FROM {} e WHERE {filter}",
            self.referenced, self.deadline, self.table
        );
        let mut query = sqlx::query_as::<_, (bool, Option<DateTime<Utc>>, DateTime<Utc>)>(
            AssertSqlSafe(check.as_str()),
        )
        .bind(id);
        if self.table != "contents" {
            query = query.bind(retention_ms);
        }
        let (referenced, deadline, now) = query.fetch_one(&mut *conn).await?;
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
            return Ok(());
        }

        // 仅在同一保存点内补标即将释放的引用。与别批次相遇时不等待，
        // 不能跳过补标直接删边，否则另一个事务可能已按旧引用清空标记。
        for &(table, key, targets) in self.releases {
            let mark=format!("WITH locked AS MATERIALIZED (
                SELECT {key} FROM {table} WHERE {key} IN ({targets}) ORDER BY {key} FOR UPDATE NOWAIT
            ) UPDATE {table} SET gc_candidate_at=coalesce(gc_candidate_at,clock_timestamp())
              WHERE {key} IN (SELECT {key} FROM locked)");
            sqlx::query(AssertSqlSafe(mark.as_str()))
                .bind(id)
                .execute(&mut *conn)
                .await?;
        }
        let external = if self.table == "contents" {
            "external_key"
        } else {
            "NULL::text"
        };
        let delete = format!(
            "DELETE FROM {} WHERE {filter} RETURNING {external}",
            self.table
        );
        let key: Option<String> = sqlx::query_scalar(AssertSqlSafe(delete.as_str()))
            .bind(id)
            .fetch_one(conn)
            .await?;
        if let Some(key) = key {
            stats.external_keys.push(key);
        }
        stats.deleted += 1;
        Ok(())
    }
}

impl Pg18DomainStore {
    /// 每类至多领取 limit 条。跨表反向引用（生成节点与原生压缩）由后续批次收敛。
    pub async fn collect_domain3(
        &self,
        limit: u32,
        retention: Duration,
    ) -> anyhow::Result<GcStats> {
        let retention_ms = i64::try_from(retention.as_millis())?;
        let mut stats = GcStats::default();
        for entity in ENTITIES {
            let mut tx = self.pool.primary().begin().await?;
            // statement_timestamp 是稳定的索引上界；clock_timestamp 再核实时钟。
            let claim = format!(
                "SELECT {key}::text FROM {table} WHERE gc_candidate_at <= clock_timestamp()
                AND gc_candidate_at <= statement_timestamp() ORDER BY gc_candidate_at, {table}.{key}
                LIMIT $1 FOR UPDATE SKIP LOCKED",
                key = entity.key,
                table = entity.table
            );
            let ids: Vec<String> = sqlx::query_scalar(AssertSqlSafe(claim.as_str()))
                .bind(i64::from(limit))
                .fetch_all(&mut *tx)
                .await?;
            stats.claimed += ids.len();
            for id in ids {
                let mut row = tx.begin().await?;
                match entity
                    .collect(&mut row, &id, retention_ms, &mut stats)
                    .await
                {
                    Ok(()) => row.commit().await?,
                    Err(sqlx::Error::Database(error))
                        if matches!(error.code().as_deref(), Some("23001" | "23503" | "55P03")) =>
                    {
                        row.rollback().await?;
                        // 未知扩展外键或繁忙的下游行：移到队尾，保留重试机会。
                        let defer = format!(
                            "UPDATE {} SET gc_candidate_at=clock_timestamp() WHERE {}=$1::text::{}",
                            entity.table, entity.key, entity.id_type
                        );
                        sqlx::query(AssertSqlSafe(defer.as_str()))
                            .bind(id)
                            .execute(&mut *tx)
                            .await?;
                        stats.blocked += 1;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            tx.commit().await?;
        }
        Ok(stats)
    }
}
