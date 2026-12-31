//! 模型占比的读优化。后台停止时未合并项仍参与实时查询；只有来源修订才改写事实。
use super::ObservationStore;

// 三条常见事实/请求。每批限制持锁行数，前台有积压时每轮只做一批。
const FACTS_PER_BATCH: i64 = 384;
const HAS_PENDING: &str = "SELECT EXISTS(SELECT 1 FROM stats_model_facts WHERE NOT folded)";

macro_rules! candidates {
    () => {
        "SELECT source_kind, source_id, model_kind FROM stats_model_facts
    WHERE NOT folded ORDER BY source_kind, source_id, model_kind LIMIT $1"
    };
}

// 长期桶按键固定顺序写入，避免不同实例以相反顺序申请同一批桶的锁。
macro_rules! credit {
    () => {"
INSERT INTO stats_model_breakdown_archive (
    filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key, label,
    request_count, input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known,
    cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
)
SELECT filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key, MAX(label),
    CAST(SUM(request_count) AS BIGINT),
    CAST(SUM(input_tokens_sum) AS BIGINT),
    CAST(SUM(input_tokens_known) AS BIGINT),
    CAST(SUM(output_tokens_sum) AS BIGINT),
    CAST(SUM(output_tokens_known) AS BIGINT),
    CAST(SUM(cache_read_tokens_sum) AS BIGINT),
    CAST(SUM(cache_read_tokens_known) AS BIGINT),
    CAST(SUM(cache_write_tokens_sum) AS BIGINT),
    CAST(SUM(cache_write_tokens_known) AS BIGINT)
FROM stats_model_live
WHERE NOT folded AND (source_kind, source_id, model_kind) IN (SELECT * FROM claimed)
GROUP BY filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key
ORDER BY filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key
ON CONFLICT (filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key) DO UPDATE SET
    label = CASE WHEN excluded.label > stats_model_breakdown_archive.label
        THEN excluded.label ELSE stats_model_breakdown_archive.label END,
    request_count = stats_model_breakdown_archive.request_count + excluded.request_count,
    input_tokens_sum = stats_model_breakdown_archive.input_tokens_sum + excluded.input_tokens_sum,
    input_tokens_known = stats_model_breakdown_archive.input_tokens_known + excluded.input_tokens_known,
    output_tokens_sum = stats_model_breakdown_archive.output_tokens_sum + excluded.output_tokens_sum,
    output_tokens_known = stats_model_breakdown_archive.output_tokens_known + excluded.output_tokens_known,
    cache_read_tokens_sum = stats_model_breakdown_archive.cache_read_tokens_sum + excluded.cache_read_tokens_sum,
    cache_read_tokens_known = stats_model_breakdown_archive.cache_read_tokens_known + excluded.cache_read_tokens_known,
    cache_write_tokens_sum = stats_model_breakdown_archive.cache_write_tokens_sum + excluded.cache_write_tokens_sum,
    cache_write_tokens_known = stats_model_breakdown_archive.cache_write_tokens_known + excluded.cache_write_tokens_known"};
}

const SQLITE_CREDIT: &str = concat!(
    "WITH claimed AS MATERIALIZED (",
    candidates!(),
    ")",
    credit!()
);
const SQLITE_MARK: &str = concat!(
    "UPDATE stats_model_facts SET folded = TRUE WHERE (source_kind, source_id, model_kind) IN (",
    candidates!(),
    ")"
);

impl ObservationStore {
    pub(in crate::interaction_observation) async fn fold_model_facts(
        &self,
    ) -> anyhow::Result<bool> {
        match self {
            Self::Sqlite(pool, _) => {
                if !sqlx::query_scalar::<_, bool>(HAS_PENDING)
                    .fetch_one(pool)
                    .await?
                {
                    return Ok(false);
                }
                // BEGIN IMMEDIATE 内无其他写者，写桶不改变候选集；两条语句选中完全相同的主键。
                let mut tx = pool.begin_write().await?;
                sqlx::query(SQLITE_CREDIT)
                    .bind(FACTS_PER_BATCH)
                    .execute(&mut *tx)
                    .await?;
                let result = sqlx::query(SQLITE_MARK)
                    .bind(FACTS_PER_BATCH)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
                Ok(result.rows_affected() > 0)
            }
            Self::Postgres(pool, _) => {
                let worker = crate::pg18::rollup_worker::StatsRollupWorker::from_pool(pool.clone());
                Ok(worker.fold_once().await? > 0)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flight_recorder::FlightRecorderEngine;

    // 同一 API Key 的请求数来自 Turn，但 Token 来自 attempt。两者不能在归并时重复计算。
    const SEED: &str = "INSERT INTO stats_model_facts (
        source_kind,source_id,model_kind,bucket_start,provider_id,model_key,label,api_key_id,subject_requests,
        input_tokens_sum,input_tokens_known,output_tokens_sum,output_tokens_known,
        cache_read_tokens_sum,cache_read_tokens_known,cache_write_tokens_sum,cache_write_tokens_known)
        VALUES ('turn','t','route',0,'','r','route','k',1,0,0,0,0,0,0,0,0),
               ('attempt','a','route',0,'','r','route','k',0,31,1,17,1,0,1,0,0)";
    const TOTAL: &str = "SELECT request_count, input_tokens_sum, output_tokens_sum FROM stats_model_breakdown_buckets
        WHERE filter_scope='api_key' AND filter_id='k' AND model_kind='route' AND model_key='r'";

    #[tokio::test]
    async fn sqlite_rollup_marker_failure_does_not_double_credit() -> anyhow::Result<()> {
        let db = crate::test_db::migrated_sqlite_pool().await?;
        let store = ObservationStore::Sqlite(db.clone(), FlightRecorderEngine::degraded());
        let mut tx = db.begin_write().await?;
        sqlx::query(SEED).execute(&mut *tx).await?;
        sqlx::query("CREATE TRIGGER fold_error BEFORE UPDATE OF folded ON stats_model_facts BEGIN SELECT RAISE(ABORT,'fold error'); END").execute(&mut *tx).await?;
        tx.commit().await?;
        assert!(store.fold_model_facts().await.is_err());
        let before: (i64, i64, i64) = sqlx::query_as(TOTAL).fetch_one(&db).await?;
        assert_eq!(before, (1, 31, 17));
        let mut tx = db.begin_write().await?;
        sqlx::query("DROP TRIGGER fold_error")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        assert!(store.fold_model_facts().await?);
        assert!(!store.fold_model_facts().await?);
        let after: (i64, i64, i64) = sqlx::query_as(TOTAL).fetch_one(&db).await?;
        assert_eq!(before, after);
        db.close().await;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires an isolated PostgreSQL database"]
    async fn postgres_rollup_skips_locked_fact_and_credits_each_once() -> anyhow::Result<()> {
        let url = std::env::var("STRAVIA_TEST_POSTGRES_URL")?;
        let (isolated, pool) =
            crate::test_db::pg18_fixture(&url, chrono::Utc::now().timestamp_millis(), 3).await?;
        let result = async {
            let db = &pool;
            let store = ObservationStore::Postgres(db.clone(), FlightRecorderEngine::degraded());
            // PG18 以 outbox 行锁代替 v1 回收期的 advisory lock。先锁全批，再只锁 attempt。
            sqlx::query("INSERT INTO stats_rollup_outbox(source_kind,source_id,bucket_start,payload) VALUES
                (2,'t',date_trunc('hour',now()),jsonb_build_object('charged_at',now(),'api_key_id','k','route_id','r')),
                (3,'a',date_trunc('hour',now()),jsonb_build_object('charged_at',now(),'api_key_id','k','route_id','r','input_tokens',31,'cache_read_tokens',0,'output_tokens',17))").execute(db).await?;
            let mut reclaim = db.begin_write().await?;
            sqlx::query("SELECT id FROM stats_rollup_outbox FOR UPDATE").execute(&mut *reclaim).await?;
            assert!(!store.fold_model_facts().await?);
            reclaim.commit().await?;
            let mut lock = db.begin_write().await?;
            sqlx::query("SELECT source_id FROM stats_rollup_outbox WHERE source_id='a' FOR UPDATE")
                .fetch_one(&mut *lock)
                .await?;
            assert!(store.fold_model_facts().await?);
            const BUCKET:&str = "SELECT request_count,input_tokens_sum,output_tokens_sum FROM model_rollups_15m
                WHERE filter_scope='api_key' AND filter_id='k' AND model_kind='route' AND model_key='r'";
            let folded:(i64,i64,i64) = sqlx::query_as(BUCKET).fetch_one(db).await?;
            assert_eq!(folded,(1,0,0));
            let pending:(i64,i64) = sqlx::query_as("SELECT (payload->>'input_tokens')::bigint,(payload->>'output_tokens')::bigint FROM stats_rollup_outbox WHERE source_id='a'").fetch_one(db).await?;
            let mixed = (folded.0,folded.1+pending.0,folded.2+pending.1);
            assert_eq!(mixed, (1, 31, 17));
            lock.rollback().await?;
            let (a, b) = tokio::try_join!(store.fold_model_facts(), store.fold_model_facts())?;
            assert_ne!(a, b);
            assert!(!store.fold_model_facts().await?);
            let after: (i64, i64, i64) = sqlx::query_as(BUCKET).fetch_one(db).await?;
            assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM stats_rollup_outbox").fetch_one(db).await?,0);
            assert_eq!(after, mixed);
            Ok::<_, anyhow::Error>(())
        }
        .await;
        pool.close().await;
        isolated.cleanup().await?;
        result
    }
}
