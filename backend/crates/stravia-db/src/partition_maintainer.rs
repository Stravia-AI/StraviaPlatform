//! PostgreSQL 18 声明式范围分区探测、滚动预建与无锁并发卸载辅助模块。
//!
//! 严格遵循 D3 与 §6.7 工程要点：
//! - 全部 17 张社区版分区表与 3 张专业版分区表严禁定义 `DEFAULT` 分区；
//! - `CREATE TABLE child PARTITION OF parent` 在 PG 18 中不会继承父表列级 `attstattarget`，
//!   因此滚动预建新分区后自动按 `PartitionSpec::skewed_columns` 补发 `SET STATISTICS 1000`
//!   （CE 表与 EE `ee_wallet_ledger` 等扩展表共用同一可扩展规格声明，不再硬编码）；
//! - 卸载过期子分区在自动提交（非事务）语句中按严格逆向 FK 顺序执行 `DETACH PARTITION ... CONCURRENTLY`
//!   （`CE_DAILY_DETACH_ORDER` / `CE_MONTHLY_DETACH_ORDER`）；
//! - 若历史卸载中途崩溃遗留 `pg_inherits.inhdetachpending = true` 半卸载子表，PR-1.2 后台调度器
//!   应调用 [`PartitionMaintainer::list_pending_detach_partitions`] 与
//!   [`PartitionMaintainer::finalize_pending_detach`] 执行 `DETACH PARTITION ... FINALIZE` 善后。

use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Utc};
use sqlx::{PgPool, Row};
use sqlx_pg as sqlx;
use stravia_runtime_contract::db::DbError;
use stravia_runtime_contract::schema_extension::{
    PartitionGranularity, PartitionSpec, PartitionTimeUnit,
};

use crate::baseline::validate_sql_identifier;
use crate::extension_tx::map_sqlx_error;

const INTERACTION_OBSERVATIONS_SKEWED_COLS: &[&str] = &["project_id", "principal"];
const TARGET_ATTEMPT_OBSERVATIONS_SKEWED_COLS: &[&str] = &["provider_id", "upstream_model"];
const BILLING_ENTRIES_SKEWED_COLS: &[&str] = &["tenant_id", "project_id", "api_key_id"];
const AUDIT_EVENTS_SKEWED_COLS: &[&str] = &["tenant_id", "project_id", "action"];

/// 社区版 12 张按日共分区表名清单（`PARTITION BY RANGE (partition_day)`）。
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

/// 社区版 12 张按日共分区完整规格（含高倾斜列统计目标声明，供 `ensure_daily_partitions` 消费）。
pub const CE_DAILY_PARTITION_SPECS: &[PartitionSpec] = &[
    PartitionSpec::daily("interaction_observations", "partition_day", 7, Some(30), "")
        .with_skewed_columns(INTERACTION_OBSERVATIONS_SKEWED_COLS),
    PartitionSpec::daily(
        "inference_run_observations",
        "partition_day",
        7,
        Some(30),
        "",
    ),
    PartitionSpec::daily("model_turn_observations", "partition_day", 7, Some(30), ""),
    PartitionSpec::daily(
        "target_attempt_observations",
        "partition_day",
        7,
        Some(30),
        "",
    )
    .with_skewed_columns(TARGET_ATTEMPT_OBSERVATIONS_SKEWED_COLS),
    PartitionSpec::daily(
        "rejected_request_observations",
        "partition_day",
        7,
        Some(30),
        "",
    ),
    PartitionSpec::daily("observation_events", "partition_day", 7, Some(30), ""),
    PartitionSpec::daily(
        "observation_event_contents",
        "partition_day",
        7,
        Some(30),
        "",
    ),
    PartitionSpec::daily(
        "observation_ephemeral_refs",
        "partition_day",
        7,
        Some(30),
        "",
    ),
    PartitionSpec::daily("observation_tail_sources", "partition_day", 7, Some(30), ""),
    PartitionSpec::daily(
        "credential_mapping_reuses",
        "partition_day",
        7,
        Some(30),
        "",
    ),
    PartitionSpec::daily(
        "history_search_interactions",
        "partition_day",
        7,
        Some(30),
        "",
    ),
    PartitionSpec::daily("history_search_segments", "partition_day", 7, Some(30), ""),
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

/// 社区版 5 张按月分区表规格（含 `[RESERVED]` 统一操作记录 `audit_events` 与高倾斜列声明）。
pub const CE_MONTHLY_PARTITION_TABLES: &[PartitionSpec] = &[
    PartitionSpec::monthly(
        "billing_entries",
        "charged_at",
        PartitionTimeUnit::Timestamptz,
        2,
        None,
        "",
    )
    .with_skewed_columns(BILLING_ENTRIES_SKEWED_COLS),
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
    )
    .with_skewed_columns(AUDIT_EVENTS_SKEWED_COLS),
];

/// 社区版 5 张按月分区表的逆向 FK 安全卸载顺序：
/// `worker_telemetry_gpu_buckets` 存在复合外键指向 `worker_telemetry_buckets`，必须先于父表卸载。
pub const CE_MONTHLY_DETACH_ORDER: &[&str] = &[
    "worker_telemetry_gpu_buckets",
    "worker_telemetry_buckets",
    "provider_allowance_samples",
    "billing_entries",
    "audit_events",
];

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

    /// 列出因上一次 `DETACH PARTITION CONCURRENTLY` 中断而处于 `inhdetachpending = true` 的半卸载子表。
    ///
    /// PR-1.2 定时巡检调度器在每轮维护前应扫描该列表并调用 [`Self::finalize_pending_detach`] 善后。
    pub async fn list_pending_detach_partitions(
        &self,
        parent_table: &str,
    ) -> Result<Vec<String>, DbError> {
        validate_sql_identifier("parent_table", parent_table)?;
        let rows = sqlx::query(
            "SELECT c.relname \
             FROM pg_inherits i \
             JOIN pg_class p ON p.oid = i.inhparent \
             JOIN pg_class c ON c.oid = i.inhrelid \
             JOIN pg_namespace n ON n.oid = p.relnamespace \
             WHERE p.relname = $1 \
               AND n.nspname = current_schema() \
               AND i.inhdetachpending \
             ORDER BY c.relname ASC",
        )
        .bind(parent_table)
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx_error)?;

        let mut pending = Vec::with_capacity(rows.len());
        for row in rows {
            pending.push(
                row.try_get::<String, _>("relname")
                    .map_err(map_sqlx_error)?,
            );
        }
        Ok(pending)
    }

    /// 恢复被中断的半卸载分区（`ALTER TABLE <parent> DETACH PARTITION <child> FINALIZE`）。
    pub async fn finalize_pending_detach(
        &self,
        parent_table: &str,
        child_table: &str,
    ) -> Result<(), DbError> {
        validate_sql_identifier("parent_table", parent_table)?;
        validate_sql_identifier("child_table", child_table)?;
        let sql = format!("ALTER TABLE {parent_table} DETACH PARTITION {child_table} FINALIZE");
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&self.pool)
            .await
            .map_err(map_sqlx_error)?;
        Ok(())
    }

    /// 按 [`PartitionSpec`] 为指定按日分区父表幂等预建 `[from_day, to_day]`（含两端）UTC 子分区，
    /// 应用 `spec.storage_params` 并对 `spec.skewed_columns` 补发 `SET STATISTICS 1000`。
    pub async fn ensure_daily_partitions(
        &self,
        spec: &PartitionSpec,
        from_day: NaiveDate,
        to_day: NaiveDate,
    ) -> Result<Vec<String>, DbError> {
        if spec.granularity != PartitionGranularity::Daily {
            return Err(DbError::Other(format!(
                "partition spec '{}' is not daily",
                spec.parent_table
            )));
        }
        validate_sql_identifier("parent_table", spec.parent_table)?;
        validate_storage_params(spec.storage_params)?;
        validate_skewed_columns(spec.skewed_columns)?;

        if from_day > to_day {
            return Ok(Vec::new());
        }

        let with_clause = if spec.storage_params.trim().is_empty() {
            String::new()
        } else {
            format!(" WITH ({})", spec.storage_params.trim())
        };

        let mut ensured = Vec::new();
        let mut cursor = from_day;
        while cursor <= to_day {
            let next_day = cursor
                .succ_opt()
                .ok_or_else(|| DbError::Other(format!("date overflow after {cursor}")))?;
            let child = format!("{}_p{}", spec.parent_table, cursor.format("%Y%m%d"));
            validate_sql_identifier("child_partition", &child)?;

            let ddl = format!(
                "CREATE TABLE IF NOT EXISTS {child} PARTITION OF {} \
                 FOR VALUES FROM ('{}') TO ('{}'){with_clause}",
                spec.parent_table,
                cursor.format("%Y-%m-%d"),
                next_day.format("%Y-%m-%d")
            );
            // parent_table / child / storage_params 已通过严格白名单校验，日期来自 NaiveDate 格式化。
            sqlx::raw_sql(sqlx::AssertSqlSafe(ddl))
                .execute(&self.pool)
                .await
                .map_err(map_sqlx_error)?;

            self.apply_skewed_statistics(&child, spec.skewed_columns)
                .await?;
            ensured.push(child);
            cursor = next_day;
        }
        Ok(ensured)
    }

    /// 按 [`PartitionSpec`] 为指定按月分区父表幂等预建 `[当月, 当月 + lookahead_units]` 子分区，
    /// 并对 `spec.skewed_columns` 补发 `SET STATISTICS 1000`（支持 CE 与 EE 扩展表自定义）。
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
        validate_skewed_columns(spec.skewed_columns)?;

        let mut ensured = Vec::new();
        for offset in 0..=spec.lookahead_units {
            let (start_y, start_m) = add_months(base_utc.year(), base_utc.month(), offset)?;
            let (end_y, end_m) = add_months(start_y, start_m, 1)?;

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

            self.apply_skewed_statistics(&child, spec.skewed_columns)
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
        child_table: &str,
        skewed_columns: &[&str],
    ) -> Result<(), DbError> {
        for col in skewed_columns {
            validate_sql_identifier("skewed_column", col)?;
            let sql = format!("ALTER TABLE {child_table} ALTER COLUMN {col} SET STATISTICS 1000");
            sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                .execute(&self.pool)
                .await
                .map_err(map_sqlx_error)?;
        }
        Ok(())
    }
}

fn validate_skewed_columns(cols: &[&str]) -> Result<(), DbError> {
    for col in cols {
        validate_sql_identifier("skewed_column", col)?;
    }
    Ok(())
}

fn add_months(year: i32, month_1_based: u32, delta_months: u32) -> Result<(i32, u32), DbError> {
    if !(1..=12).contains(&month_1_based) {
        return Err(DbError::Other(format!(
            "invalid month_1_based: {month_1_based}"
        )));
    }
    let total = i64::from(year)
        .checked_mul(12)
        .and_then(|v| v.checked_add(i64::from(month_1_based - 1)))
        .and_then(|v| v.checked_add(i64::from(delta_months)))
        .ok_or_else(|| DbError::Other("month arithmetic overflow".to_owned()))?;
    let new_year = i32::try_from(total.div_euclid(12))
        .map_err(|_| DbError::Other("year arithmetic overflow".to_owned()))?;
    let new_month = (total.rem_euclid(12) as u32) + 1;
    Ok((new_year, new_month))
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
    fn daily_and_monthly_detach_orders_respect_foreign_key_topology() {
        assert_eq!(CE_DAILY_PARTITION_TABLES.len(), 12);
        assert_eq!(CE_DAILY_PARTITION_SPECS.len(), 12);
        assert_eq!(CE_DAILY_DETACH_ORDER.len(), 12);
        assert_eq!(CE_MONTHLY_PARTITION_TABLES.len(), 5);
        assert_eq!(CE_MONTHLY_DETACH_ORDER.len(), 5);

        for (tbl, spec) in CE_DAILY_PARTITION_TABLES
            .iter()
            .zip(CE_DAILY_PARTITION_SPECS.iter())
        {
            assert_eq!(*tbl, spec.parent_table);
            assert!(
                CE_DAILY_DETACH_ORDER.contains(tbl),
                "missing daily table {tbl} in detach order"
            );
        }

        let gpu_pos = CE_MONTHLY_DETACH_ORDER
            .iter()
            .position(|t| *t == "worker_telemetry_gpu_buckets")
            .expect("gpu_buckets");
        let buckets_pos = CE_MONTHLY_DETACH_ORDER
            .iter()
            .position(|t| *t == "worker_telemetry_buckets")
            .expect("buckets");
        assert!(
            gpu_pos < buckets_pos,
            "worker_telemetry_gpu_buckets must be detached before worker_telemetry_buckets"
        );
        for spec in CE_MONTHLY_PARTITION_TABLES {
            assert!(
                CE_MONTHLY_DETACH_ORDER.contains(&spec.parent_table),
                "missing monthly table {} in detach order",
                spec.parent_table
            );
        }
    }

    #[test]
    fn add_months_rolls_over_year_boundaries_and_guards_overflow() {
        assert_eq!(add_months(2026, 11, 2).expect("rollover"), (2027, 1));
        assert_eq!(add_months(2026, 12, 1).expect("rollover"), (2027, 1));
        assert_eq!(add_months(2026, 1, 0).expect("same"), (2026, 1));
        assert!(add_months(2026, 12, u32::MAX).is_ok());
        assert!(add_months(i32::MAX, 12, 1).is_err());
        assert!(add_months(2026, 0, 1).is_err());
    }
}
