use crate::{
    db::models::{StatsFilter, StatsQueryError, StatsWindow},
    storage::RouteSchedulingUsage,
};

use super::{Pg18DomainStore, StorageBackend, UsageStatsStore, async_trait};
use crate::db::models::{
    ApiKeyStats, ModelStats, ProjectStats, ProviderStats, StatsOverview, StatsSeries, WorkerStats,
};

const BASE_BUCKET_MS: i64 = 900_000;

const MONEY_TOTALS_COLUMNS: &str = "(COALESCE(SUM(cost_custom_nanos), 0))::BIGINT AS cost_custom_nanos,
       (COALESCE(SUM(cost_usd_unconverted_nanos), 0))::BIGINT AS cost_usd_unconverted_nanos,
       (COALESCE(SUM(cost_known_count), 0))::BIGINT AS cost_known_count,
       (COALESCE(SUM(cost_unknown_count), 0))::BIGINT AS cost_unknown_count,
       (COALESCE(SUM(payg_cost_custom_nanos), 0))::BIGINT AS payg_cost_custom_nanos,
       (COALESCE(SUM(payg_cost_usd_unconverted_nanos), 0))::BIGINT AS payg_cost_usd_unconverted_nanos,
       (COALESCE(SUM(payg_cost_known_count), 0))::BIGINT AS payg_cost_known_count,
       (COALESCE(SUM(payg_cost_unknown_count), 0))::BIGINT AS payg_cost_unknown_count,
       (COALESCE(SUM(billing_custom_nanos), 0))::BIGINT AS billing_custom_nanos,
       (COALESCE(SUM(billing_usd_unconverted_nanos), 0))::BIGINT AS billing_usd_unconverted_nanos,
       (COALESCE(SUM(billing_charged_count), 0))::BIGINT AS billing_charged_count,
       (COALESCE(SUM(billing_unknown_count), 0))::BIGINT AS billing_unknown_count";

const PHYSICAL_METRICS_COLUMNS: &str = "(COALESCE(SUM(image_count_sum), 0))::BIGINT AS image_count,
       (COALESCE(SUM(input_characters_sum), 0))::BIGINT AS input_characters,
       (COALESCE(SUM(audio_duration_ms_sum), 0))::BIGINT AS audio_duration_ms,
       (COALESCE(SUM(audio_duration_known_count), 0))::BIGINT AS audio_duration_known_count";

const STATS_TOKEN_AND_RATE_COLUMNS: &str = "CASE WHEN SUM(input_tokens_known) > 0 THEN (SUM(input_tokens_sum))::BIGINT END AS total_input_tokens,
       CASE WHEN SUM(output_tokens_known) > 0 THEN (SUM(output_tokens_sum))::BIGINT END AS total_output_tokens,
       CASE WHEN SUM(cache_read_tokens_known) > 0 THEN (SUM(cache_read_tokens_sum))::BIGINT END AS total_cache_read_tokens,
       CASE WHEN SUM(cache_write_tokens_known) > 0 THEN (SUM(cache_write_tokens_sum))::BIGINT END AS total_cache_write_tokens,
       CASE WHEN SUM(reasoning_tokens_known) > 0 THEN (SUM(reasoning_tokens_sum))::BIGINT END AS total_reasoning_tokens,
       SUM(duration_ms_sum)::FLOAT8 / NULLIF(SUM(duration_ms_count), 0) AS avg_duration_ms,
       SUM(first_token_ms_sum)::FLOAT8 / NULLIF(SUM(first_token_ms_count), 0) AS avg_first_token_ms,
       CASE WHEN (SUM(successful_attempt_count) - SUM(tps_excluded_attempt_count)) > 0 AND SUM(successful_output_known_count) = (SUM(successful_attempt_count) - SUM(tps_excluded_attempt_count)) AND SUM(successful_duration_known_count) = (SUM(successful_attempt_count) - SUM(tps_excluded_attempt_count)) AND SUM(successful_duration_sum) > 0 THEN SUM(successful_output_sum)::FLOAT8 * 1000.0 / SUM(successful_duration_sum) END AS avg_output_tps,
       (COALESCE(SUM(image_count_sum), 0))::BIGINT AS image_count,
       (COALESCE(SUM(input_characters_sum), 0))::BIGINT AS input_characters,
       (COALESCE(SUM(audio_duration_ms_sum), 0))::BIGINT AS audio_duration_ms,
       (COALESCE(SUM(audio_duration_known_count), 0))::BIGINT AS audio_duration_known_count";

/// 过滤口径的边际桶 scope；`All` 保持全局 SQL。
fn filtered_scope(filter: &StatsFilter) -> Option<&'static str> {
    match filter {
        StatsFilter::All => None,
        StatsFilter::Providers(_) => Some("provider"),
        StatsFilter::ApiKeys(_) => Some("api_key"),
        StatsFilter::Workers(_) => Some("worker"),
        StatsFilter::Projects(_) => Some("project"),
    }
}

/// Provider / Worker 口径的“请求数”是带上游结论的 Target 尝试数；请求级分类列不按 Provider / Worker 记账。
/// API key / Project 口径沿用自身请求数，同时提供完整请求级终态/自动恢复与上游尝试指标。
fn filtered_columns(filter: &StatsFilter, request_alias: &str) -> Option<(String, &'static str)> {
    let columns = match filter {
        StatsFilter::All => return None,
        StatsFilter::Providers(_) | StatsFilter::Workers(_) => format!(
            "(COALESCE(SUM(upstream_request_count), 0))::BIGINT AS {request_alias},
       0::BIGINT AS terminal_request_count,
       0::BIGINT AS failed_request_count,
       0::BIGINT AS recovered_request_count,
       0::BIGINT AS recovery_known_request_count,
       (COALESCE(SUM(upstream_request_count), 0))::BIGINT AS upstream_request_count,
       (COALESCE(SUM(upstream_error_count), 0))::BIGINT AS upstream_error_count"
        ),
        StatsFilter::ApiKeys(_) | StatsFilter::Projects(_) => format!(
            "(COALESCE(SUM(request_count), 0))::BIGINT AS {request_alias},
       (COALESCE(SUM(terminal_request_count), 0))::BIGINT AS terminal_request_count,
       (COALESCE(SUM(failed_request_count), 0))::BIGINT AS failed_request_count,
       (COALESCE(SUM(recovered_request_count), 0))::BIGINT AS recovered_request_count,
       (COALESCE(SUM(recovery_known_request_count), 0))::BIGINT AS recovery_known_request_count,
       (COALESCE(SUM(upstream_request_count), 0))::BIGINT AS upstream_request_count,
       (COALESCE(SUM(upstream_error_count), 0))::BIGINT AS upstream_error_count"
        ),
    };
    Some((columns, filtered_scope(filter).expect("filtered scope")))
}

fn filter_identities(filter: &StatsFilter) -> Vec<String> {
    match filter {
        StatsFilter::All => Vec::new(),
        StatsFilter::Providers(ids)
        | StatsFilter::ApiKeys(ids)
        | StatsFilter::Workers(ids)
        | StatsFilter::Projects(ids) => ids.clone(),
    }
}

// 与 SQLite 一致：部分未知不丢弃已知用量，未报告缓存读取时不给派生输入折扣。
// Attempt 继承交互归属日，而非 started_at 的日期。除 UTC 小时窗外也要包括活跃的旧日续接。
const ROUTE_SCHEDULING_DAYS: &str = "SELECT (now() AT TIME ZONE 'UTC')::date
    UNION SELECT ((now() - interval '1 hour') AT TIME ZONE 'UTC')::date
    UNION SELECT partition_day FROM observation_member_index
          WHERE last_active_at >= now() - interval '1 hour'
            AND partition_day < ((now() - interval '1 hour') AT TIME ZONE 'UTC')::date";

const ROUTE_SCHEDULING_SQL: &str =
    "SELECT CASE
                WHEN backend_kind = 'worker'
                THEN 'worker://' || length(worker_id) || '/' || worker_id || '/' || length(engine_id) || '/' || engine_id || '/' || upstream_model
                ELSE provider_id || ':' || upstream_model
            END AS target_key,
        SUM(input_tokens)::BIGINT AS input_tokens_1h,
        SUM(output_tokens)::BIGINT AS output_tokens_1h,
        SUM(cache_read_tokens)::BIGINT AS cache_read_tokens_1h,
        SUM(cache_write_tokens)::BIGINT AS cache_write_tokens_1h,
        SUM(CASE WHEN input_tokens IS NOT NULL
                 THEN GREATEST(input_tokens - COALESCE(cache_read_tokens, 0), 0) END)::BIGINT AS uncached_input_tokens_1h,
        COUNT(*)::BIGINT AS attempts_1h,
        (COUNT(*) FILTER (WHERE status = 'completed'))::BIGINT AS successes_1h,
        (SUM(output_tokens) FILTER (WHERE status = 'completed' AND output_tokens >= 0))::BIGINT AS successful_output_tokens_1h,
        (COUNT(duration_ms) FILTER (WHERE status = 'completed' AND duration_ms > 0))::BIGINT AS duration_samples,
        (SUM(duration_ms) FILTER (WHERE status = 'completed' AND duration_ms > 0))::BIGINT AS successful_upstream_ms_1h,
        (COUNT(*) FILTER (WHERE status = 'completed' AND COALESCE(first_token_ms, duration_ms) > 0))::BIGINT AS first_token_samples,
        (SUM(COALESCE(first_token_ms, duration_ms)) FILTER (WHERE status = 'completed' AND COALESCE(first_token_ms, duration_ms) > 0))::BIGINT AS successful_first_token_ms_1h,
        (SUM(audio_duration_ms) FILTER (WHERE status = 'completed'))::BIGINT AS successful_audio_duration_ms_1h,
        NULL::DOUBLE PRECISION AS cost_input,
        NULL::DOUBLE PRECISION AS cost_output,
        NULL::DOUBLE PRECISION AS cost_cache_read,
        NULL::DOUBLE PRECISION AS cost_cache_write
             FROM target_attempt_observations
             WHERE partition_day = ANY($1::date[])
               AND started_at >= now() - interval '1 hour'
               AND upstream_model <> ''
               AND (
                   (backend_kind = 'provider' AND provider_id IS NOT NULL AND provider_id <> '')
                   OR (backend_kind = 'worker' AND worker_id IS NOT NULL AND worker_id <> '' AND engine_id IS NOT NULL AND engine_id <> '')
               )
             GROUP BY backend_kind, provider_id, worker_id, engine_id, upstream_model";

// Display buckets start at the selected boundary and retain the final partial bucket.
#[tokio::test]
#[ignore = "pg18"]
async fn route_scheduling_ignores_missing_metric_samples() -> anyhow::Result<()> {
    use sqlx::Row;
    let isolated = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let result=async {
        let mut tx=isolated.pool().primary().begin().await?;
        sqlx::raw_sql("CREATE TEMP TABLE target_attempt_observations ON COMMIT DROP AS SELECT * FROM public.target_attempt_observations WITH NO DATA;
        INSERT INTO target_attempt_observations(partition_day,backend_kind,provider_id,upstream_model,status,started_at,output_tokens,duration_ms,first_token_ms)
        VALUES (current_date,'provider','p','m','completed',now(),30,1000,250), (current_date,'provider','p','m','completed',now(),NULL,NULL,NULL)").execute(&mut *tx).await?;
        let days: Vec<chrono::NaiveDate>=sqlx::query_scalar("SELECT current_date").fetch_all(&mut *tx).await?;
        let row=sqlx::query(ROUTE_SCHEDULING_SQL).bind(days).persistent(false).fetch_one(&mut *tx).await?;
        for (column,value) in [("successes_1h",2i64),("successful_output_tokens_1h",30),("successful_upstream_ms_1h",1000),("successful_first_token_ms_1h",250),("duration_samples",1),("first_token_samples",1)]{
            assert_eq!(row.try_get::<i64,_>(column)?,value);
        }
        tx.rollback().await?;
        Ok(())
    }.await;
    isolated.cleanup().await?;
    result
}

fn display_bucket_ms(start: i64, end: i64, requested: i64) -> i64 {
    let span = i128::from(end) - i128::from(start);
    let minimum = ((span + 511) / 512).max(i128::from(requested));
    (((minimum + i128::from(BASE_BUCKET_MS) - 1) / i128::from(BASE_BUCKET_MS))
        * i128::from(BASE_BUCKET_MS)) as i64
}

#[async_trait]
impl UsageStatsStore for Pg18DomainStore {
    async fn route_scheduling_snapshot(&self) -> RouteSchedulingUsage {
        self.route_snapshot
            .get_or_refresh(|| {
                let pool = self.pool.primary().clone();
                async move {
                    let mut tx = pool
                        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
                        .await?;
                    let days: Vec<chrono::NaiveDate> = sqlx::query_scalar(ROUTE_SCHEDULING_DAYS)
                        .fetch_all(&mut *tx)
                        .await?;
                    let rows = sqlx::query_as::<_, crate::router::TargetSchedulingSnapshot>(
                        ROUTE_SCHEDULING_SQL,
                    )
                    .bind(days)
                    .persistent(false)
                    .fetch_all(&mut *tx)
                    .await?;
                    tx.commit().await?;
                    Ok(rows)
                }
            })
            .await
    }

    async fn stats_overview(
        &self,
        window: StatsWindow,
        filter: StatsFilter,
    ) -> anyhow::Result<StatsOverview> {
        window.validate()?;
        filter.validate()?;
        let start_at = window.start_at;
        let end_at = window.end_at;
        if let Some((request_columns, scope)) = filtered_columns(&filter, "total_requests") {
            let identities = filter_identities(&filter);
            return Ok(sqlx::query_as::<_, StatsOverview>(sqlx::AssertSqlSafe(format!(
                "SELECT {request_columns},
       {STATS_TOKEN_AND_RATE_COLUMNS},
       {MONEY_TOTALS_COLUMNS} FROM usage_rollups_15m WHERE scope = '{scope}' AND identity = ANY($3::text[]) AND bucket_start >= coalesce(to_timestamp($1::bigint / 1000.0), '-infinity') AND bucket_start < coalesce(to_timestamp($2::bigint / 1000.0), 'infinity')"
            )))
            .bind(start_at)
            .bind(end_at)
            .bind(identities)
            .fetch_one(self.pool.primary())
            .await?);
        }
        Ok(sqlx::query_as::<_, StatsOverview>(sqlx::AssertSqlSafe(format!(
            "SELECT (COALESCE(SUM(request_count), 0))::BIGINT AS total_requests,
       (COALESCE(SUM(terminal_request_count), 0))::BIGINT AS terminal_request_count,
       (COALESCE(SUM(failed_request_count), 0))::BIGINT AS failed_request_count,
       (COALESCE(SUM(recovered_request_count), 0))::BIGINT AS recovered_request_count,
       (COALESCE(SUM(recovery_known_request_count), 0))::BIGINT AS recovery_known_request_count,
       (COALESCE(SUM(upstream_request_count), 0))::BIGINT AS upstream_request_count,
       (COALESCE(SUM(upstream_error_count), 0))::BIGINT AS upstream_error_count,
       {STATS_TOKEN_AND_RATE_COLUMNS},
       {MONEY_TOTALS_COLUMNS} FROM usage_rollups_15m WHERE scope = 'global' AND bucket_start >= coalesce(to_timestamp($1::bigint / 1000.0), '-infinity') AND bucket_start < coalesce(to_timestamp($2::bigint / 1000.0), 'infinity')")),
        )
        .bind(start_at)
        .bind(end_at)
        .fetch_one(self.pool.primary())
        .await?)
    }

    async fn stats_series(
        &self,
        window: StatsWindow,
        filter: StatsFilter,
        bucket_ms: i64,
    ) -> anyhow::Result<Vec<StatsSeries>> {
        window.validate()?;
        filter.validate()?;
        if bucket_ms < BASE_BUCKET_MS || bucket_ms % BASE_BUCKET_MS != 0 {
            return Err(
                StatsQueryError("bucket must be a positive multiple of 900 seconds").into(),
            );
        }
        let (start, end) = match (window.start_at, window.end_at) {
            (Some(start), Some(end)) => (start, end),
            _ => {
                let (start, end): (Option<i64>, Option<i64>) = match filtered_scope(&filter) {
                    None => sqlx::query_as(
                        "SELECT (extract(epoch FROM MIN(bucket_start))*1000)::bigint, (extract(epoch FROM MAX(bucket_start))*1000)::bigint FROM usage_rollups_15m WHERE scope = 'global'",
                    )
                    .fetch_one(self.pool.primary())
                    .await?,
                    Some(scope) => {
                        let identities = filter_identities(&filter);
                        let sql = format!(
                            "SELECT (extract(epoch FROM MIN(bucket_start))*1000)::bigint, (extract(epoch FROM MAX(bucket_start))*1000)::bigint FROM usage_rollups_15m WHERE scope = '{scope}' AND identity = ANY($1::text[])"
                        );
                        sqlx::query_as(sqlx::AssertSqlSafe(sql))
                            .bind(identities)
                            .fetch_one(self.pool.primary())
                            .await?
                    }
                };
                let (Some(start), Some(end)) = (start, end) else {
                    return Ok(Vec::new());
                };
                (start, end.saturating_add(BASE_BUCKET_MS))
            }
        };
        let bucket_ms = display_bucket_ms(start, end, bucket_ms);
        let (sql, identities) = match filtered_columns(&filter, "request_count") {
            None => (
                format!(
                    "SELECT ((extract(epoch FROM bucket_start)*1000)::bigint - $4) / $3 * $3 + $4 AS bucket_start, $3 AS bucket_ms, (COALESCE(SUM(request_count), 0))::BIGINT AS request_count,
       (COALESCE(SUM(terminal_request_count), 0))::BIGINT AS terminal_request_count,
       (COALESCE(SUM(failed_request_count), 0))::BIGINT AS failed_request_count,
       (COALESCE(SUM(recovered_request_count), 0))::BIGINT AS recovered_request_count,
       (COALESCE(SUM(recovery_known_request_count), 0))::BIGINT AS recovery_known_request_count,
       (COALESCE(SUM(upstream_request_count), 0))::BIGINT AS upstream_request_count,
       (COALESCE(SUM(upstream_error_count), 0))::BIGINT AS upstream_error_count,
       {STATS_TOKEN_AND_RATE_COLUMNS},
       {MONEY_TOTALS_COLUMNS} FROM usage_rollups_15m WHERE scope = 'global' AND bucket_start >= coalesce(to_timestamp($1::bigint / 1000.0), '-infinity') AND bucket_start < coalesce(to_timestamp($2::bigint / 1000.0), 'infinity') GROUP BY ((extract(epoch FROM bucket_start)*1000)::bigint - $4) / $3 * $3 + $4 ORDER BY bucket_start"
                ),
                None,
            ),
            Some((request_columns, scope)) => (
                format!(
                    "SELECT ((extract(epoch FROM bucket_start)*1000)::bigint - $4) / $3 * $3 + $4 AS bucket_start, $3 AS bucket_ms, {request_columns},
       {STATS_TOKEN_AND_RATE_COLUMNS},
       {MONEY_TOTALS_COLUMNS} FROM usage_rollups_15m WHERE scope = '{scope}' AND identity = ANY($5::text[]) AND bucket_start >= coalesce(to_timestamp($1::bigint / 1000.0), '-infinity') AND bucket_start < coalesce(to_timestamp($2::bigint / 1000.0), 'infinity') GROUP BY ((extract(epoch FROM bucket_start)*1000)::bigint - $4) / $3 * $3 + $4 ORDER BY bucket_start"
                ),
                Some(filter_identities(&filter)),
            ),
        };
        let mut query = sqlx::query_as::<_, StatsSeries>(sqlx::AssertSqlSafe(sql))
            .bind(start)
            .bind(end)
            .bind(bucket_ms)
            .bind(start);
        if let Some(identities) = identities {
            query = query.bind(identities);
        }
        Ok(query.fetch_all(self.pool.primary()).await?)
    }

    async fn stats_by_model(
        &self,
        window: StatsWindow,
        filter: StatsFilter,
    ) -> anyhow::Result<Vec<ModelStats>> {
        window.validate()?;
        filter.validate()?;
        let start_at = window.start_at;
        let end_at = window.end_at;
        if let Some(scope) = filtered_scope(&filter) {
            let identities = filter_identities(&filter);
            return Ok(sqlx::query_as::<_, ModelStats>(sqlx::AssertSqlSafe(format!(
                "SELECT NULLIF(b.model_key, '') AS model_id,
       COALESCE(MAX(NULLIF(b.label, b.model_key)), b.model_key) AS model,
       NOT EXISTS (SELECT 1 FROM models live WHERE live.id = b.model_key) AS deleted,
       (COALESCE(SUM(b.request_count), 0))::BIGINT AS request_count,
       CASE WHEN SUM(b.input_tokens_known) > 0 THEN (SUM(b.input_tokens_sum))::BIGINT END AS total_input_tokens,
       CASE WHEN SUM(b.output_tokens_known) > 0 THEN (SUM(b.output_tokens_sum))::BIGINT END AS total_output_tokens,
       CASE WHEN SUM(b.cache_read_tokens_known) > 0 THEN (SUM(b.cache_read_tokens_sum))::BIGINT END AS total_cache_read_tokens,
       CASE WHEN SUM(b.cache_write_tokens_known) > 0 THEN (SUM(b.cache_write_tokens_sum))::BIGINT END AS total_cache_write_tokens,
       NULL::BIGINT AS total_reasoning_tokens,
       NULL::FLOAT8 AS avg_duration_ms,
       0::BIGINT AS image_count,
       0::BIGINT AS input_characters,
       0::BIGINT AS audio_duration_ms,
       0::BIGINT AS audio_duration_known_count,
       0::BIGINT AS cost_custom_nanos,
       0::BIGINT AS cost_usd_unconverted_nanos,
       0::BIGINT AS cost_known_count,
       0::BIGINT AS cost_unknown_count,
       0::BIGINT AS payg_cost_custom_nanos,
       0::BIGINT AS payg_cost_usd_unconverted_nanos,
       0::BIGINT AS payg_cost_known_count,
       0::BIGINT AS payg_cost_unknown_count,
       0::BIGINT AS billing_custom_nanos,
       0::BIGINT AS billing_usd_unconverted_nanos,
       0::BIGINT AS billing_charged_count,
       0::BIGINT AS billing_unknown_count
FROM model_rollups_15m b
WHERE b.filter_scope = '{scope}'
  AND b.filter_id = ANY($3::text[])
  AND b.model_kind = 'route'
  AND b.bucket_start >= coalesce(to_timestamp($1::bigint / 1000.0), '-infinity')
  AND b.bucket_start < coalesce(to_timestamp($2::bigint / 1000.0), 'infinity')
GROUP BY b.model_key
ORDER BY request_count DESC, b.model_key"
            )))
            .bind(start_at)
            .bind(end_at)
            .bind(identities)
            .fetch_all(self.pool.primary())
            .await?);
        }
        Ok(sqlx::query_as::<_, ModelStats>(sqlx::AssertSqlSafe(format!(
            "SELECT entity_id AS model_id, COALESCE(MAX(NULLIF(label, identity)), identity) AS model, NOT EXISTS (SELECT 1 FROM models live WHERE live.id = b.entity_id) AS deleted, (COALESCE(SUM(request_count), 0))::BIGINT AS request_count,
       CASE WHEN SUM(input_tokens_known) > 0 THEN (SUM(input_tokens_sum))::BIGINT END AS total_input_tokens,
       CASE WHEN SUM(output_tokens_known) > 0 THEN (SUM(output_tokens_sum))::BIGINT END AS total_output_tokens,
       CASE WHEN SUM(cache_read_tokens_known) > 0 THEN (SUM(cache_read_tokens_sum))::BIGINT END AS total_cache_read_tokens,
       CASE WHEN SUM(cache_write_tokens_known) > 0 THEN (SUM(cache_write_tokens_sum))::BIGINT END AS total_cache_write_tokens,
       CASE WHEN SUM(reasoning_tokens_known) > 0 THEN (SUM(reasoning_tokens_sum))::BIGINT END AS total_reasoning_tokens,
       SUM(duration_ms_sum)::FLOAT8 / NULLIF(SUM(duration_ms_count), 0) AS avg_duration_ms,
       {PHYSICAL_METRICS_COLUMNS},
       {MONEY_TOTALS_COLUMNS} FROM usage_rollups_15m b WHERE scope = 'model' AND bucket_start >= coalesce(to_timestamp($1::bigint / 1000.0), '-infinity') AND bucket_start < coalesce(to_timestamp($2::bigint / 1000.0), 'infinity') GROUP BY identity, entity_id ORDER BY request_count DESC, identity")),
        )
        .bind(start_at)
        .bind(end_at)
        .fetch_all(self.pool.primary())
        .await?)
    }

    async fn stats_upstream_models(
        &self,
        window: StatsWindow,
        filter: StatsFilter,
    ) -> anyhow::Result<Vec<crate::db::models::UpstreamModelBreakdownRow>> {
        window.validate()?;
        filter.validate()?;
        let start_at = window.start_at;
        let end_at = window.end_at;
        if let Some(scope) = filtered_scope(&filter) {
            let identities = filter_identities(&filter);
            return Ok(
                sqlx::query_as::<_, crate::db::models::UpstreamModelBreakdownRow>(
                    sqlx::AssertSqlSafe(format!(
                        "SELECT provider_id,
       model_key AS upstream_model,
       (COALESCE(SUM(request_count), 0))::BIGINT AS request_count,
       CASE WHEN SUM(input_tokens_known) > 0 THEN (SUM(input_tokens_sum))::BIGINT END AS total_input_tokens,
       CASE WHEN SUM(output_tokens_known) > 0 THEN (SUM(output_tokens_sum))::BIGINT END AS total_output_tokens,
       CASE WHEN SUM(cache_read_tokens_known) > 0 THEN (SUM(cache_read_tokens_sum))::BIGINT END AS total_cache_read_tokens,
       CASE WHEN SUM(cache_write_tokens_known) > 0 THEN (SUM(cache_write_tokens_sum))::BIGINT END AS total_cache_write_tokens
FROM model_rollups_15m
WHERE filter_scope = '{scope}'
  AND filter_id = ANY($3::text[])
  AND model_kind = 'upstream'
  AND bucket_start >= coalesce(to_timestamp($1::bigint / 1000.0), '-infinity')
  AND bucket_start < coalesce(to_timestamp($2::bigint / 1000.0), 'infinity')
GROUP BY provider_id, model_key
ORDER BY request_count DESC, provider_id, model_key"
                    )),
                )
                .bind(start_at)
                .bind(end_at)
                .bind(identities)
                .fetch_all(self.pool.primary())
                .await?,
            );
        }
        Ok(
            sqlx::query_as::<_, crate::db::models::UpstreamModelBreakdownRow>(
                "SELECT provider_id,
       model_key AS upstream_model,
       (COALESCE(SUM(request_count), 0))::BIGINT AS request_count,
       CASE WHEN SUM(input_tokens_known) > 0 THEN (SUM(input_tokens_sum))::BIGINT END AS total_input_tokens,
       CASE WHEN SUM(output_tokens_known) > 0 THEN (SUM(output_tokens_sum))::BIGINT END AS total_output_tokens,
       CASE WHEN SUM(cache_read_tokens_known) > 0 THEN (SUM(cache_read_tokens_sum))::BIGINT END AS total_cache_read_tokens,
       CASE WHEN SUM(cache_write_tokens_known) > 0 THEN (SUM(cache_write_tokens_sum))::BIGINT END AS total_cache_write_tokens
FROM model_rollups_15m
WHERE filter_scope IN ('provider', 'worker')
  AND model_kind = 'upstream'
  AND bucket_start >= coalesce(to_timestamp($1::bigint / 1000.0), '-infinity')
  AND bucket_start < coalesce(to_timestamp($2::bigint / 1000.0), 'infinity')
GROUP BY provider_id, model_key
ORDER BY request_count DESC, provider_id, model_key",
            )
            .bind(start_at)
            .bind(end_at)
            .fetch_all(self.pool.primary())
            .await?,
        )
    }

    async fn stats_by_provider(&self, window: StatsWindow) -> anyhow::Result<Vec<ProviderStats>> {
        window.validate()?;
        let start_at = window.start_at;
        let end_at = window.end_at;
        Ok(sqlx::query_as::<_, ProviderStats>(sqlx::AssertSqlSafe(format!(
            "SELECT entity_id AS provider_id, MAX(label) AS provider, NOT EXISTS (SELECT 1 FROM providers live WHERE live.id = b.entity_id) AS deleted, (COALESCE(SUM(upstream_request_count), 0))::BIGINT AS upstream_request_count,
       (COALESCE(SUM(upstream_error_count), 0))::BIGINT AS upstream_error_count,
       SUM(duration_ms_sum)::FLOAT8 / NULLIF(SUM(duration_ms_count), 0) AS avg_duration_ms,
       CASE WHEN (SUM(successful_attempt_count) - SUM(tps_excluded_attempt_count)) > 0 AND SUM(successful_output_known_count) = (SUM(successful_attempt_count) - SUM(tps_excluded_attempt_count)) AND SUM(successful_duration_known_count) = (SUM(successful_attempt_count) - SUM(tps_excluded_attempt_count)) AND SUM(successful_duration_sum) > 0 THEN SUM(successful_output_sum)::FLOAT8 * 1000.0 / SUM(successful_duration_sum) END AS avg_output_tps,
       {MONEY_TOTALS_COLUMNS} FROM usage_rollups_15m b WHERE scope = 'provider' AND bucket_start >= coalesce(to_timestamp($1::bigint / 1000.0), '-infinity') AND bucket_start < coalesce(to_timestamp($2::bigint / 1000.0), 'infinity') GROUP BY identity, entity_id ORDER BY upstream_request_count DESC, identity")),
        )
        .bind(start_at)
        .bind(end_at)
        .fetch_all(self.pool.primary())
        .await?)
    }

    async fn stats_by_worker(&self, window: StatsWindow) -> anyhow::Result<Vec<WorkerStats>> {
        window.validate()?;
        let start_at = window.start_at;
        let end_at = window.end_at;
        Ok(sqlx::query_as::<_, WorkerStats>(sqlx::AssertSqlSafe(format!(
            "SELECT entity_id AS worker_id, MAX(label) AS worker_name, NOT EXISTS (SELECT 1 FROM workers live WHERE live.id = b.entity_id) AS deleted, (COALESCE(SUM(upstream_request_count), 0))::BIGINT AS upstream_request_count,
       (COALESCE(SUM(upstream_error_count), 0))::BIGINT AS upstream_error_count,
       SUM(duration_ms_sum)::FLOAT8 / NULLIF(SUM(duration_ms_count), 0) AS avg_duration_ms,
       CASE WHEN (SUM(successful_attempt_count) - SUM(tps_excluded_attempt_count)) > 0 AND SUM(successful_output_known_count) = (SUM(successful_attempt_count) - SUM(tps_excluded_attempt_count)) AND SUM(successful_duration_known_count) = (SUM(successful_attempt_count) - SUM(tps_excluded_attempt_count)) AND SUM(successful_duration_sum) > 0 THEN SUM(successful_output_sum)::FLOAT8 * 1000.0 / SUM(successful_duration_sum) END AS avg_output_tps,
       {PHYSICAL_METRICS_COLUMNS},
       {MONEY_TOTALS_COLUMNS} FROM usage_rollups_15m b WHERE scope = 'worker' AND bucket_start >= coalesce(to_timestamp($1::bigint / 1000.0), '-infinity') AND bucket_start < coalesce(to_timestamp($2::bigint / 1000.0), 'infinity') GROUP BY identity, entity_id ORDER BY upstream_request_count DESC, identity")),
        )
        .bind(start_at)
        .bind(end_at)
        .fetch_all(self.pool.primary())
        .await?)
    }

    async fn stats_by_api_key(
        &self,
        window: StatsWindow,
        project_id: Option<&str>,
    ) -> anyhow::Result<Vec<ApiKeyStats>> {
        window.validate()?;
        let start_at = window.start_at;
        let end_at = window.end_at;
        let scope = project_id.map(|id| format!("project_api_key:{id}"));
        let query = sqlx::query_as::<_, ApiKeyStats>(sqlx::AssertSqlSafe(format!(
            "SELECT COALESCE(entity_id, '') AS api_key_id, MAX(label) AS api_key_name, COALESCE(MAX(b.owner_user_id), (SELECT o.owner_user_id FROM usage_rollups_15m o WHERE o.scope='api_key' AND o.identity=b.identity AND o.owner_user_id IS NOT NULL LIMIT 1)) AS owner_user_id, NOT EXISTS (SELECT 1 FROM api_keys live WHERE live.id = b.entity_id) AS deleted, (COALESCE(SUM(request_count), 0))::BIGINT AS request_count,
       CASE WHEN SUM(input_tokens_known) > 0 THEN (SUM(input_tokens_sum))::BIGINT END AS total_input_tokens,
       CASE WHEN SUM(output_tokens_known) > 0 THEN (SUM(output_tokens_sum))::BIGINT END AS total_output_tokens,
       CASE WHEN SUM(cache_read_tokens_known) > 0 THEN (SUM(cache_read_tokens_sum))::BIGINT END AS cache_read_tokens,
       CASE WHEN SUM(cache_write_tokens_known) > 0 THEN (SUM(cache_write_tokens_sum))::BIGINT END AS cache_write_tokens,
       CASE WHEN SUM(reasoning_tokens_known) > 0 THEN (SUM(reasoning_tokens_sum))::BIGINT END AS reasoning_tokens,
       floor(extract(epoch FROM MAX(last_used_at))*1000)::bigint AS last_used_at,
       {MONEY_TOTALS_COLUMNS} FROM usage_rollups_15m b WHERE scope = $3 AND bucket_start >= coalesce(to_timestamp($1::bigint / 1000.0), '-infinity') AND bucket_start < coalesce(to_timestamp($2::bigint / 1000.0), 'infinity') GROUP BY identity, entity_id ORDER BY request_count DESC, identity")),
        )
        .bind(start_at)
        .bind(end_at)
        .bind(scope.as_deref().unwrap_or("api_key"));
        Ok(query.fetch_all(self.pool.primary()).await?)
    }

    async fn stats_by_source(
        &self,
        window: crate::db::models::StatsWindow,
        project_id: Option<&str>,
    ) -> anyhow::Result<Vec<crate::db::models::UsageSourceStats>> {
        window.validate()?;
        let key = project_id.map(|id| format!("project_api_key:{id}"));
        let cli = project_id.map(|id| format!("project_cli:{id}"));
        Ok(
            sqlx::query_as(sqlx::AssertSqlSafe(format!("WITH sources AS (
        SELECT b.*, CASE WHEN b.scope=$4 THEN 'cli'
            WHEN coalesce(b.owner_user_id,o.owner_user_id) IS NOT NULL THEN 'personal_key' ELSE 'shared_key' END AS usage_source,
            CASE WHEN b.scope=$4 THEN b.entity_id ELSE coalesce(b.owner_user_id,o.owner_user_id) END AS source_owner
        FROM usage_rollups_15m b LEFT JOIN usage_rollups_15m o ON b.scope=$3 AND o.scope='api_key'
          AND o.identity=b.identity AND o.bucket_start=b.bucket_start
        WHERE b.bucket_start >= coalesce(to_timestamp($1::bigint / 1000.0), '-infinity') AND b.bucket_start < coalesce(to_timestamp($2::bigint / 1000.0), 'infinity') AND b.scope IN ($3,$4) AND b.entity_id <> ''
    ) SELECT usage_source, source_owner AS owner_user_id, SUM(request_count)::bigint AS request_count,
        CASE WHEN SUM(input_tokens_known)>0 THEN SUM(input_tokens_sum)::bigint END AS total_input_tokens,
        CASE WHEN SUM(output_tokens_known)>0 THEN SUM(output_tokens_sum)::bigint END AS total_output_tokens,
        {MONEY_TOTALS_COLUMNS} FROM sources GROUP BY usage_source, source_owner ORDER BY usage_source, source_owner")))
            .bind(window.start_at)
            .bind(window.end_at)
            .bind(key.as_deref().unwrap_or("api_key"))
            .bind(cli.as_deref().unwrap_or("cli"))
            .fetch_all(self.pool.primary())
            .await?,
        )
    }

    async fn stats_by_project(&self, window: StatsWindow) -> anyhow::Result<Vec<ProjectStats>> {
        window.validate()?;
        let hourly = crate::storage::sql::project_hourly_requests(window, StorageBackend::Postgres)
            .replace("bucket_start", "bucket_ms");
        Ok(sqlx::query_as::<_, ProjectStats>(sqlx::AssertSqlSafe(format!(
            "SELECT COALESCE(entity_id, '') AS project_id,
       COALESCE((SELECT live.name FROM projects live WHERE live.id = b.entity_id), MAX(label)) AS project_name,
       NOT EXISTS (SELECT 1 FROM projects live WHERE live.id = b.entity_id) AS deleted,
       (COALESCE(SUM(request_count), 0))::BIGINT AS request_count,
       {hourly} AS hourly_requests,
       (COALESCE(SUM(terminal_request_count), 0))::BIGINT AS terminal_request_count,
       (COALESCE(SUM(failed_request_count), 0))::BIGINT AS failed_request_count,
       (COALESCE(SUM(recovered_request_count), 0))::BIGINT AS recovered_request_count,
       (COALESCE(SUM(recovery_known_request_count), 0))::BIGINT AS recovery_known_request_count,
       (COALESCE(SUM(upstream_request_count), 0))::BIGINT AS upstream_request_count,
       (COALESCE(SUM(upstream_error_count), 0))::BIGINT AS upstream_error_count,
       CASE WHEN SUM(input_tokens_known) > 0 THEN (SUM(input_tokens_sum))::BIGINT END AS total_input_tokens,
       CASE WHEN SUM(output_tokens_known) > 0 THEN (SUM(output_tokens_sum))::BIGINT END AS total_output_tokens,
       CASE WHEN SUM(cache_read_tokens_known) > 0 THEN (SUM(cache_read_tokens_sum))::BIGINT END AS cache_read_tokens,
       CASE WHEN SUM(cache_write_tokens_known) > 0 THEN (SUM(cache_write_tokens_sum))::BIGINT END AS cache_write_tokens,
       CASE WHEN SUM(reasoning_tokens_known) > 0 THEN (SUM(reasoning_tokens_sum))::BIGINT END AS reasoning_tokens,
       floor(extract(epoch FROM MAX(last_used_at))*1000)::bigint AS last_used_at,
       {MONEY_TOTALS_COLUMNS}
FROM (SELECT u.*, (extract(epoch FROM u.bucket_start)*1000)::bigint AS bucket_ms FROM usage_rollups_15m u) b
WHERE scope = 'project'
  AND bucket_start >= coalesce(to_timestamp($1::bigint / 1000.0), '-infinity')
  AND bucket_start < coalesce(to_timestamp($2::bigint / 1000.0), 'infinity')
GROUP BY identity, entity_id
ORDER BY request_count DESC, identity")),
        )
        .bind(window.start_at)
        .bind(window.end_at)
        .fetch_all(self.pool.primary())
        .await?)
    }
}
