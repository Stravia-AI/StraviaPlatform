//! PostgreSQL 18 声明式范围分区探测、滚动预建、GIN pending list 清理与原子卸载维护器。
//!
//! 严格遵循 D3、§6.3 与 §6.7 工程要点：
//! - 社区版和专业版分区表严禁定义 `DEFAULT` 分区；
//! - `CREATE TABLE child PARTITION OF parent` 在 PG 18 中不会继承父表列级 `attstattarget`，
//!   因此新建子分区后自动按 `PartitionSpec::skewed_columns` 补发 `SET STATISTICS 1000` 并 `ANALYZE`
//!   （CE 表与 EE `ee_wallet_ledger` 等扩展表共用同一可扩展规格声明，不再硬编码）；
//! - 按逆向 FK 顺序卸载并删除分区，日表整族原子删除，采样和遥测月表并发卸载
//!   （`CE_DAILY_DETACH_ORDER` / `CE_MONTHLY_DETACH_ORDER`，支持注入专业版扩展顺序）；
//! - 后台运行器 [`PartitionMaintainer::run_until_shutdown`] 每轮巡检前先检查 `pg_inherits.inhdetachpending`
//!   并对半卸载子表执行 `DETACH PARTITION ... FINALIZE` 善后；同时通过 `pg_inherits` 枚举叶子子分区的
//!   真实 GIN 索引执行 `SELECT gin_clean_pending_list($1::regclass)`（严禁对分区父表虚拟索引调用）；
//! - 多副本环境下结合 [`ReplicaLease`] 确定性主选举与 detached 连接非阻塞咨询锁双重保障单活执行 DDL。

mod drop_day;

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Datelike, Duration as ChronoDuration, NaiveDate, Utc};
use sqlx::{Connection, PgPool, Row};
use sqlx_pg as sqlx;
use stravia_runtime_contract::db::DbError;
use stravia_runtime_contract::replica_lease::{ReplicaInfo, ReplicaLease};
use stravia_runtime_contract::schema_extension::{
    PartitionGranularity, PartitionSpec, PartitionTimeUnit,
};
use tokio::sync::watch;

use crate::baseline::validate_sql_identifier;
use crate::extension_tx::map_sqlx_error;
use crate::pool::DbPool;

/// 分区维护器交接窗口防脑裂的非阻塞咨询锁键（ASCII `"STRAVPAR"`）。
pub const PARTITION_MAINTAINER_ADVISORY_LOCK_KEY: i64 = 0x5354_5241_5650_4152;

const INTERACTION_OBSERVATIONS_SKEWED_COLS: &[&str] = &["project_id", "principal"];
const TARGET_ATTEMPT_OBSERVATIONS_SKEWED_COLS: &[&str] = &["provider_id", "upstream_model"];
const BILLING_ENTRIES_SKEWED_COLS: &[&str] = &["tenant_id", "project_id", "api_key_id"];
const AUDIT_EVENTS_SKEWED_COLS: &[&str] = &["tenant_id", "project_id", "action"];

/// 社区版 11 张按日共分区表名清单（`PARTITION BY RANGE (partition_day)`）。
pub const CE_DAILY_PARTITION_TABLES: &[&str] = &[
    "interaction_observations",
    "inference_run_observations",
    "model_turn_observations",
    "target_attempt_observations",
    "rejected_request_observations",
    "observation_events",
    "observation_ephemeral_refs",
    "observation_tail_sources",
    "credential_mapping_reuses",
    "history_search_interactions",
    "history_search_segments",
];

/// 社区版 11 张按日共分区完整规格（含高倾斜列统计目标声明，供 `ensure_daily_partitions` 消费）。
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
    PartitionSpec::daily(
        "observation_events",
        "partition_day",
        7,
        Some(30),
        "fillfactor=95, autovacuum_vacuum_insert_scale_factor=0.05",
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

/// 社区版 11 张按日分区表的逆向 FK 安全卸载顺序（子表先于父表卸载）。
pub const CE_DAILY_DETACH_ORDER: &[&str] = &[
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

const ROLLUP_STORAGE: &str =
    "fillfactor = 75, autovacuum_vacuum_scale_factor = 0.02, autovacuum_vacuum_threshold = 50";

/// 社区版月表：两张采样、两张遥测保留六个月，账单、审计和两张汇总永久保留。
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
        "provider_allowance_samples_v2",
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
    PartitionSpec::monthly(
        "usage_rollups_15m",
        "bucket_start",
        PartitionTimeUnit::Timestamptz,
        2,
        None,
        ROLLUP_STORAGE,
    )
    .with_skewed_columns(&["tenant_id", "owner_user_id"]),
    PartitionSpec::monthly(
        "model_rollups_15m",
        "bucket_start",
        PartitionTimeUnit::Timestamptz,
        2,
        None,
        ROLLUP_STORAGE,
    ),
];

/// 社区版可卸载月表的逆向 FK 安全卸载顺序：
/// `worker_telemetry_gpu_buckets` 存在复合外键指向 `worker_telemetry_buckets`，必须先于父表卸载。
pub const CE_MONTHLY_DETACH_ORDER: &[&str] = &[
    "worker_telemetry_gpu_buckets",
    "worker_telemetry_buckets",
    "provider_allowance_samples_v2",
    "provider_allowance_samples",
];

/// 社区版带有复合 GIN 索引、需定期清理 pending list 的分区父表清单（§6.3）。
pub const CE_GIN_PARTITION_TABLES: &[&str] =
    &["history_search_interactions", "history_search_segments"];

/// GIN pending list 叶子索引清理结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GinPendingCleanupReport {
    /// 已遍历/清理的叶子子分区真实 GIN 索引列表（带 schema 限定名）。
    pub cleaned_indexes: Vec<String>,
    /// `gin_clean_pending_list` 累计释放的 pending list 页数。
    pub total_pages_freed: u64,
}

/// 分区维护编排计划（默认涵盖全部社区版分区表，支持注入专业版扩展规格、卸载顺序与 `dry_run`）。
#[derive(Debug, Clone)]
pub struct PartitionMaintenancePlan {
    pub daily_specs: Vec<PartitionSpec>,
    pub monthly_specs: Vec<PartitionSpec>,
    /// 只控制步骤 4，步骤 1 始终按逆拓扑恢复半卸载。
    pub detach_expired_daily: bool,
    pub daily_detach_order: Vec<&'static str>,
    pub monthly_detach_order: Vec<&'static str>,
    pub gin_parent_tables: Vec<&'static str>,
    /// 为 `true` 时仅演练并汇总计划执行的创建/卸载/清理清单，不执行任何 DDL 或清理函数。
    pub dry_run: bool,
}

impl Default for PartitionMaintenancePlan {
    fn default() -> Self {
        Self::ce_default()
    }
}

impl PartitionMaintenancePlan {
    /// 构造覆盖社区版全部分区表与 2 张复合 GIN 分区父表的默认维护计划。
    pub fn ce_default() -> Self {
        Self {
            daily_specs: CE_DAILY_PARTITION_SPECS.to_vec(),
            monthly_specs: CE_MONTHLY_PARTITION_TABLES.to_vec(),
            detach_expired_daily: true,
            daily_detach_order: CE_DAILY_DETACH_ORDER.to_vec(),
            monthly_detach_order: CE_MONTHLY_DETACH_ORDER.to_vec(),
            gin_parent_tables: CE_GIN_PARTITION_TABLES.to_vec(),
            dry_run: false,
        }
    }

    /// 构造空白维护计划（适合测试或仅维护指定扩展子集）。
    pub fn empty() -> Self {
        Self {
            daily_specs: Vec::new(),
            monthly_specs: Vec::new(),
            detach_expired_daily: true,
            daily_detach_order: Vec::new(),
            monthly_detach_order: Vec::new(),
            gin_parent_tables: Vec::new(),
            dry_run: false,
        }
    }

    /// 追加扩展分区规格（例如专业版 `HostSchemaExtension::managed_partitions()`），按粒度自动归类。
    pub fn with_extra_specs(mut self, specs: &[PartitionSpec]) -> Self {
        for spec in specs {
            match spec.granularity {
                PartitionGranularity::Daily => {
                    if !self
                        .daily_specs
                        .iter()
                        .any(|s| s.parent_table == spec.parent_table)
                    {
                        self.daily_specs.push(*spec);
                    }
                    if !self.daily_detach_order.contains(&spec.parent_table) {
                        self.daily_detach_order.push(spec.parent_table);
                    }
                }
                PartitionGranularity::Monthly => {
                    if !self
                        .monthly_specs
                        .iter()
                        .any(|s| s.parent_table == spec.parent_table)
                    {
                        self.monthly_specs.push(*spec);
                    }
                    if !self.monthly_detach_order.contains(&spec.parent_table) {
                        self.monthly_detach_order.push(spec.parent_table);
                    }
                }
            }
        }
        self
    }

    /// 将传入的日分区表按给定顺序去重并追加至 `daily_detach_order` 末尾（不改变已有前列顺序）。
    ///
    /// 若扩展子表存在指向社区版父表的外键、必须先于父表卸载，请改用 [`Self::with_prepended_daily_detach_order`]。
    pub fn with_extra_daily_detach_order(mut self, order: &[&'static str]) -> Self {
        for table in order {
            self.daily_detach_order.retain(|existing| existing != table);
            self.daily_detach_order.push(*table);
        }
        self
    }

    /// 将传入的日分区表按给定顺序去重并前置至 `daily_detach_order` 开头（确保外键子表先于社区版父表卸载）。
    pub fn with_prepended_daily_detach_order(mut self, order: &[&'static str]) -> Self {
        for table in order.iter().rev() {
            self.daily_detach_order.retain(|existing| existing != table);
            self.daily_detach_order.insert(0, *table);
        }
        self
    }

    /// 将传入的月分区表按给定顺序去重并追加至 `monthly_detach_order` 末尾（例如专业版独立子表先于其专业版父表卸载）。
    ///
    /// 若扩展子表存在指向社区版父表的外键、必须先于社区版父表卸载，请改用 [`Self::with_prepended_monthly_detach_order`]。
    pub fn with_extra_monthly_detach_order(mut self, order: &[&'static str]) -> Self {
        for table in order {
            self.monthly_detach_order
                .retain(|existing| existing != table);
            self.monthly_detach_order.push(*table);
        }
        self
    }

    /// 将传入的月分区表按给定顺序去重并前置至 `monthly_detach_order` 开头（确保外键子表先于社区版父表卸载）。
    pub fn with_prepended_monthly_detach_order(mut self, order: &[&'static str]) -> Self {
        for table in order.iter().rev() {
            self.monthly_detach_order
                .retain(|existing| existing != table);
            self.monthly_detach_order.insert(0, *table);
        }
        self
    }

    /// 追加需要定期清理叶子 GIN pending list 的分区父表。
    pub fn with_extra_gin_parent_tables(mut self, tables: &[&'static str]) -> Self {
        for table in tables {
            if !self.gin_parent_tables.contains(table) {
                self.gin_parent_tables.push(*table);
            }
        }
        self
    }

    /// 切换 `dry_run` 演练模式。
    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }
}

/// 后台分区维护运行器配置。
#[derive(Debug, Clone)]
pub struct PartitionMaintainerConfig {
    /// 全量分区预建、过期卸载与 pending-detach 善后的巡检周期（生产推荐 1 小时）。
    pub interval: Duration,
    /// 可选更高频的 GIN pending list 清理周期（生产推荐 1–5 分钟；`None` 时仅随主周期清理）。
    pub gin_clean_interval: Option<Duration>,
    /// 启动后是否立即执行首轮巡检（默认 `true`）。
    pub run_immediately: bool,
    /// 维护计划（含社区版/专业版分区规格、卸载顺序与 `dry_run` 标志）。
    pub plan: PartitionMaintenancePlan,
}

impl Default for PartitionMaintainerConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(3600),
            gin_clean_interval: Some(Duration::from_secs(300)),
            run_immediately: true,
            plan: PartitionMaintenancePlan::ce_default(),
        }
    }
}

impl PartitionMaintainerConfig {
    pub fn new(interval: Duration, plan: PartitionMaintenancePlan) -> Self {
        Self {
            interval,
            gin_clean_interval: None,
            run_immediately: true,
            plan,
        }
    }

    pub fn with_gin_clean_interval(mut self, interval: Option<Duration>) -> Self {
        self.gin_clean_interval = interval;
        self
    }

    pub fn with_run_immediately(mut self, run_immediately: bool) -> Self {
        self.run_immediately = run_immediately;
        self
    }
}

/// 单轮分区维护执行报告。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PartitionMaintenanceReport {
    pub dry_run: bool,
    /// 本轮善后完成的半卸载子表（`parent.child` 或 `child` 名称）。
    pub finalized_detaches: Vec<String>,
    /// 本轮预建窗口内目标子分区列表（`dry_run = true` 与实跑保持完全一致的窗口目标集）。
    pub ensured_partitions: Vec<String>,
    /// 本轮卸载（或 `dry_run` 计划卸载）的过期子分区名称（按实际卸载顺序）。
    pub detached_partitions: Vec<String>,
    /// 本轮叶子 GIN 索引 pending list 清理报告。
    pub gin_cleanup: GinPendingCleanupReport,
}

/// 多副本单活维护尝试结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaderRunOutcome {
    /// 当前副本为主持有者且成功获取维护锁，已完成本轮维护。
    Executed(PartitionMaintenanceReport),
    /// 当前副本并非活跃副本中的主持有者，跳过本轮 DDL。
    SkippedNotLeader { leader_id: Option<String> },
    /// 租约交接窗口内其他副本仍持有数据库咨询锁，跳过本轮避免双活冲突。
    SkippedLockBusy,
}

/// 后台运行器退出时的累计运行统计。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PartitionRunnerSummary {
    pub executed_cycles: u64,
    pub skipped_not_leader: u64,
    pub skipped_lock_busy: u64,
    pub gin_only_cycles: u64,
    pub error_count: u64,
    pub last_report: Option<PartitionMaintenanceReport>,
}

/// 声明式分区探测、滚动预建、GIN 清理、原子卸载与多副本后台运行维护器。
#[derive(Clone)]
pub struct PartitionMaintainer {
    pool: PgPool,
}

impl DbPool {
    /// 会话级咨询锁与分区 DDL 必须通过直连通道执行。
    pub fn partition_maintainer(&self) -> PartitionMaintainer {
        PartitionMaintainer {
            pool: self.direct().clone(),
        }
    }
}

impl PartitionMaintainer {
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
               AND NOT i.inhdetachpending \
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
    pub async fn list_pending_detach_partitions(
        &self,
        parent_table: &str,
    ) -> Result<Vec<String>, DbError> {
        let mut conn = self.pool.acquire().await.map_err(map_sqlx_error)?;
        Self::pending_on_connection(&mut conn, parent_table).await
    }

    async fn pending_on_connection(
        conn: &mut sqlx::PgConnection,
        parent: &str,
    ) -> Result<Vec<String>, DbError> {
        validate_sql_identifier("parent_table", parent)?;
        sqlx::query_scalar(
            "SELECT c.relname::text FROM pg_inherits i
            JOIN pg_class p ON p.oid=i.inhparent JOIN pg_class c ON c.oid=i.inhrelid
            WHERE p.relname=$1 AND p.relnamespace=quote_ident(current_schema())::regnamespace
              AND i.inhdetachpending ORDER BY c.relname",
        )
        .bind(parent)
        .fetch_all(conn)
        .await
        .map_err(map_sqlx_error)
    }

    /// 恢复被中断的半卸载分区（`ALTER TABLE <parent> DETACH PARTITION <child> FINALIZE`）。
    pub async fn finalize_pending_detach(
        &self,
        parent_table: &str,
        child_table: &str,
    ) -> Result<(), DbError> {
        validate_sql_identifier("parent_table", parent_table)?;
        validate_sql_identifier("child_table", child_table)?;
        self.guard_detach(parent_table, child_table).await?;
        let mut sql = format!(
            "LOCK TABLE ONLY {parent_table}, {child_table} IN ACCESS EXCLUSIVE MODE NOWAIT;"
        );
        drop_day::append_cleanup(&mut sql, parent_table, child_table, None);
        sql.push_str(&format!(
            "ALTER TABLE {parent_table} DETACH PARTITION {child_table} FINALIZE;"
        ));
        if matches!(
            parent_table,
            "interaction_observations" | "observation_events"
        ) {
            sql.push_str(&format!(
                "DROP TRIGGER IF EXISTS observation_projection ON {child_table};"
            ));
        }
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&self.pool)
            .await
            .map_err(map_sqlx_error)?;
        Ok(())
    }

    /// 维护器恢复遗留半卸载时必须把 FINALIZE 和 DROP 作为一个事务提交。
    pub async fn finalize_and_drop_partition(
        &self,
        parent_table: &str,
        child_table: &str,
    ) -> Result<(), DbError> {
        self.drop_partition(parent_table, child_table, true).await
    }

    /// 通过 `pg_inherits` 枚举指定分区父表所有活跃**叶子子分区**上的真实 GIN 索引（`relkind = 'i'`）。
    ///
    /// 绝不返回分区父表的虚拟索引（`relkind = 'I'`），避免 PG 18 `gin_clean_pending_list` 报错。
    pub async fn list_leaf_gin_indexes(&self, parent_table: &str) -> Result<Vec<String>, DbError> {
        validate_sql_identifier("parent_table", parent_table)?;
        let rows = sqlx::query(
            "SELECT format('%I.%I', idx_ns.nspname, idx_cls.relname) AS qualified_index \
             FROM pg_inherits inh \
             JOIN pg_class parent_tbl ON parent_tbl.oid = inh.inhparent \
             JOIN pg_namespace parent_ns ON parent_ns.oid = parent_tbl.relnamespace \
             JOIN pg_class leaf_tbl ON leaf_tbl.oid = inh.inhrelid \
             JOIN pg_index idx ON idx.indrelid = leaf_tbl.oid \
             JOIN pg_class idx_cls ON idx_cls.oid = idx.indexrelid \
             JOIN pg_namespace idx_ns ON idx_ns.oid = idx_cls.relnamespace \
             JOIN pg_am am ON am.oid = idx_cls.relam \
             WHERE parent_tbl.relname = $1 \
               AND parent_ns.nspname = current_schema() \
               AND NOT inh.inhdetachpending \
               AND leaf_tbl.relkind = 'r' \
               AND idx_cls.relkind = 'i' \
               AND am.amname = 'gin' \
               AND idx.indisvalid \
               AND idx.indisready \
             ORDER BY idx_cls.relname ASC",
        )
        .bind(parent_table)
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx_error)?;

        let mut indexes = Vec::with_capacity(rows.len());
        for row in rows {
            indexes.push(
                row.try_get::<String, _>("qualified_index")
                    .map_err(map_sqlx_error)?,
            );
        }
        Ok(indexes)
    }

    /// 枚举给定分区父表的全部叶子子分区真实 GIN 索引并执行 `SELECT gin_clean_pending_list($1::regclass)`。
    pub async fn clean_gin_pending_lists(
        &self,
        parent_tables: &[&str],
    ) -> Result<GinPendingCleanupReport, DbError> {
        let mut report = GinPendingCleanupReport::default();
        let mut failure = None;
        for parent in parent_tables {
            let leaf_indexes = match self.list_leaf_gin_indexes(parent).await {
                Ok(indexes) => indexes,
                Err(error) => {
                    tracing::warn!(%parent, %error, "GIN index lookup failed");
                    failure.get_or_insert(error);
                    continue;
                }
            };
            for qualified_index in leaf_indexes {
                let freed: i64 =
                    match sqlx::query_scalar("SELECT gin_clean_pending_list($1::regclass)")
                        .bind(&qualified_index)
                        .fetch_one(&self.pool)
                        .await
                    {
                        Ok(freed) => freed,
                        Err(error) => {
                            tracing::warn!(%qualified_index, %error, "GIN cleanup failed");
                            failure.get_or_insert(map_sqlx_error(error));
                            continue;
                        }
                    };
                report.total_pages_freed = report
                    .total_pages_freed
                    .saturating_add(u64::try_from(freed.max(0)).unwrap_or(0));
                report.cleaned_indexes.push(qualified_index);
            }
        }
        failure.map_or(Ok(report), Err)
    }

    /// 离线导入只建有数据的历史分区。每批单事务，统计采样推迟到数据提交后。
    pub async fn ensure_import_partitions(
        &self,
        spec: &PartitionSpec,
        dates: &[NaiveDate],
    ) -> Result<(), DbError> {
        validate_partition_spec(spec, spec.granularity)?;
        for batch in dates.chunks(16) {
            let mut sql = String::new();
            for &day in batch {
                let (child, ddl) = partition_ddl(spec, day)?;
                sql.push_str(&ddl);
                sql.push(';');
                for col in spec.skewed_columns {
                    sql.push_str(&format!(
                        "ALTER TABLE {child} ALTER COLUMN {col} SET STATISTICS 1000;"
                    ));
                }
            }
            sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                .execute(&self.pool)
                .await
                .map_err(map_sqlx_error)?;
        }
        Ok(())
    }

    /// 按 [`PartitionSpec`] 为指定按日分区父表幂等预建 `[from_day, to_day]`（含两端）UTC 子分区，
    /// 应用 `spec.storage_params`，并对新建或缺失统计目标的子分区补发 `SET STATISTICS 1000` 并 `ANALYZE`。
    pub async fn ensure_daily_partitions(
        &self,
        spec: &PartitionSpec,
        from_day: NaiveDate,
        to_day: NaiveDate,
    ) -> Result<Vec<String>, DbError> {
        validate_partition_spec(spec, PartitionGranularity::Daily)?;

        if from_day > to_day {
            return Ok(Vec::new());
        }

        let mut ensured = Vec::new();
        let mut cursor = from_day;
        while cursor <= to_day {
            let next_day = cursor
                .succ_opt()
                .ok_or_else(|| DbError::Other(format!("date overflow after {cursor}")))?;
            let (child, ddl) = partition_ddl(spec, cursor)?;
            let existed = self.table_exists_in_current_schema(&child).await?;
            // parent_table / child / storage_params 已通过严格白名单校验，日期来自 NaiveDate 格式化。
            sqlx::raw_sql(sqlx::AssertSqlSafe(ddl))
                .execute(&self.pool)
                .await
                .map_err(map_sqlx_error)?;

            // IF NOT EXISTS 也可能输给旧维护器；无论是否新建，都核对同日目标、列序和级联。
            let expected = observation_leaf_constraints(
                spec.parent_table,
                &cursor.format("%Y%m%d").to_string(),
            );
            if !expected.is_empty() {
                let verified: Vec<String> = sqlx::query_scalar(
                    "SELECT pg_get_constraintdef(k.oid) FROM pg_constraint k
                    JOIN pg_inherits i ON i.inhrelid=k.conrelid AND i.inhparent=to_regclass($2)
                    WHERE k.conrelid=to_regclass($1) AND k.contype='f' AND k.conparentid=0
                      AND k.convalidated AND k.conenforced AND NOT i.inhdetachpending",
                )
                .bind(&child)
                .bind(spec.parent_table)
                .fetch_all(&self.pool)
                .await
                .map_err(map_sqlx_error)?;
                for (_, definition) in expected {
                    if !verified.contains(&definition) {
                        return Err(DbError::Other(format!(
                            "missing validated observation FK on {child}: {definition}"
                        )));
                    }
                }
            }
            self.apply_skewed_statistics_and_analyze(&child, spec.skewed_columns, !existed)
                .await?;
            ensured.push(child);
            cursor = next_day;
        }
        Ok(ensured)
    }

    /// 按 [`PartitionSpec`] 为指定按月分区父表幂等预建 `[当月, 当月 + lookahead_units]` 子分区，
    /// 并对新建或缺失统计目标的子分区补发 `SET STATISTICS 1000` 并 `ANALYZE`（支持 CE 与 EE 扩展表）。
    pub async fn ensure_monthly_partitions(
        &self,
        spec: &PartitionSpec,
        base_utc: DateTime<Utc>,
    ) -> Result<Vec<String>, DbError> {
        validate_partition_spec(spec, PartitionGranularity::Monthly)?;

        let mut ensured = Vec::new();
        for offset in 0..=spec.lookahead_units {
            let (start_y, start_m) = add_months(base_utc.year(), base_utc.month(), offset)?;
            let day = NaiveDate::from_ymd_opt(start_y, start_m, 1)
                .ok_or_else(|| DbError::Other(format!("invalid UTC month {start_y}-{start_m}")))?;
            let (child, ddl) = partition_ddl(spec, day)?;
            let existed = self.table_exists_in_current_schema(&child).await?;

            // parent_table / child / storage_params 均已通过严格白名单校验。
            sqlx::raw_sql(sqlx::AssertSqlSafe(ddl))
                .execute(&self.pool)
                .await
                .map_err(map_sqlx_error)?;

            self.apply_skewed_statistics_and_analyze(&child, spec.skewed_columns, !existed)
                .await?;
            ensured.push(child);
        }

        Ok(ensured)
    }

    /// 月表不能在事务块中执行 CONCURRENTLY。先把删除意图绑定到实际叶子 OID，
    /// 以便进程在 DETACH 提交后、DROP 前退出时，巡检仍能发现已脱离继承树的表。
    /// 不按名字猜测孤表，也不覆盖用户注释。半卸载仍走既有 FINALIZE + DROP 事务。
    async fn detach_month(&self, parent: &str, child: &str) -> Result<(), DbError> {
        validate_sql_identifier("child_table", child)?;
        if parse_monthly_partition_ym(parent, child).is_none() {
            return Err(DbError::Other(format!(
                "unknown monthly partition: {child}"
            )));
        }
        let mut tx = self.pool.begin().await.map_err(map_sqlx_error)?;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "LOCK TABLE ONLY {child} IN SHARE UPDATE EXCLUSIVE MODE NOWAIT"
        )))
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        let marker: String = sqlx::query_scalar(
            "SELECT 'stravia:detach:' || c.oid FROM pg_class c
             JOIN pg_inherits i ON c.oid=i.inhrelid
             WHERE c.relnamespace=quote_ident(current_schema())::regnamespace
               AND c.relname=$1 AND i.inhparent=to_regclass($2) AND NOT i.inhdetachpending
               AND coalesce(obj_description(c.oid,'pg_class'),'stravia:detach:' || c.oid)='stravia:detach:' || c.oid"
        ).bind(child).bind(parent).fetch_one(&mut *tx).await.map_err(map_sqlx_error)?;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "COMMENT ON TABLE {child} IS '{marker}'"
        )))
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        tx.commit().await.map_err(map_sqlx_error)?;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "ALTER TABLE {parent} DETACH PARTITION {child} CONCURRENTLY"
        )))
        .execute(&self.pool)
        .await
        .map_err(map_sqlx_error)?;
        self.drop_detached_month(child).await
    }

    async fn drop_detached_month(&self, child: &str) -> Result<(), DbError> {
        validate_sql_identifier("child_table", child)?;
        let mut tx = self.pool.begin().await.map_err(map_sqlx_error)?;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "LOCK TABLE ONLY {child} IN ACCESS EXCLUSIVE MODE NOWAIT"
        )))
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        sqlx::query(
            "SELECT 1 FROM pg_class WHERE oid=to_regclass($1) AND NOT relispartition
                     AND relnamespace=quote_ident(current_schema())::regnamespace
                     AND obj_description(oid,'pg_class')='stravia:detach:' || oid",
        )
        .bind(child)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP TABLE {child}")))
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;
        tx.commit().await.map_err(map_sqlx_error)
    }

    /// 日表保持事务内卸载，采样/遥测月表不阻塞父表读写。
    pub async fn detach_and_drop_partition_concurrently(
        &self,
        parent_table: &str,
        child_table: &str,
    ) -> Result<(), DbError> {
        if CE_MONTHLY_DETACH_ORDER.contains(&parent_table) {
            return self.detach_month(parent_table, child_table).await;
        }
        self.drop_partition(parent_table, child_table, false).await
    }

    // 同时保护正常卸载和崩溃后 FINALIZE；扩展计划不得覆盖财务/审计保留策略。
    async fn guard_detach(&self, parent: &str, child: &str) -> Result<(), DbError> {
        validate_detach_parent(parent)?;
        let Some(day) = parse_daily_partition_date(parent, child) else {
            if CE_DAILY_PARTITION_TABLES.contains(&parent) {
                return Err(DbError::Other(format!("unknown daily partition: {child}")));
            }
            return Ok(());
        };
        self.guard_rollup_day(day).await
    }

    async fn guard_rollup_day(&self, day: NaiveDate) -> Result<(), DbError> {
        // 与 StatsRollupWorker 的 CLAIM 一致；死信独立保留，不永久阻止观测分区回收。
        let pending: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM stats_rollup_outbox
            WHERE NOT dead AND bucket_start >= ($1::date::timestamp AT TIME ZONE 'UTC')
              AND bucket_start < (($1::date + 1)::timestamp AT TIME ZONE 'UTC'))",
        )
        .bind(day)
        .fetch_one(&self.pool)
        .await
        .map_err(map_sqlx_error)?;
        if pending {
            return Err(DbError::Other(format!("pending rollup outbox for {day}")));
        }
        Ok(())
    }

    /// 执行一轮完整的分区维护：
    /// 1. 扫描并善后所有 `inhdetachpending = true` 的半卸载子分区（按逆向 FK 顺序）；
    /// 2. 校验所有受管父表无违规 `DEFAULT` 分区（D3 硬守卫）；
    /// 3. 按日/按月滚动预建未来子分区（新建自动补发 `SET STATISTICS 1000` 并 `ANALYZE`）；
    /// 4. 按 `daily_detach_order` / `monthly_detach_order` 逆向 FK 顺序并发卸载超保留期子分区；
    /// 5. 清理 `gin_parent_tables` 叶子子分区真实 GIN 索引 pending list。
    ///
    /// 当 `plan.dry_run = true` 时，所有步骤仅探测并生成变更计划，不执行任何写库/DDL 操作。
    pub async fn run_maintenance_cycle(
        &self,
        plan: &PartitionMaintenancePlan,
        now: DateTime<Utc>,
    ) -> Result<PartitionMaintenanceReport, DbError> {
        let mut report = PartitionMaintenanceReport {
            dry_run: plan.dry_run,
            ..PartitionMaintenanceReport::default()
        };

        // 0. 无论 dry_run 或实跑，先统一校验全部 PartitionSpec 合法性，杜绝演练通过实跑报错。
        for spec in &plan.daily_specs {
            validate_partition_spec(spec, PartitionGranularity::Daily)?;
        }
        for spec in &plan.monthly_specs {
            validate_partition_spec(spec, PartitionGranularity::Monthly)?;
        }

        // 1. 按逆向 FK 顺序检查并善后半卸载子表（覆盖全部日表、月表与扩展表）。
        let all_parents = collect_ordered_parents(plan);
        let mut failure = None;
        for parent in &all_parents {
            // 仅预建的日表计划既不启动卸载，也不越过调用方的屏障善后 pending 叶表。
            if validate_detach_parent(parent).is_err()
                || (!plan.detach_expired_daily
                    && plan.daily_detach_order.is_empty()
                    && plan
                        .daily_specs
                        .iter()
                        .any(|spec| spec.parent_table == *parent))
                || (plan.monthly_detach_order.is_empty()
                    && plan
                        .monthly_specs
                        .iter()
                        .any(|spec| spec.parent_table == *parent))
            {
                continue;
            }
            let result: Result<(), DbError> = async {
                if CE_MONTHLY_DETACH_ORDER.contains(parent) {
                    let detached: Vec<String> = sqlx::query_scalar(
                        "SELECT relname FROM pg_class WHERE relnamespace=quote_ident(current_schema())::regnamespace
                         AND relkind='r' AND NOT relispartition AND starts_with(relname,$1)
                         AND obj_description(oid,'pg_class')='stravia:detach:' || oid"
                    ).bind(format!("{parent}_p")).fetch_all(&self.pool).await.map_err(map_sqlx_error)?;
                    for child in detached {
                        if parse_monthly_partition_ym(parent, &child).is_some() {
                            if !plan.dry_run {
                                self.drop_detached_month(&child).await?;
                            }
                            report.finalized_detaches.push(child);
                        }
                    }
                }
                for child in self.list_pending_detach_partitions(parent).await? {
                    if !plan.dry_run {
                        self.finalize_and_drop_partition(parent, &child).await?;
                    }
                    report.finalized_detaches.push(child);
                }
                Ok(())
            }
            .await;
            if let Err(error) = result {
                tracing::warn!(%parent, %error, "pending partition detach failed");
                failure.get_or_insert(error);
                break;
            }
        }
        // 善后失败仍要预建未来分区，但本轮不得再启动新的卸载。
        let detach_safe = failure.is_none();

        // 2. D3 硬守卫：禁止存在 DEFAULT 分区。
        for parent in &all_parents {
            if self.has_default_partition(parent).await? {
                return Err(DbError::Other(format!(
                    "managed partition table '{parent}' violates D3 by having a DEFAULT partition"
                )));
            }
        }

        // 3. 滚动预建按日与按月未来子分区（dry_run 与实跑输出完全同口径的预建窗口目标集）。
        let today = now.date_naive();
        for spec in &plan.daily_specs {
            let to_day = today
                .checked_add_signed(ChronoDuration::days(i64::from(spec.lookahead_units)))
                .ok_or_else(|| {
                    DbError::Other(format!(
                        "daily lookahead overflow for '{}' (today={today}, lookahead={})",
                        spec.parent_table, spec.lookahead_units
                    ))
                })?;
            if plan.dry_run {
                let mut cursor = today;
                while cursor <= to_day {
                    let child = format!("{}_p{}", spec.parent_table, cursor.format("%Y%m%d"));
                    validate_sql_identifier("child_partition", &child)?;
                    report.ensured_partitions.push(child);
                    cursor = cursor
                        .succ_opt()
                        .ok_or_else(|| DbError::Other(format!("date overflow after {cursor}")))?;
                }
            } else {
                match self.ensure_daily_partitions(spec, today, to_day).await {
                    Ok(ensured) => report.ensured_partitions.extend(ensured),
                    Err(error) => {
                        tracing::warn!(parent = spec.parent_table, %error, "daily partition creation failed");
                        failure.get_or_insert(error);
                    }
                }
            }
        }

        for spec in &plan.monthly_specs {
            if plan.dry_run {
                for offset in 0..=spec.lookahead_units {
                    let (start_y, start_m) = add_months(now.year(), now.month(), offset)?;
                    let child = format!("{}_p{:04}{:02}", spec.parent_table, start_y, start_m);
                    validate_sql_identifier("child_partition", &child)?;
                    report.ensured_partitions.push(child);
                }
            } else {
                match self.ensure_monthly_partitions(spec, now).await {
                    Ok(ensured) => report.ensured_partitions.extend(ensured),
                    Err(error) => {
                        tracing::warn!(parent = spec.parent_table, %error, "monthly partition creation failed");
                        failure.get_or_insert(error);
                    }
                }
            }
        }

        // 4. 严格按逆向 FK 顺序卸载超出保留期的日/月子分区（retention_units = None 绝不卸载）。
        let daily_map: HashMap<&str, &PartitionSpec> = plan
            .daily_specs
            .iter()
            .map(|s| (s.parent_table, s))
            .collect();
        // 某个子表卸载失败时，同日依赖它的父表也必须保留。
        let mut blocked_days = BTreeSet::new();
        for parent in plan
            .daily_detach_order
            .iter()
            .filter(|_| detach_safe && plan.detach_expired_daily)
        {
            let Some(spec) = daily_map.get(parent) else {
                continue;
            };
            let Some(keep_days) = spec.retention_units else {
                continue;
            };
            let cutoff_day = today
                .checked_sub_signed(ChronoDuration::days(i64::from(keep_days)))
                .ok_or_else(|| {
                    DbError::Other(format!("retention date underflow for '{parent}'"))
                })?;
            let children = self.list_child_partitions(parent).await?;
            for child in children {
                if let Some(child_day) = parse_daily_partition_date(parent, &child)
                    && child_day < cutoff_day
                    && !blocked_days.contains(&child_day)
                {
                    if !plan.dry_run
                        && let Err(error) = self
                            .detach_and_drop_partition_concurrently(parent, &child)
                            .await
                    {
                        tracing::warn!(%child, %error, "daily partition detach failed");
                        blocked_days.insert(child_day);
                        failure.get_or_insert(error);
                        continue;
                    }
                    report.detached_partitions.push(child);
                }
            }
        }

        let monthly_map: HashMap<&str, &PartitionSpec> = plan
            .monthly_specs
            .iter()
            .map(|s| (s.parent_table, s))
            .collect();
        let mut blocked_months = BTreeSet::new();
        for parent in plan.monthly_detach_order.iter().filter(|_| detach_safe) {
            if validate_detach_parent(parent).is_err() {
                continue;
            }
            let Some(spec) = monthly_map.get(parent) else {
                continue;
            };
            let Some(keep_months) = spec.retention_units else {
                continue;
            };
            let cutoff_ym = subtract_months(now.year(), now.month(), keep_months)?;
            let children = self.list_child_partitions(parent).await?;
            for child in children {
                if let Some(child_ym) = parse_monthly_partition_ym(parent, &child)
                    && child_ym < cutoff_ym
                    && !blocked_months.contains(&child_ym)
                {
                    if !plan.dry_run
                        && let Err(error) = self
                            .detach_and_drop_partition_concurrently(parent, &child)
                            .await
                    {
                        tracing::warn!(%child, %error, "monthly partition detach failed");
                        blocked_months.insert(child_ym);
                        failure.get_or_insert(error);
                        continue;
                    }
                    report.detached_partitions.push(child);
                }
            }
        }

        // 5. 清理受管分区父表叶子子分区的真实 GIN pending list。
        if !plan.gin_parent_tables.is_empty() {
            if plan.dry_run {
                for parent in &plan.gin_parent_tables {
                    let leaf_indexes = self.list_leaf_gin_indexes(parent).await?;
                    report.gin_cleanup.cleaned_indexes.extend(leaf_indexes);
                }
            } else {
                report.gin_cleanup = self
                    .clean_gin_pending_lists(&plan.gin_parent_tables)
                    .await?;
            }
        }

        failure.map_or(Ok(report), Err)
    }

    /// 结合 [`ReplicaLease`] 同角色单活判定与非阻塞数据库咨询锁尝试执行单轮分区维护。
    ///
    /// 选举规则：仅在与当前副本相同 [`ReplicaRole`](stravia_runtime_contract::replica_lease::ReplicaRole)
    /// 的活跃副本集合中显式按 `replica_id` 字典序最小值（`min_by`）选出主持有者，
    /// 避免不执行维护的其他角色（如 `worker_hub`）字典序更小时饿死 `gateway` 分区维护。
    pub async fn try_run_once_as_leader(
        &self,
        replica_lease: &dyn ReplicaLease,
        plan: &PartitionMaintenancePlan,
        now: DateTime<Utc>,
    ) -> Result<LeaderRunOutcome, DbError> {
        let live = replica_lease
            .list_live_replicas()
            .await
            .map_err(|err| DbError::Other(format!("failed to list live replicas: {err}")))?;
        let (is_leader, leader_id) = select_role_scoped_leader(replica_lease.replica_id(), &live);
        if !is_leader {
            return Ok(LeaderRunOutcome::SkippedNotLeader { leader_id });
        }

        let Some(lock_guard) = self.try_acquire_advisory_lock().await? else {
            return Ok(LeaderRunOutcome::SkippedLockBusy);
        };

        let run_result = self.run_maintenance_cycle(plan, now).await;
        lock_guard.release().await;
        let report = run_result?;
        Ok(LeaderRunOutcome::Executed(report))
    }

    /// 仅作为同角色主持有者执行一轮 GIN pending list 叶子索引清理（供高频 `gin_clean_interval` 使用）。
    async fn try_clean_gin_as_leader(
        &self,
        replica_lease: &dyn ReplicaLease,
        plan: &PartitionMaintenancePlan,
    ) -> Result<Option<GinPendingCleanupReport>, DbError> {
        if plan.gin_parent_tables.is_empty() {
            return Ok(None);
        }
        let live = replica_lease
            .list_live_replicas()
            .await
            .map_err(|err| DbError::Other(format!("failed to list live replicas: {err}")))?;
        let (is_leader, _) = select_role_scoped_leader(replica_lease.replica_id(), &live);
        if !is_leader {
            return Ok(None);
        }
        let Some(lock_guard) = self.try_acquire_advisory_lock().await? else {
            return Ok(None);
        };
        let res = if plan.dry_run {
            let mut report = GinPendingCleanupReport::default();
            for parent in &plan.gin_parent_tables {
                match self.list_leaf_gin_indexes(parent).await {
                    Ok(indexes) => report.cleaned_indexes.extend(indexes),
                    Err(err) => {
                        lock_guard.release().await;
                        return Err(err);
                    }
                }
            }
            Ok(report)
        } else {
            self.clean_gin_pending_lists(&plan.gin_parent_tables).await
        };
        lock_guard.release().await;
        res.map(Some)
    }

    /// 可取消的后台分区维护循环运行器（使用 [`ReplicaLease`] 保障同角色多副本单活执行 DDL）。
    ///
    /// 当 `shutdown_rx` 变为 `true` 或发送端被关闭时立即优雅退出，返回累计运行统计。
    pub async fn run_until_shutdown(
        &self,
        replica_lease: Arc<dyn ReplicaLease>,
        config: PartitionMaintainerConfig,
        mut shutdown_rx: watch::Receiver<bool>,
    ) -> PartitionRunnerSummary {
        let mut summary = PartitionRunnerSummary::default();
        if *shutdown_rx.borrow() {
            return summary;
        }

        if config.run_immediately {
            self.execute_leader_tick(replica_lease.as_ref(), &config.plan, &mut summary)
                .await;
        }

        let main_period = config.interval.max(Duration::from_millis(1));
        let mut main_ticker = tokio::time::interval(main_period);
        main_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // 消费首个立即就绪 tick，避免与 run_immediately 重复。
        main_ticker.tick().await;

        let mut gin_ticker = config.gin_clean_interval.map(|d| {
            let mut t = tokio::time::interval(d.max(Duration::from_millis(1)));
            t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            t
        });
        if let Some(ref mut ticker) = gin_ticker {
            ticker.tick().await;
        }

        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                _ = main_ticker.tick() => {
                    self.execute_leader_tick(replica_lease.as_ref(), &config.plan, &mut summary)
                        .await;
                }
                _ = async {
                    match gin_ticker.as_mut() {
                        Some(ticker) => ticker.tick().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match self.try_clean_gin_as_leader(replica_lease.as_ref(), &config.plan).await {
                        Ok(Some(gin_report)) => {
                            summary.gin_only_cycles += 1;
                            tracing::debug!(
                                replica_id = replica_lease.replica_id(),
                                cleaned_indexes = gin_report.cleaned_indexes.len(),
                                total_pages_freed = gin_report.total_pages_freed,
                                dry_run = config.plan.dry_run,
                                "partition maintainer completed periodic GIN pending list cleanup"
                            );
                        }
                        Ok(None) => {}
                        Err(err) => {
                            summary.error_count += 1;
                            tracing::warn!(
                                replica_id = replica_lease.replica_id(),
                                %err,
                                "partition maintainer periodic GIN pending list cleanup failed"
                            );
                        }
                    }
                }
            }
        }

        summary
    }

    async fn execute_leader_tick(
        &self,
        replica_lease: &dyn ReplicaLease,
        plan: &PartitionMaintenancePlan,
        summary: &mut PartitionRunnerSummary,
    ) {
        match self
            .try_run_once_as_leader(replica_lease, plan, Utc::now())
            .await
        {
            Ok(LeaderRunOutcome::Executed(report)) => {
                summary.executed_cycles += 1;
                tracing::info!(
                    replica_id = replica_lease.replica_id(),
                    dry_run = report.dry_run,
                    finalized = report.finalized_detaches.len(),
                    ensured = report.ensured_partitions.len(),
                    detached = report.detached_partitions.len(),
                    gin_indexes = report.gin_cleanup.cleaned_indexes.len(),
                    gin_pages_freed = report.gin_cleanup.total_pages_freed,
                    "partition maintainer completed cycle as leader"
                );
                summary.last_report = Some(report);
            }
            Ok(LeaderRunOutcome::SkippedNotLeader { leader_id }) => {
                summary.skipped_not_leader += 1;
                tracing::debug!(
                    replica_id = replica_lease.replica_id(),
                    ?leader_id,
                    "partition maintainer skipped cycle because replica is not leader"
                );
            }
            Ok(LeaderRunOutcome::SkippedLockBusy) => {
                summary.skipped_lock_busy += 1;
                tracing::debug!(
                    replica_id = replica_lease.replica_id(),
                    "partition maintainer skipped cycle because advisory lock is busy"
                );
            }
            Err(err) => {
                summary.error_count += 1;
                tracing::warn!(
                    replica_id = replica_lease.replica_id(),
                    %err,
                    "partition maintainer cycle failed"
                );
            }
        }
    }

    async fn try_acquire_advisory_lock(&self) -> Result<Option<DetachedAdvisoryLock>, DbError> {
        let pool_conn = self.pool.acquire().await.map_err(map_sqlx_error)?;
        // 脱离连接池以隔离会话级咨询锁，避免 Future 取消时将持锁连接归还池中。
        let mut conn = pool_conn.detach();
        let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(PARTITION_MAINTAINER_ADVISORY_LOCK_KEY)
            .fetch_one(&mut conn)
            .await
            .map_err(map_sqlx_error)?;
        if acquired {
            Ok(Some(DetachedAdvisoryLock { conn }))
        } else {
            if let Err(err) = conn.close().await {
                tracing::debug!(%err, "closing unacquired advisory lock connection failed");
            }
            Ok(None)
        }
    }

    async fn table_exists_in_current_schema(&self, table_name: &str) -> Result<bool, DbError> {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS( \
                 SELECT 1 \
                 FROM pg_class c \
                 JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE c.relname = $1 \
                   AND n.nspname = current_schema() \
             )",
        )
        .bind(table_name)
        .fetch_one(&self.pool)
        .await
        .map_err(map_sqlx_error)?;
        Ok(exists)
    }

    async fn apply_skewed_statistics_and_analyze(
        &self,
        child_table: &str,
        skewed_columns: &[&str],
        newly_created: bool,
    ) -> Result<(), DbError> {
        let mut updated_stats = false;
        for col in skewed_columns {
            validate_sql_identifier("skewed_column", col)?;
            let needs_update = if newly_created {
                true
            } else {
                let current_target: Option<i16> = sqlx::query_scalar(
                    "SELECT a.attstattarget \
                     FROM pg_attribute a \
                     JOIN pg_class c ON c.oid = a.attrelid \
                     JOIN pg_namespace n ON n.oid = c.relnamespace \
                     WHERE c.relname = $1 \
                       AND n.nspname = current_schema() \
                       AND a.attname = $2 \
                       AND NOT a.attisdropped",
                )
                .bind(child_table)
                .bind(*col)
                .fetch_optional(&self.pool)
                .await
                .map_err(map_sqlx_error)?;
                current_target != Some(1000)
            };

            if needs_update {
                let sql =
                    format!("ALTER TABLE {child_table} ALTER COLUMN {col} SET STATISTICS 1000");
                sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                    .execute(&self.pool)
                    .await
                    .map_err(map_sqlx_error)?;
                updated_stats = true;
            }
        }

        if newly_created || updated_stats {
            let analyze_sql = format!("ANALYZE {child_table}");
            sqlx::raw_sql(sqlx::AssertSqlSafe(analyze_sql))
                .execute(&self.pool)
                .await
                .map_err(map_sqlx_error)?;
        }

        Ok(())
    }
}

struct DetachedAdvisoryLock {
    conn: sqlx::PgConnection,
}

impl DetachedAdvisoryLock {
    async fn release(mut self) {
        if let Err(err) = sqlx::query_scalar::<_, bool>("SELECT pg_advisory_unlock($1)")
            .bind(PARTITION_MAINTAINER_ADVISORY_LOCK_KEY)
            .fetch_one(&mut self.conn)
            .await
        {
            tracing::warn!(%err, "failed to unlock partition maintainer advisory lock; closing connection");
        }
        if let Err(err) = self.conn.close().await {
            tracing::debug!(%err, "closing partition maintainer advisory lock connection failed");
        }
    }
}

/// 仅在与当前副本相同 `ReplicaRole` 的活跃副本集合内，按 `replica_id` 字典序最小值选主。
///
/// 不依赖 `list_live_replicas()` 的返回顺序；若自身不在活跃集合内则返回 `(false, None)`。
fn select_role_scoped_leader(self_id: &str, live: &[ReplicaInfo]) -> (bool, Option<String>) {
    let Some(self_info) = live.iter().find(|r| r.replica_id == self_id) else {
        return (false, None);
    };
    let leader_id = live
        .iter()
        .filter(|r| r.role == self_info.role)
        .min_by(|a, b| a.replica_id.cmp(&b.replica_id))
        .map(|r| r.replica_id.clone());
    let is_leader = leader_id.as_deref() == Some(self_id);
    (is_leader, leader_id)
}

// 与 0013 迁移现有分区时的同日依赖一致，建表和约束在同一条语句生效。
// 使用完整复合键，拒绝跨日错挂；仅 parent_run_id 是 0008 规定的跨日软引用。
fn observation_leaf_constraints(parent: &str, suffix: &str) -> Vec<(&'static str, String)> {
    let owner = ("interaction_id", "interaction_observations");
    let run = ("run_id", "inference_run_observations");
    let links: &[(&str, &str)] = match parent {
        "inference_run_observations"
        | "credential_mapping_reuses"
        | "history_search_interactions"
        | "history_search_segments" => &[owner],
        "model_turn_observations" | "observation_ephemeral_refs" | "observation_tail_sources" => {
            &[owner, run]
        }
        "target_attempt_observations" => {
            &[owner, run, ("model_turn_id", "model_turn_observations")]
        }
        "observation_events" => &[
            owner,
            run,
            ("rejection_id", "rejected_request_observations"),
        ],
        _ => return Vec::new(),
    };
    links.iter().map(|&(key, target)| (key,format!(
        "FOREIGN KEY (partition_day, {key}) REFERENCES {target}_p{suffix}(partition_day, id) ON DELETE CASCADE"
    ))).collect()
}

fn partition_ddl(spec: &PartitionSpec, day: NaiveDate) -> Result<(String, String), DbError> {
    let (suffix, next) = match spec.granularity {
        PartitionGranularity::Daily => ("%Y%m%d", day.succ_opt()),
        PartitionGranularity::Monthly if day.day() == 1 => {
            ("%Y%m", day.checked_add_months(chrono::Months::new(1)))
        }
        PartitionGranularity::Monthly => {
            return Err(DbError::Other("expected first day of month".into()));
        }
    };
    let next = next.ok_or_else(|| DbError::Other(format!("date overflow after {day}")))?;
    let parent = spec.parent_table;
    let suffix = day.format(suffix).to_string();
    let child = format!("{parent}_p{suffix}");
    validate_sql_identifier("child_partition", &child)?;
    let bound = |d: NaiveDate| {
        let utc = d.and_time(chrono::NaiveTime::MIN).and_utc();
        match spec.unit {
            PartitionTimeUnit::Date => format!("'{d}'"),
            PartitionTimeUnit::Timestamptz => format!("'{}'", utc.to_rfc3339()),
            PartitionTimeUnit::EpochMillis => utc.timestamp_millis().to_string(),
        }
    };
    let mut constraints = observation_leaf_constraints(parent, &suffix)
        .into_iter()
        .map(|(key, definition)| format!("CONSTRAINT fk_obs_{key} {definition}"))
        .collect::<Vec<_>>();
    if parent == "worker_telemetry_gpu_buckets" {
        constraints.push(format!("CONSTRAINT fk_telemetry_bucket FOREIGN KEY (worker_id, bucket_start) REFERENCES worker_telemetry_buckets_p{suffix}(worker_id, bucket_start) ON DELETE CASCADE"));
    }
    let constraints = if constraints.is_empty() {
        String::new()
    } else {
        format!(" ({})", constraints.join(","))
    };
    let mut ddl = format!(
        "CREATE TABLE IF NOT EXISTS {child} PARTITION OF {parent}{constraints} FOR VALUES FROM ({}) TO ({})",
        bound(day),
        bound(next)
    );
    if !spec.storage_params.trim().is_empty() {
        ddl.push_str(&format!(" WITH ({})", spec.storage_params.trim()));
    }
    // 维护与批量导入都通过 raw_sql 一次提交建叶及触发器校验。
    if matches!(parent, "observation_events" | "interaction_observations") {
        ddl.push_str(&format!(
            "; SELECT ensure_observation_projection('{parent}', '{child}')"
        ));
    }
    Ok((child, ddl))
}

fn validate_partition_spec(
    spec: &PartitionSpec,
    expected_granularity: PartitionGranularity,
) -> Result<(), DbError> {
    if spec.granularity != expected_granularity {
        return Err(DbError::Other(format!(
            "partition spec '{}' has granularity {:?}, expected {:?}",
            spec.parent_table, spec.granularity, expected_granularity
        )));
    }
    validate_sql_identifier("parent_table", spec.parent_table)?;
    validate_storage_params(spec.storage_params)?;
    validate_skewed_columns(spec.skewed_columns)?;
    Ok(())
}

fn validate_detach_parent(parent: &str) -> Result<(), DbError> {
    if matches!(
        parent,
        "billing_entries" | "audit_events" | "usage_rollups_15m" | "model_rollups_15m"
    ) {
        return Err(DbError::Other(format!(
            "protected partition parent: {parent}"
        )));
    }
    Ok(())
}

fn collect_ordered_parents(plan: &PartitionMaintenancePlan) -> Vec<&'static str> {
    let mut seen = BTreeSet::new();
    let mut ordered = Vec::new();
    for table in plan
        .daily_detach_order
        .iter()
        .copied()
        .chain(plan.monthly_detach_order.iter().copied())
        .chain(plan.daily_specs.iter().map(|s| s.parent_table))
        .chain(plan.monthly_specs.iter().map(|s| s.parent_table))
    {
        if seen.insert(table) {
            ordered.push(table);
        }
    }
    ordered
}

fn parse_daily_partition_date(parent_table: &str, child_table: &str) -> Option<NaiveDate> {
    let prefix = format!("{parent_table}_p");
    let suffix = child_table.strip_prefix(&prefix)?;
    if suffix.len() != 8 || !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    NaiveDate::parse_from_str(suffix, "%Y%m%d").ok()
}

fn parse_monthly_partition_ym(parent_table: &str, child_table: &str) -> Option<(i32, u32)> {
    let prefix = format!("{parent_table}_p");
    let suffix = child_table.strip_prefix(&prefix)?;
    if suffix.len() != 6 || !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let year: i32 = suffix[0..4].parse().ok()?;
    let month: u32 = suffix[4..6].parse().ok()?;
    if (1..=12).contains(&month) {
        Some((year, month))
    } else {
        None
    }
}

fn validate_skewed_columns(cols: &[&str]) -> Result<(), DbError> {
    for col in cols {
        validate_sql_identifier("skewed_column", col)?;
    }
    Ok(())
}

fn add_months(year: i32, month_1_based: u32, delta_months: u32) -> Result<(i32, u32), DbError> {
    shift_months(year, month_1_based, i64::from(delta_months))
}

fn subtract_months(
    year: i32,
    month_1_based: u32,
    delta_months: u32,
) -> Result<(i32, u32), DbError> {
    shift_months(year, month_1_based, -i64::from(delta_months))
}

fn shift_months(year: i32, month_1_based: u32, delta: i64) -> Result<(i32, u32), DbError> {
    if !(1..=12).contains(&month_1_based) {
        return Err(DbError::Other(format!(
            "invalid month_1_based: {month_1_based}"
        )));
    }
    // i32 年份换算成月后加减 u32 月偏移，只有转回 i32 年份时可能越界。
    let total = i64::from(year) * 12 + i64::from(month_1_based - 1) + delta;
    let new_year = i32::try_from(total.div_euclid(12)).map_err(|_| {
        let reason = if delta < 0 { "underflow" } else { "overflow" };
        DbError::Other(format!("year arithmetic {reason}"))
    })?;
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
        assert_eq!(CE_DAILY_PARTITION_TABLES.len(), 11);
        assert_eq!(CE_DAILY_PARTITION_SPECS.len(), 11);
        assert_eq!(CE_DAILY_DETACH_ORDER.len(), 11);
        assert_eq!(CE_MONTHLY_PARTITION_TABLES.len(), 8);
        assert_eq!(CE_MONTHLY_DETACH_ORDER.len(), 4);
        assert_eq!(CE_GIN_PARTITION_TABLES.len(), 2);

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
            assert_eq!(
                CE_MONTHLY_DETACH_ORDER.contains(&spec.parent_table),
                spec.retention_units.is_some(),
                "unexpected monthly detach policy for {}",
                spec.parent_table
            );
        }
    }

    #[test]
    fn add_and_subtract_months_roll_over_year_boundaries() {
        assert_eq!(add_months(2026, 11, 2).expect("rollover"), (2027, 1));
        assert_eq!(add_months(2026, 12, 1).expect("rollover"), (2027, 1));
        assert_eq!(add_months(2026, 1, 0).expect("same"), (2026, 1));
        assert!(add_months(2026, 12, u32::MAX).is_ok());
        assert!(add_months(i32::MAX, 12, 1).is_err());
        assert!(add_months(2026, 0, 1).is_err());

        assert_eq!(subtract_months(2026, 2, 3).expect("sub"), (2025, 11));
        assert_eq!(subtract_months(2026, 1, 1).expect("sub"), (2025, 12));
        assert_eq!(subtract_months(2026, 6, 0).expect("sub0"), (2026, 6));
        assert_eq!(subtract_months(0, 1, 1).unwrap(), (-1, 12));
        assert_eq!(subtract_months(0, 1, u32::MAX).unwrap(), (-357_913_942, 10));
        assert!(subtract_months(i32::MIN, 1, 1).is_err());
        assert!(subtract_months(2026, 13, 1).is_err());
    }

    #[test]
    fn partition_suffix_parsers_strictly_validate_names() {
        assert_eq!(
            parse_daily_partition_date(
                "interaction_observations",
                "interaction_observations_p20261225"
            ),
            NaiveDate::from_ymd_opt(2026, 12, 25)
        );
        assert_eq!(
            parse_daily_partition_date("interaction_observations", "other_p20261225"),
            None
        );
        assert_eq!(
            parse_daily_partition_date(
                "interaction_observations",
                "interaction_observations_p2026"
            ),
            None
        );

        assert_eq!(
            parse_monthly_partition_ym("billing_entries", "billing_entries_p202612"),
            Some((2026, 12))
        );
        assert_eq!(
            parse_monthly_partition_ym("billing_entries", "billing_entries_p202613"),
            None
        );
        assert_eq!(
            parse_monthly_partition_ym("billing_entries", "billing_entries_p20261201"),
            None
        );
    }

    #[test]
    fn plan_supports_injecting_ee_specs_detach_order_and_dry_run() {
        const EE_SPEC: PartitionSpec = PartitionSpec::monthly(
            "ee_usage_contributions",
            "hour_ms",
            PartitionTimeUnit::EpochMillis,
            2,
            Some(4),
            "fillfactor = 90",
        );
        const EE_PARENT: PartitionSpec = PartitionSpec::monthly(
            "ee_usage_hours",
            "hour_ms",
            PartitionTimeUnit::EpochMillis,
            2,
            Some(4),
            "fillfactor = 75",
        );

        let plan = PartitionMaintenancePlan::ce_default()
            .with_extra_specs(&[EE_PARENT, EE_SPEC])
            .with_extra_monthly_detach_order(&["ee_usage_contributions", "ee_usage_hours"])
            .with_dry_run(true);

        assert!(plan.dry_run);
        assert_eq!(plan.monthly_specs.len(), 10);
        let contrib_idx = plan
            .monthly_detach_order
            .iter()
            .position(|t| *t == "ee_usage_contributions")
            .expect("ee_usage_contributions");
        let hours_idx = plan
            .monthly_detach_order
            .iter()
            .position(|t| *t == "ee_usage_hours")
            .expect("ee_usage_hours");
        assert!(contrib_idx < hours_idx);

        let prepended = PartitionMaintenancePlan::ce_default()
            .with_prepended_monthly_detach_order(&["ee_usage_contributions", "ee_usage_hours"]);
        assert_eq!(prepended.monthly_detach_order[0], "ee_usage_contributions");
        assert_eq!(prepended.monthly_detach_order[1], "ee_usage_hours");
    }

    #[test]
    fn role_scoped_leader_selection_ignores_other_roles_and_input_order() {
        use stravia_runtime_contract::replica_lease::ReplicaRole;

        let now = Utc::now();
        let replica = |id: &str, role: ReplicaRole| ReplicaInfo {
            replica_id: id.to_owned(),
            role: role.as_str().to_owned(),
            hostname: Some("host".to_owned()),
            internal_addr: None,
            started_at: now,
            heartbeat_at: now,
            expires_at: now + ChronoDuration::seconds(30),
        };

        // 故意乱序输入，并加入字典序小于所有 gateway 的 worker_hub 副本。
        let live = vec![
            replica("gateway-02", ReplicaRole::Gateway),
            replica("00-worker-hub", ReplicaRole::WorkerHub),
            replica("gateway-01", ReplicaRole::Gateway),
            replica("01-desktop", ReplicaRole::Desktop),
        ];

        assert_eq!(
            select_role_scoped_leader("gateway-01", &live),
            (true, Some("gateway-01".to_owned()))
        );
        assert_eq!(
            select_role_scoped_leader("gateway-02", &live),
            (false, Some("gateway-01".to_owned()))
        );
        assert_eq!(
            select_role_scoped_leader("00-worker-hub", &live),
            (true, Some("00-worker-hub".to_owned()))
        );
        assert_eq!(
            select_role_scoped_leader("missing-replica", &live),
            (false, None)
        );
    }

    #[test]
    fn validate_partition_spec_catches_granularity_identifier_and_params_errors() {
        let wrong_gran =
            PartitionSpec::daily("interaction_observations", "partition_day", 7, None, "");
        assert!(validate_partition_spec(&wrong_gran, PartitionGranularity::Monthly).is_err());

        let bad_ident = PartitionSpec::daily("bad;table", "partition_day", 7, None, "");
        assert!(validate_partition_spec(&bad_ident, PartitionGranularity::Daily).is_err());

        let bad_params = PartitionSpec::daily(
            "interaction_observations",
            "partition_day",
            7,
            None,
            "fillfactor = 90; DROP TABLE projects",
        );
        assert!(validate_partition_spec(&bad_params, PartitionGranularity::Daily).is_err());
    }
}
