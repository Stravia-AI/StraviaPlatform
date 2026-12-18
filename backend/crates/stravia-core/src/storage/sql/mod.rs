pub mod config;
#[allow(unused_imports)]
pub(crate) use stravia_observation::recovery;
pub(super) mod routes;
pub(super) mod worker_telemetry;

use std::sync::LazyLock;

use super::traits::StorageBackend;
use crate::db::models::StatsWindow;

/// CLI 桶只用用户作为实体；Key 桶按不可变所有者（含删除记录）分组。无身份历史桶不归入共享 Key。
pub(super) fn usage_sources(money: &str) -> String {
    format!("WITH source_buckets AS (
        SELECT b.*, CASE WHEN b.scope = $4 THEN 'cli'
            WHEN o.owner_user_id IS NOT NULL THEN 'personal_key' ELSE 'shared_key' END AS usage_source,
            CASE WHEN b.scope = $4 THEN b.entity_id ELSE o.owner_user_id END AS owner_user_id
        FROM stats_usage_buckets b
        LEFT JOIN personal_key_owners o ON b.scope = $3 AND o.api_key_id = b.entity_id
        WHERE b.bucket_start >= $1 AND b.bucket_start < $2 AND b.scope IN ($3,$4) AND b.entity_id <> ''
    ) SELECT usage_source, owner_user_id, CAST(SUM(request_count) AS BIGINT) AS request_count,
        CASE WHEN SUM(input_tokens_known) > 0 THEN CAST(SUM(input_tokens_sum) AS BIGINT) END AS total_input_tokens,
        CASE WHEN SUM(output_tokens_known) > 0 THEN CAST(SUM(output_tokens_sum) AS BIGINT) END AS total_output_tokens,
        {money} FROM source_buckets GROUP BY usage_source, owner_user_id ORDER BY usage_source, owner_user_id")
}

/// 总量与小时分布在同一条聚合查询内读取，避免并发写入导致两者不一致。
pub(super) fn project_hourly_requests(
    window: StatsWindow,
    backend: StorageBackend,
) -> &'static str {
    const HOUR_MS: i64 = 3_600_000;
    fn aggregate(array: &str, start: &str) -> String {
        use std::fmt::Write;

        let mut sql = format!("{array}(");
        for hour in 0..24 {
            if hour > 0 {
                sql.push(',');
            }
            let _ = write!(
                sql,
                "COALESCE(SUM(request_count) FILTER (WHERE (bucket_start - {start}) / {HOUR_MS} = {hour}), 0)"
            );
        }
        sql.push(')');
        sql
    }
    static SQLITE: LazyLock<String> = LazyLock::new(|| aggregate("json_array", "?1"));
    static POSTGRES: LazyLock<String> =
        LazyLock::new(|| aggregate("json_build_array", "$1::BIGINT"));

    let day = matches!((window.start_at, window.end_at), (Some(start), Some(end)) if end - start == 24 * HOUR_MS);
    match (backend, day) {
        (StorageBackend::Sqlite, true) => &SQLITE,
        (StorageBackend::Postgres, true) => &POSTGRES,
        (StorageBackend::Sqlite, false) => "NULL",
        (StorageBackend::Postgres, false) => "NULL::json",
    }
}
