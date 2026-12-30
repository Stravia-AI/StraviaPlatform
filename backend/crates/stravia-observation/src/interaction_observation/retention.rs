use super::{store::ObservationStore, types::ClearHistoryResult};

const REJECTION_BATCH_SIZE: i64 = 100;

// 拒绝事件随父行级联删除，父行已在追加事件时记录最大序号。交互则在锁定父行之后、
// 删除事件之前取最大值。每批只推进一次水位，正常写入不争用水位行。
async fn remember_deleted_sequences(
    tx: &mut sqlx::PgConnection<'_>,
    interactions: &[String],
    rejected_max: Option<i64>,
    day: Option<chrono::NaiveDate>,
) -> anyhow::Result<()> {
    if interactions.is_empty() && rejected_max.is_none() {
        return Ok(());
    }
    sqlx::query("WITH watermark AS (
            SELECT greatest(max(sequence), $2::bigint) AS position FROM observation_events WHERE interaction_id=ANY($1) AND ($3::date IS NULL OR partition_day=$3)
        ) INSERT INTO history_retention_watermarks AS w (name, position)
        SELECT 'observation_events.sequence', position FROM watermark WHERE position IS NOT NULL
        ON CONFLICT (name) DO UPDATE SET position=greatest(w.position,excluded.position), updated_at=now()
        WHERE w.position < excluded.position")
        .bind(interactions).bind(rejected_max).bind(day).execute(tx).await?;
    Ok(())
}

/// SQLite 下一条到期交互；写事务与写租约外的预读共用，预读据此猜测写事务将删除的交互。
const SQLITE_NEXT_EXPIRED: &str = "SELECT id FROM interaction_observations WHERE last_active_at<=? AND status<>'running' ORDER BY last_active_at,id LIMIT 1";
/// SQLite 删除交互 `?1` 后将失去这一处引用的正文。
const SQLITE_EXPIRED_CONTENT_IDS: &str = "SELECT DISTINCT content_id FROM observation_event_contents WHERE sequence IN (SELECT sequence FROM observation_events WHERE interaction_id=?1)";
/// 删除交互 `?1` 时改写的表，以及选出被删行的谓词；新增被删表时与删除语句一起更新。
const SQLITE_PURGED_ROWS: [(&str, &str); 12] = [
    ("history_search_segments", "interaction_id=?1"),
    ("history_search_progress", "interaction_id=?1"),
    (
        "observation_event_contents",
        "sequence IN (SELECT sequence FROM observation_events WHERE interaction_id=?1)",
    ),
    ("observation_events", "interaction_id=?1"),
    ("credential_mapping_reuses", "interaction_id=?1"),
    ("observation_pending_tools", "interaction_id=?1"),
    ("observation_delivered_markers", "interaction_id=?1"),
    ("observation_tail_sources", "interaction_id=?1"),
    ("target_attempt_observations", "interaction_id=?1"),
    ("model_turn_observations", "interaction_id=?1"),
    ("inference_run_observations", "interaction_id=?1"),
    ("interaction_observations", "id=?1"),
];

/// 清空历史时将被删除的交互（非 running / waiting_client）引用的全部正文。
const CLEARED_CONTENT_IDS: &str = "SELECT DISTINCT content_id FROM observation_event_contents WHERE sequence IN (SELECT e.sequence FROM observation_events e JOIN interaction_observations i ON i.id=e.interaction_id WHERE i.status NOT IN ('running','waiting_client'))";

pub struct RetentionBatch {
    pub removed_interactions: Vec<String>,
    pub removed_rejections: u64,
    pub has_more: bool,
}

pub(super) enum ReadAheadPlan {
    /// 内存 SQLite 没有磁盘冷页，无需执行写租约外预读。
    InMemory,
    /// 文件库按当前 schema 缓存的索引预读语句，避免每条到期交互重复查 PRAGMA。
    Queries(Vec<String>),
}

async fn build_sqlite_read_ahead_plan(
    conn: &mut sqlx::SqliteConnection<'_>,
) -> anyhow::Result<ReadAheadPlan> {
    let databases: Vec<(i64, String, String)> = sqlx::query_as("PRAGMA database_list")
        .fetch_all(&mut *conn)
        .await?;
    if databases
        .iter()
        .find(|(_, name, _)| name == "main")
        .is_some_and(|(_, _, file)| file.is_empty())
    {
        return Ok(ReadAheadPlan::InMemory);
    }
    let mut queries = Vec::new();
    for (table, rows) in SQLITE_PURGED_ROWS {
        // 部分索引要把谓词写进查询才能 INDEXED BY；实测预读它们对写事务耗时没有可见收益。
        let columns: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT il.name, ii.name FROM pragma_index_list(?1) il JOIN pragma_index_info(il.name) ii WHERE il.partial=0 ORDER BY il.seq, ii.seqno",
        )
        .bind(table)
        .fetch_all(&mut *conn)
        .await?;
        for index in columns.chunk_by(|left, right| left.0 == right.0) {
            // 表达式索引的键没有列名，无法按键回查。
            let Some(keys) = index
                .iter()
                .map(|(_, column)| column.as_deref().map(quote_identifier))
                .collect::<Option<Vec<_>>>()
            else {
                continue;
            };
            let keys = keys.join(",");
            // 按被删行的键回查该索引，读入写事务删除这些索引项时要改的页。
            queries.push(format!(
                "SELECT COUNT(*) FROM {table} INDEXED BY {} WHERE ({keys}) IN (SELECT {keys} FROM {table} WHERE {rows})",
                quote_identifier(&index[0].0),
            ));
        }
    }
    Ok(ReadAheadPlan::Queries(queries))
}

impl ObservationStore {
    #[tracing::instrument(
        target = "stravia::perf",
        name = "observation.maintenance.update_retention",
        skip_all
    )]
    /// 保留期只影响扫描水位与 `PlatformOp` 固化到期水位；Observation 行不再保存到期时间。
    pub async fn update_retention(&self, days: u32) -> anyhow::Result<()> {
        self.flight_recorder()
            .update_platform_retention(days)
            .await?;
        Ok(())
    }

    #[tracing::instrument(
        target = "stravia::perf",
        name = "observation.maintenance.purge_expired",
        skip_all
    )]
    pub async fn purge_expired_batch(&self, cutoff: i64) -> anyhow::Result<RetentionBatch> {
        match self {
            Self::Sqlite(p, _) => {
                // 一个交互可能拥有大量 Run；不把多个交互的级联工作并入同一写租约。
                let mut tx = p.begin_write().await?;
                let rejected = sqlx::query("DELETE FROM rejected_request_observations WHERE occurred_at<=?1 AND id IN (SELECT id FROM rejected_request_observations WHERE occurred_at<=?1 ORDER BY occurred_at,id LIMIT ?2)")
                    .bind(cutoff)
                    .bind(REJECTION_BATCH_SIZE)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
                let interaction: Option<String> = sqlx::query_scalar(SQLITE_NEXT_EXPIRED)
                    .bind(cutoff)
                    .fetch_optional(&mut *tx)
                    .await?;
                if let Some(id) = &interaction {
                    // 先记下即将失去引用的内容，删除事件后在同一事务里入 GC 队列。
                    let content_ids: Vec<i64> = sqlx::query_scalar(SQLITE_EXPIRED_CONTENT_IDS)
                        .bind(id)
                        .fetch_all(&mut *tx)
                        .await?;
                    // 先集合删除叶子，避免父级逐 Run 重复触发多层外键查找。
                    // 仍在同一事务中收口，不能向续接或详情读取暴露半个交互。
                    for sql in [
                        "DELETE FROM history_search_segments WHERE interaction_id=?",
                        "DELETE FROM history_search_progress WHERE interaction_id=?",
                        "DELETE FROM observation_event_contents WHERE sequence IN (SELECT sequence FROM observation_events WHERE interaction_id=?)",
                        "DELETE FROM observation_events WHERE interaction_id=?",
                        "DELETE FROM credential_mapping_reuses WHERE interaction_id=?",
                        "DELETE FROM observation_pending_tools WHERE interaction_id=?",
                        "DELETE FROM observation_delivered_markers WHERE interaction_id=?",
                        "DELETE FROM observation_tail_sources WHERE interaction_id=?",
                        "DELETE FROM target_attempt_observations WHERE interaction_id=?",
                        "DELETE FROM model_turn_observations WHERE interaction_id=?",
                        "DELETE FROM inference_run_observations WHERE interaction_id=?",
                        "DELETE FROM interaction_observations WHERE id=?",
                    ] {
                        sqlx::query(sql).bind(id).execute(&mut *tx).await?;
                    }
                    crate::content_store::sqlite::enqueue_unreferenced(&mut tx, &content_ids)
                        .await?;
                }
                tx.commit().await?;

                Ok(RetentionBatch {
                    has_more: rejected == REJECTION_BATCH_SIZE as u64 || interaction.is_some(),
                    removed_interactions: interaction.into_iter().collect(),
                    removed_rejections: rejected,
                })
            }
            Self::Postgres(p, _) => {
                let cutoff = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(cutoff)
                    .ok_or_else(|| anyhow::anyhow!("invalid retention cutoff"))?;
                let mut tx = p.begin().await?;
                sqlx::query(crate::pg18::CUSTOM_PLAN)
                    .execute(&mut *tx)
                    .await?;
                let (rejected, rejected_max): (i64, Option<i64>) = sqlx::query_as("WITH deleted AS (
                    DELETE FROM rejected_request_observations WHERE partition_day<=$3 AND (partition_day,id) IN (SELECT partition_day,id FROM rejected_request_observations WHERE partition_day<=$3 AND occurred_at<=$1 ORDER BY occurred_at,id LIMIT $2 FOR UPDATE SKIP LOCKED)
                    RETURNING last_event_sequence) SELECT count(*), max(last_event_sequence) FROM deleted")
                    .bind(cutoff)
                    .bind(REJECTION_BATCH_SIZE)
                    .bind(cutoff.date_naive())
                    .fetch_one(&mut *tx).await?;
                let rejected = u64::try_from(rejected)?;
                // 锁住通过资格核验的父记录，直到子记录与父记录一起提交；
                // 整日争锁或当日仍有活跃交互时仍覆盖所有较旧日期；行锁繁忙留给下轮。
                let candidate: Option<(String,chrono::NaiveDate)> = sqlx::query_as("SELECT id,partition_day FROM interaction_observations WHERE partition_day<=$2 AND last_active_at<=$1 AND status<>'running' ORDER BY last_active_at,id LIMIT 1 FOR UPDATE SKIP LOCKED")
                    .bind(cutoff)
                    .bind(cutoff.date_naive())
                    .fetch_optional(&mut *tx)
                    .await?;
                let (interaction, day) = candidate.unzip();
                remember_deleted_sequences(&mut tx, interaction.as_slice(), rejected_max, day)
                    .await?;
                if let (Some(id), Some(day)) = (&interaction, day) {
                    let scopes: Vec<i64> = sqlx::query_scalar(
                        "SELECT DISTINCT c.scope_id FROM observation_event_contents r JOIN contents c ON c.id=r.content_id WHERE partition_day=$2 AND sequence IN (SELECT sequence FROM observation_events WHERE partition_day=$2 AND interaction_id=$1)",
                    )
                    .bind(id).bind(day)
                    .fetch_all(&mut *tx)
                    .await?;
                    for sql in [
                        "DELETE FROM history_search_interactions WHERE partition_day=$2 AND interaction_id=$1",
                        "DELETE FROM history_search_segments WHERE partition_day=$2 AND interaction_id=$1",
                        "DELETE FROM observation_event_contents WHERE partition_day=$2 AND sequence IN (SELECT sequence FROM observation_events WHERE partition_day=$2 AND interaction_id=$1)",
                        "DELETE FROM observation_events WHERE partition_day=$2 AND interaction_id=$1",
                        "DELETE FROM credential_mapping_reuses WHERE partition_day=$2 AND interaction_id=$1",
                        "DELETE FROM observation_ephemeral_refs WHERE partition_day=$2 AND interaction_id=$1",
                        "WITH removed AS (DELETE FROM observation_tail_sources WHERE partition_day=$2 AND interaction_id=$1 RETURNING partition_day,run_id)
                         DELETE FROM observation_tail_source_index t USING removed r WHERE t.partition_day=$2 AND t.partition_day=r.partition_day AND t.run_id=r.run_id",
                        "DELETE FROM target_attempt_observations WHERE partition_day=$2 AND interaction_id=$1",
                        "DELETE FROM model_turn_observations WHERE partition_day=$2 AND interaction_id=$1",
                        // 子 Run 可以跨日，只有父 Run 可裁剪到已锁定的交互日。
                        "UPDATE inference_run_observations SET parent_run_id=NULL WHERE parent_run_id IN (SELECT id FROM inference_run_observations WHERE partition_day=$2 AND interaction_id=$1)",
                        "DELETE FROM inference_run_observations WHERE partition_day=$2 AND interaction_id=$1",
                        "DELETE FROM interaction_observations WHERE partition_day=$2 AND id=$1",
                    ] {
                        sqlx::query(sql)
                            .bind(id)
                            .bind(day)
                            .execute(&mut *tx)
                            .await?;
                    }
                    sqlx::query(crate::content_store::postgres::DIRTY_SCOPES)
                        .bind(scopes)
                        .execute(&mut *tx)
                        .await?;
                }
                tx.commit().await?;

                Ok(RetentionBatch {
                    has_more: rejected == REJECTION_BATCH_SIZE as u64 || interaction.is_some(),
                    removed_interactions: interaction.into_iter().collect(),
                    removed_rejections: rejected,
                })
            }
        }
    }

    #[tracing::instrument(
        target = "stravia::perf",
        name = "observation.maintenance.purge_read_ahead",
        skip_all
    )]
    /// SQLite 删除大交互时，写事务的大部分时间花在冷读被删行的二级索引页上，期间独占全库
    /// 写租约。删除前在写租约外按同一谓词把这些页读一遍，写事务只剩热页上的修改。
    /// 只读，不改变删除语义：写事务重新选择候选，候选在此期间被续接或删除时只是白读。
    /// PostgreSQL 没有全库写租约，不预读。
    pub(super) async fn read_ahead_expired(
        &self,
        cutoff: i64,
        plan_cache: &tokio::sync::OnceCell<ReadAheadPlan>,
    ) -> anyhow::Result<()> {
        let Self::Sqlite(pool, _) = self else {
            return Ok(());
        };
        if matches!(plan_cache.get(), Some(ReadAheadPlan::InMemory)) {
            return Ok(());
        }
        let mut conn = pool.acquire().await?;
        let plan = plan_cache
            .get_or_try_init(|| build_sqlite_read_ahead_plan(&mut conn))
            .await?;
        let ReadAheadPlan::Queries(queries) = plan else {
            return Ok(());
        };
        let Some(id) = sqlx::query_scalar::<_, String>(SQLITE_NEXT_EXPIRED)
            .bind(cutoff)
            .fetch_optional(&mut *conn)
            .await?
        else {
            return Ok(());
        };
        let content_ids: Vec<i64> = sqlx::query_scalar(SQLITE_EXPIRED_CONTENT_IDS)
            .bind(&id)
            .fetch_all(&mut *conn)
            .await?;
        crate::content_store::sqlite::read_ahead_unreferenced(&mut conn, &content_ids).await?;
        for sql in queries {
            // 表名与谓词是本文件常量，索引名与列名取自本库 schema 并按标识符转义。
            sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                .bind(&id)
                .fetch_one(&mut *conn)
                .await?;
        }
        Ok(())
    }

    #[tracing::instrument(
        target = "stravia::perf",
        name = "observation.manifest.mark_clear_tombstones",
        skip_all
    )]
    pub async fn mark_clear_tombstones(&self) -> anyhow::Result<()> {
        match self {
            Self::Sqlite(p, _) => {
                // SQL 仅冻结 owner 快照；文件 tombstone 不占用数据库写锁或协调器。
                let mut tx = p.begin().await?;
                let interactions_to_delete: Vec<String> = sqlx::query_scalar("SELECT id FROM interaction_observations WHERE status NOT IN ('running','waiting_client')").fetch_all(&mut *tx).await?;
                let rejections: Vec<String> =
                    sqlx::query_scalar("SELECT id FROM rejected_request_observations")
                        .fetch_all(&mut *tx)
                        .await?;
                tx.commit().await?;
                self.flight_recorder()
                    .delete_by_owners(
                        interactions_to_delete.into_iter().collect(),
                        rejections.into_iter().collect(),
                    )
                    .await?;
                Ok(())
            }
            Self::Postgres(p, _) => {
                let mut tx = p.begin().await?;
                let interactions_to_delete: Vec<String> = sqlx::query_scalar("SELECT id FROM interaction_observations WHERE status NOT IN ('running','waiting_client')").fetch_all(&mut *tx).await?;
                let rejections: Vec<String> =
                    sqlx::query_scalar("SELECT id FROM rejected_request_observations")
                        .fetch_all(&mut *tx)
                        .await?;
                tx.commit().await?;
                self.flight_recorder()
                    .delete_by_owners(
                        interactions_to_delete.into_iter().collect(),
                        rejections.into_iter().collect(),
                    )
                    .await?;
                Ok(())
            }
        }
    }
    #[tracing::instrument(
        target = "stravia::perf",
        name = "observation.maintenance.purge_clear",
        skip_all
    )]
    pub async fn purge_clear_rows(&self) -> anyhow::Result<(Vec<String>, ClearHistoryResult)> {
        // 文件标记只冻结 owner，删除回执必须来自实际提交的事务，不能重复认领其他实例已删除的行。
        let (deleted, deleted_rejections, skipped_active): (Vec<String>, u64, i64) = match self {
            Self::Sqlite(p, _) => {
                let mut tx = p.begin_write().await?;
                let rejected = sqlx::query("DELETE FROM rejected_request_observations")
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
                // 引用行随交互级联删除；先记下将失去引用的正文，删除后在同一事务入 GC 队列。
                let content_ids: Vec<i64> = sqlx::query_scalar(CLEARED_CONTENT_IDS)
                    .fetch_all(&mut *tx)
                    .await?;
                // 叶子显式清理；外键级联只是兜底，不能让登记行先于父行留下孤儿。
                sqlx::query("DELETE FROM history_search_segments WHERE interaction_id IN (SELECT id FROM interaction_observations WHERE status NOT IN ('running','waiting_client'))")
                        .execute(&mut *tx)
                        .await?;
                sqlx::query("DELETE FROM history_search_progress WHERE interaction_id IN (SELECT id FROM interaction_observations WHERE status NOT IN ('running','waiting_client'))")
                        .execute(&mut *tx)
                        .await?;
                sqlx::query("DELETE FROM credential_mapping_reuses WHERE interaction_id IN (SELECT id FROM interaction_observations WHERE status NOT IN ('running','waiting_client'))")
                        .execute(&mut *tx)
                        .await?;
                let deleted = sqlx::query_scalar("DELETE FROM interaction_observations WHERE status NOT IN ('running','waiting_client') RETURNING id").fetch_all(&mut *tx).await?;
                crate::content_store::sqlite::enqueue_unreferenced(&mut tx, &content_ids).await?;
                let skipped:i64=sqlx::query_scalar("SELECT COUNT(*) FROM interaction_observations WHERE status IN ('running','waiting_client')").fetch_one(&mut *tx).await?;
                tx.commit().await?;
                (deleted, rejected, skipped)
            }
            Self::Postgres(p, _) => {
                let mut tx = p.begin().await?;
                let (rejected, rejected_max): (i64, Option<i64>) = sqlx::query_as(
                    "WITH deleted AS (
                    DELETE FROM rejected_request_observations RETURNING last_event_sequence)
                    SELECT count(*), max(last_event_sequence) FROM deleted",
                )
                .fetch_one(&mut *tx)
                .await?;
                let rejected = u64::try_from(rejected)?;
                // Match the indexer's interaction-before-progress lock order.
                let interaction_ids: Vec<String> = sqlx::query_scalar("SELECT id FROM interaction_observations WHERE status NOT IN ('running','waiting_client') ORDER BY id FOR UPDATE")
                    .fetch_all(&mut *tx)
                    .await?;
                remember_deleted_sequences(&mut tx, &interaction_ids, rejected_max, None).await?;
                // 级联删除前只提取受影响的作用域，不把整段历史的正文 ID 带回应用。
                let scopes: Vec<i64> = sqlx::query_scalar("SELECT DISTINCT c.scope_id FROM observation_event_contents r JOIN contents c ON c.id=r.content_id JOIN observation_events e USING(partition_day,sequence) WHERE e.interaction_id = ANY($1)")
                    .bind(&interaction_ids)
                    .fetch_all(&mut *tx)
                    .await?;
                // 叶子显式清理；外键级联只是兜底，不能让登记行先于父行留下孤儿。
                sqlx::query(
                    "DELETE FROM history_search_interactions WHERE interaction_id = ANY($1)",
                )
                .bind(&interaction_ids)
                .execute(&mut *tx)
                .await?;
                sqlx::query("DELETE FROM history_search_segments WHERE interaction_id = ANY($1)")
                    .bind(&interaction_ids)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("DELETE FROM credential_mapping_reuses WHERE interaction_id = ANY($1)")
                    .bind(&interaction_ids)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("WITH removed AS (DELETE FROM observation_tail_sources WHERE interaction_id=ANY($1) RETURNING partition_day,run_id)
                             DELETE FROM observation_tail_source_index t USING removed r WHERE t.partition_day=r.partition_day AND t.run_id=r.run_id")
                    .bind(&interaction_ids)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("UPDATE inference_run_observations SET parent_run_id=NULL WHERE parent_run_id IN (SELECT id FROM inference_run_observations WHERE interaction_id = ANY($1))")
                    .bind(&interaction_ids).execute(&mut *tx).await?;
                let deleted = sqlx::query_scalar(
                    "DELETE FROM interaction_observations WHERE id = ANY($1) RETURNING id",
                )
                .bind(&interaction_ids)
                .fetch_all(&mut *tx)
                .await?;
                sqlx::query(crate::content_store::postgres::DIRTY_SCOPES)
                    .bind(scopes)
                    .execute(&mut *tx)
                    .await?;
                let skipped:i64=sqlx::query_scalar("SELECT COUNT(*) FROM interaction_observations WHERE status IN ('running','waiting_client')").fetch_one(&mut *tx).await?;
                tx.commit().await?;
                (deleted, rejected, skipped)
            }
        };
        self.remove_orphan_manifests().await?;
        let counts = ClearHistoryResult {
            deleted_interactions: deleted.len() as u64,
            deleted_rejections,
            skipped_active: skipped_active as u64,
        };
        Ok((deleted, counts))
    }
    /// 多实例孤儿对账：仅对本地已固化的 DB 归属 ID 批量查库，清理已被其他实例删除的固化文件与无引用 CAS 块。
    pub(super) async fn remove_orphan_manifests(&self) -> anyhow::Result<()> {
        let (pinned_interactions, pinned_rejections) = self.flight_recorder().pinned_db_owner_ids();
        if pinned_interactions.is_empty() && pinned_rejections.is_empty() {
            return Ok(());
        }
        let interaction_vec: Vec<String> = pinned_interactions.into_iter().collect();
        let rejection_vec: Vec<String> = pinned_rejections.into_iter().collect();
        let (live_interactions, live_rejections) = self
            .existing_owner_ids(&interaction_vec, &rejection_vec)
            .await?;
        self.flight_recorder()
            .sweep_orphans(live_interactions, live_rejections)
            .await?;
        Ok(())
    }
}

fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}
