pub mod config;
#[allow(unused_imports)]
pub(crate) use stravia_observation::recovery;
pub(super) mod routes;
pub(super) mod worker_telemetry;

// 重置前的单次复核与清除事务使用同一条件。
macro_rules! allowance_credentials_current {
    () => {
        "EXISTS (
        SELECT 1 FROM providers p LEFT JOIN provider_oauth_credentials o ON o.provider_id = p.id
        WHERE p.id = $1 AND p.revision = $2 AND p.is_enabled AND p.credential_status = 'ok'
          AND o.status_version IS NOT DISTINCT FROM $3
          AND o.connection_id IS NOT DISTINCT FROM $4
          AND ((p.auth_mode = 'oauth' AND o.status = 'connected')
            OR (p.auth_mode <> 'oauth' AND o.provider_id IS NULL))
    )"
    };
}

pub(super) const ALLOWANCE_CREDENTIALS_CURRENT: &str =
    concat!("SELECT ", allowance_credentials_current!());

/// 调用方须在写事务内锁住 Provider 和 OAuth 行（SQLite 使用 begin_write）。
pub(super) const RESUME_MODEL_ALLOWANCE: &str = concat!(
    "DELETE FROM provider_model_allowance_suspensions WHERE provider_id = $1 AND ",
    allowance_credentials_current!(),
    " AND observed_at_micros <= $5"
);

use std::sync::LazyLock;

use super::traits::StorageBackend;
use crate::db::models::StatsWindow;

/// SQL 错误正文可能含绑定值、连接串或历史内容，仅记录驱动分类与结构化故障码。
pub(crate) fn warn_sql_error(operation: &'static str, error: &sqlx::Error) {
    let sqlstate = error.as_database_error().and_then(|db| db.code());
    let (kind, io) = match error {
        sqlx::Error::Database(_) => ("database", None),
        sqlx::Error::PoolTimedOut => ("pool_timeout", None),
        sqlx::Error::PoolClosed => ("pool_closed", None),
        sqlx::Error::Io(io) => ("io", Some(io)),
        sqlx::Error::Tls(_) => ("tls", None),
        sqlx::Error::Protocol(_) => ("protocol", None),
        sqlx::Error::Decode(_) | sqlx::Error::ColumnDecode { .. } => ("decode", None),
        _ => ("other", None),
    };
    tracing::warn!(
        operation,
        error = kind,
        sqlstate = sqlstate.as_deref().map(tracing::field::display),
        io_kind = io.map(|e| tracing::field::debug(e.kind())),
        os_error = io.and_then(std::io::Error::raw_os_error),
        "SQL operation failed"
    );
}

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
