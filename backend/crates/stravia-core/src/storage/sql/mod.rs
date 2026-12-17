pub mod config;
#[allow(unused_imports)]
pub(crate) use stravia_observation::recovery;
pub(super) mod routes;
pub(super) mod worker_telemetry;

use std::sync::LazyLock;

use super::traits::StorageBackend;
use crate::db::models::StatsWindow;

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
