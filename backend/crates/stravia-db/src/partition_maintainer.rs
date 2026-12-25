//! PostgreSQL 18 声明式范围分区探测、滚动预建与无锁并发卸载辅助模块。
//!
//! 严格遵循 D3 与 §6.7 工程要点：
//! - 全部 17 张社区版分区表与 3 张专业版分区表严禁定义 `DEFAULT` 分区；
//! - `CREATE TABLE child PARTITION OF parent` 在 PG 18 中不会继承父表列级 `attstattarget`，
//!   因此滚动预建新分区后自动对高倾斜列补发 `SET STATISTICS 1000`；
//! - 卸载过期子分区在自动提交（非事务）语句中执行 `DETACH PARTITION ... CONCURRENTLY`。

use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Utc};
use sqlx::{PgPool, Row};
use sqlx_pg as sqlx;
use stravia_runtime_contract::db::DbError;
use stravia_runtime_contract::schema_extension::{
    PartitionGranularity, PartitionSpec, PartitionTimeUnit,
};

use crate::baseline::validate_sql_identifier;
use crate::extension_tx::map_sqlx_error;

/// 社区版 12 张按日共分区表（`PARTITION BY RANGE (partition_day)`）。
pub const CE_DAILY_PARTITION_TABLES: &[&str] = &[
    "interaction_observations",
    "inference_run_observations",
    "model_turn_observations",
    "target_attempt_observations",
    "rejected_request_observations",
    "observation_events",
    "observation_event_contents",
    "observation_ephemeral_refs",
    "observation_tail_sources",
    "credential_mapping_reuses",
    "history_search_interactions",
    "history_search_segments",
];

/// 社区版 12 张按日分区表的逆向 FK 安全卸载顺序（子表先于父表卸载，保证 O(1) 分区剪枝零阻塞）。
pub const CE_DAILY_DETACH_ORDER: &[&str] = &[
    "observation_event_contents",
    "observation_events",
    "history_search_segments",
    "history_search_interactions",
    "credential_mapping_reuses",
    "observation_ephemeral_refs",
    "observation_tail_sources",
    "target_attempt_observations",
    "model_turn_observations",
    "inference_run_observations",
    "rejected_request_observations",
    "interaction_observations",
];

/// 社区版 5 张按月分区表（含 `[RESERVED]` 统一操作记录 `audit_events`）。
pub const CE_MONTHLY_PARTITION_TABLES: &[PartitionSpec] = &[
    PartitionSpec::monthly(
        "billing_entries",
        "charged_at",
        PartitionTimeUnit::Timestamptz,
        2,
        None,
        "",
    ),
    PartitionSpec::monthly(
        "provider_allowance_samples",
        "sampled_at",
        PartitionTimeUnit::Timestamptz,
        2,
        Some(6),
        "",
    ),
    PartitionSpec::monthly(
        "worker_telemetry_buckets",
        "bucket_start",
        PartitionTimeUnit::Timestamptz,
        2,
        Some(6),
        "",
    ),
    PartitionSpec::monthly(
        "worker_telemetry_gpu_buckets",
        "bucket_start",
        PartitionTimeUnit::Timestamptz,
        2,
        Some(6),
        "",
    ),
    PartitionSpec::monthly(
        "audit_events",
        "occurred_at",
        PartitionTimeUnit::Timestamptz,
        2,
        None,
        "fillfactor = 100, autovacuum_vacuum_insert_scale_factor = 0.05",
    ),
];

/// 高倾斜列清单（对应 `0001_baseline.sql` Section 10）：新建叶子子分区时补发 `SET STATISTICS 1000`。
fn skewed_columns_for_parent(parent_table: &str) -> &'static [&'static str] {
    match parent_table {
        "interaction_observations" => &["project_id", "principal"],
        "target_attempt_observations" => &["provider_id", "upstream_model"],
        "billing_entries" => &["tenant_id", "project_id", "api_key_id"],
        "audit_events" => &["tenant_id", "project_id", "action"],
        _ => &[],
    }
}

/// 声明式分区探测与滚动预建/卸载维护器（PR-1.2 将接入后台定时巡检调度）。
#[derive(Clone)]
pub struct PartitionMaintainer {
    pool: PgPool,
}

impl PartitionMaintainer {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// 列出指定分区父表当前已挂载的所有叶子子表名（按字典序升序）。
    pub async fn list_child_partitions(&self, parent_table: &str) -> Result<Vec<String>, DbError> {
        validate_sql_identifier("parent_table", parent_table)?;
        let rows = sqlx::query(
            "SELECT c.relname \
             FROM pg_inherits i \
             JOIN pg_class p ON p.oid = i.inhparent \
             JOIN pg_class c ON c.oid = i.inhrelid \
             JOIN pg_namespace n ON n.oid = p.relnamespace \
             WHERE p.relname = $1 \
               AND n.nspname = current_schema() \
             ORDER BY c.relname ASC",
        )
        .bind(parent_table)
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx_error)?;

        let mut children = Vec::with_capacity(rows.len());
        for row in rows {
            let name: String = row.try_get("relname").map_err(map_sqlx_error)?;
            children.push(name);
        }
        Ok(children)
    }

    /// 检查指定父表是否违规挂载了 `DEFAULT` 分区（D3 硬守卫：期望始终返回 `false`）。
    pub async fn has_default_partition(&self, parent_table: &str) -> Result<bool, DbError> {
        validate_sql_identifier("parent_table", parent_table)?;
        let has_default: bool = sqlx::query_scalar(
            "SELECT EXISTS( \
                 SELECT 1 \
                 FROM pg_inherits i \
                 JOIN pg_class p ON p.oid = i.inhparent \
                 JOIN pg_class c ON c.oid = i.inhrelid \
                 JOIN pg_namespace n ON n.oid = p.relnamespace \
                 WHERE p.relname = $1 \
                   AND n.nspname = current_schema() \
                   AND pg_get_expr(c.relpartbound, c.oid) = 'DEFAULT' \
             )",
        )
        .bind(parent_table)
        .fetch_one(&self.pool)
        .await
        .map_err(map_sqlx_error)?;
        Ok(has_default)
    }

    /// 为指定按日分区父表幂等预建 `[from_day, to_day]`（含两端）UTC 子分区，并同步补发倾斜列统计目标。
    pub async fn ensure_daily_partitions(
        &self,
        parent_table: &str,
        from_day: NaiveDate,
        to_day: NaiveDate,
    ) -> Result<Vec<String>, DbError> {
        validate_sql_identifier("parent_table", parent_table)?;
        if from_day > to_day {
            return Ok(Vec::new());
        }

        let mut ensured = Vec::new();
        let mut cursor = from_day;
        while cursor <= to_day {
            let next_day = cursor
                .succ_opt()
                .ok_or_else(|| DbError::Other(format!("date overflow after {cursor}")))?;
            let child = format!("{parent_table}_p{}", cursor.format("%Y%m%d"));
            validate_sql_identifier("child_partition", &child)?;

            let ddl = format!(
                "CREATE TABLE IF NOT EXISTS {child} PARTITION OF {parent_table} \
                 FOR VALUES FROM ('{}') TO ('{}')",
                cursor.format("%Y-%m-%d"),
                next_day.format("%Y-%m-%d")
            );
            // parent_table / child 已通过 validate_sql_identifier 校验，日期来自 NaiveDate 格式化。
            sqlx::raw_sql(sqlx::AssertSqlSafe(ddl))
                .execute(&self.pool)
                .await
                .map_err(map_sqlx_error)?;

            self.apply_skewed_statistics(parent_table, &child).await?;
            ensured.push(child);
            cursor = next_day;
        }
        Ok(ensured)
    }

    /// 按 [`PartitionSpec`] 为指定按月分区父表幂等预建 `[当月, 当月 + lookahead_units]` 子分区。
    pub async fn ensure_monthly_partitions(
        &self,
        spec: &PartitionSpec,
        base_utc: DateTime<Utc>,
    ) -> Result<Vec<String>, DbError> {
        if spec.granularity != PartitionGranularity::Monthly {
            return Err(DbError::Other(format!(
                "partition spec '{}' is not monthly",
                spec.parent_table
            )));
        }
        validate_sql_identifier("parent_table", spec.parent_table)?;
        validate_storage_params(spec.storage_params)?;

        let mut ensured = Vec::new();
        for offset in 0..=spec.lookahead_units {
            let (start_y, start_m) = add_months(base_utc.year(), base_utc.month(), offset);
            let (end_y, end_m) = add_months(start_y, start_m, 1);

            let start_dt = Utc
                .with_ymd_and_hms(start_y, start_m, 1, 0, 0, 0)
                .single()
                .ok_or_else(|| DbError::Other(format!("invalid UTC month {start_y}-{start_m}")))?;
            let end_dt = Utc
                .with_ymd_and_hms(end_y, end_m, 1, 0, 0, 0)
                .single()
                .ok_or_else(|| DbError::Other(format!("invalid UTC month {end_y}-{end_m}")))?;

            let child = format!("{}_p{:04}{:02}", spec.parent_table, start_y, start_m);
            validate_sql_identifier("child_partition", &child)?;

            let with_clause = if spec.storage_params.trim().is_empty() {
                String::new()
            } else {
                format!(" WITH ({})", spec.storage_params.trim())
            };

            let ddl = match spec.unit {
                PartitionTimeUnit::Timestamptz => format!(
                    "CREATE TABLE IF NOT EXISTS {child} PARTITION OF {} \
                     FOR VALUES FROM ('{}') TO ('{}'){with_clause}",
                    spec.parent_table,
                    start_dt.to_rfc3339(),
                    end_dt.to_rfc3339(),
                ),
                PartitionTimeUnit::EpochMillis => format!(
                    "CREATE TABLE IF NOT EXISTS {child} PARTITION OF {} \
                     FOR VALUES FROM ({}) TO ({}){with_clause}",
                    spec.parent_table,
                    start_dt.timestamp_millis(),
                    end_dt.timestamp_millis(),
                ),
                PartitionTimeUnit::Date => format!(
                    "CREATE TABLE IF NOT EXISTS {child} PARTITION OF {} \
                     FOR VALUES FROM ('{:04}-{:02}-01') TO ('{:04}-{:02}-01'){with_clause}",
                    spec.parent_table, start_y, start_m, end_y, end_m,
                ),
            };

            // parent_table / child / storage_params 均已通过严格白名单校验。
            sqlx::raw_sql(sqlx::AssertSqlSafe(ddl))
                .execute(&self.pool)
                .await
                .map_err(map_sqlx_error)?;

            self.apply_skewed_statistics(spec.parent_table, &child)
                .await?;
            ensured.push(child);
        }

        Ok(ensured)
    }

    /// 在自动提交（非事务）语句中执行无锁 `DETACH PARTITION ... CONCURRENTLY` 并删除子表。
    pub async fn detach_and_drop_partition_concurrently(
        &self,
        parent_table: &str,
        child_table: &str,
    ) -> Result<(), DbError> {
        validate_sql_identifier("parent_table", parent_table)?;
        validate_sql_identifier("child_table", child_table)?;

        let detach_sql =
            format!("ALTER TABLE {parent_table} DETACH PARTITION {child_table} CONCURRENTLY");
        sqlx::raw_sql(sqlx::AssertSqlSafe(detach_sql))
            .execute(&self.pool)
            .await
            .map_err(map_sqlx_error)?;

        let drop_sql = format!("DROP TABLE IF EXISTS {child_table}");
        sqlx::raw_sql(sqlx::AssertSqlSafe(drop_sql))
            .execute(&self.pool)
            .await
            .map_err(map_sqlx_error)?;

        Ok(())
    }

    async fn apply_skewed_statistics(
        &self,
        parent_table: &str,
        child_table: &str,
    ) -> Result<(), DbError> {
        for col in skewed_columns_for_parent(parent_table) {
            let sql = format!("ALTER TABLE {child_table} ALTER COLUMN {col} SET STATISTICS 1000");
            sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                .execute(&self.pool)
                .await
                .map_err(map_sqlx_error)?;
        }
        Ok(())
    }
}

fn add_months(year: i32, month_1_based: u32, delta_months: u32) -> (i32, u32) {
    let zero_based = (month_1_based - 1) + delta_months;
    let new_year = year + i32::try_from(zero_based / 12).unwrap_or(0);
    let new_month = (zero_based % 12) + 1;
    (new_year, new_month)
}

fn validate_storage_params(params: &str) -> Result<(), DbError> {
    if params.trim().is_empty() {
        return Ok(());
    }
    if !params
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'=' | b',' | b'.' | b' '))
    {
        return Err(DbError::Other(format!(
            "invalid partition storage_params: '{params}'"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daily_detach_order_covers_all_12_daily_tables() {
        assert_eq!(CE_DAILY_PARTITION_TABLES.len(), 12);
        assert_eq!(CE_DAILY_DETACH_ORDER.len(), 12);
        assert_eq!(CE_MONTHLY_PARTITION_TABLES.len(), 5);
        for tbl in CE_DAILY_PARTITION_TABLES {
            assert!(
                CE_DAILY_DETACH_ORDER.contains(tbl),
                "missing daily table {tbl} in detach order"
            );
        }
    }

    #[test]
    fn add_months_rolls_over_year_boundaries() {
        assert_eq!(add_months(2026, 11, 2), (2027, 1));
        assert_eq!(add_months(2026, 12, 1), (2027, 1));
        assert_eq!(add_months(2026, 1, 0), (2026, 1));
    }
}
