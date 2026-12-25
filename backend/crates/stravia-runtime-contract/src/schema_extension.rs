//! 零 `sqlx` 的宿主 Schema 扩展与声明式分区托管契约（延续 ADR-0110 独立账本隔离）。

/// 单份不可变 SQL 迁移条目。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchemaMigration {
    /// 单调递增迁移版本号（从 1 起）。
    pub version: i64,
    /// 简短人类可读描述（例如 `"ee_0001_baseline"`）。
    pub description: &'static str,
    /// 完整 PostgreSQL 18 DDL/DML 脚本正文。
    pub sql: &'static str,
    /// 脚本正文的 lowercase hex SHA-256 校验和。
    pub sha256: &'static str,
}

/// 声明式范围分区粒度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartitionGranularity {
    Daily,
    Monthly,
}

/// 分区键时间表达单位。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartitionTimeUnit {
    /// UTC `DATE`（按日表，例如 `partition_day`）。
    Date,
    /// UTC `TIMESTAMPTZ`（按月表，例如 `charged_at`、`occurred_at`）。
    Timestamptz,
    /// UTC Unix 毫秒 `BIGINT`（例如专业版 `ee_usage_hours.hour_ms`）。
    EpochMillis,
}

/// 由 `stravia-db::PartitionMaintainer` 统一预建与并发卸载的分区表规格。
///
/// 遵循 D3 硬规约：托管分区表严禁定义 `DEFAULT` 分区，以便执行无锁
/// `ALTER TABLE ... DETACH PARTITION ... CONCURRENTLY`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartitionSpec {
    pub parent_table: &'static str,
    pub partition_column: &'static str,
    pub granularity: PartitionGranularity,
    pub unit: PartitionTimeUnit,
    /// 至少向前预建的周期数（日表默认 7 天，月表默认 2 个月）。
    pub lookahead_units: u32,
    /// 可选自动保留周期数；`None` 表示不自动卸载（例如财务只追加流水需人工归档）。
    pub retention_units: Option<u32>,
    /// 新建叶子子表附加的 `WITH (...)` 存储参数，空串表示沿用默认参数。
    pub storage_params: &'static str,
    /// 高倾斜列清单：因 PG 18 `CREATE TABLE ... PARTITION OF` 不自动继承父表 `attstattarget`，
    /// `PartitionMaintainer` 在滚动预建新子分区后将逐列补发 `SET STATISTICS 1000`。
    pub skewed_columns: &'static [&'static str],
}

impl PartitionSpec {
    /// 构造按月分区规格（对应专业版规格书 §3.2 `MonthlyPartitionSpec` 语义）。
    pub const fn monthly(
        parent_table: &'static str,
        partition_column: &'static str,
        unit: PartitionTimeUnit,
        lookahead_months: u32,
        retention_months: Option<u32>,
        storage_params: &'static str,
    ) -> Self {
        Self {
            parent_table,
            partition_column,
            granularity: PartitionGranularity::Monthly,
            unit,
            lookahead_units: lookahead_months,
            retention_units: retention_months,
            storage_params,
            skewed_columns: &[],
        }
    }

    /// 构造按日分区规格。
    pub const fn daily(
        parent_table: &'static str,
        partition_column: &'static str,
        lookahead_days: u32,
        retention_days: Option<u32>,
        storage_params: &'static str,
    ) -> Self {
        Self {
            parent_table,
            partition_column,
            granularity: PartitionGranularity::Daily,
            unit: PartitionTimeUnit::Date,
            lookahead_units: lookahead_days,
            retention_units: retention_days,
            storage_params,
            skewed_columns: &[],
        }
    }

    /// 声明该分区表新建子表后需补发 `SET STATISTICS 1000` 的高倾斜列（CE 与 EE 均可独立扩展）。
    pub const fn with_skewed_columns(mut self, skewed_columns: &'static [&'static str]) -> Self {
        self.skewed_columns = skewed_columns;
        self
    }
}

/// 宿主 Schema 扩展契约（取代原暴露 `sqlx` 连接的 `HostMigrations`）。
///
/// 社区版 `stravia-db` 先完成 `_stravia_migrations` 基线初始化，再按注册顺序在各扩展
/// 声明的 `advisory_lock_key()` 下校验并执行独立 `ledger_table()`（如 `_stravia_ee_migrations`）。
pub trait HostSchemaExtension: Send + Sync {
    /// 扩展唯一稳定标识符（例如专业版返回 `"ee"`）。
    fn extension_id(&self) -> &'static str;
    /// 物理隔离的迁移账本表名（例如专业版返回 `"_stravia_ee_migrations"`）。
    fn ledger_table(&self) -> &'static str;
    /// 防止多副本并发初始化的会话级 PostgreSQL 咨询锁键（需通过 `direct_url` 获取）。
    fn advisory_lock_key(&self) -> i64;
    /// 按版本号升序排列的不可变迁移列表。
    fn migrations(&self) -> &'static [SchemaMigration];
    /// 需要由 `PartitionMaintainer` 滚动维护的声明式分区表清单。
    fn managed_partitions(&self) -> &'static [PartitionSpec] {
        &[]
    }
}
