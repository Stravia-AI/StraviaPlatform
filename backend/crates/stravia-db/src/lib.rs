//! Stravia PostgreSQL 18 统一数据库访问层（零 SQLite 依赖）。
//!
//! 本 crate 收口全仓 PostgreSQL 18 连接池管理、能力探测、中性事务适配（`ExtensionTx`）、
//! 专职 `LISTEN/NOTIFY` 通道（`PgNotifyHub`）、多副本租约（`PgReplicaLease`）、
//! 4 个只读社区版领域视图（`PgCeDomainViews`）、基线 Schema 引导（`baseline`）与
//! 声明式分区维护（`partition_maintainer`）。
//!
//! 对外契约（`stravia-runtime-contract`）严禁暴露 `sqlx` 类型；所有 `sqlx` 细节仅封装在本 crate 内。

pub mod baseline;
pub mod capabilities;
pub mod config;
pub mod domain_views;
pub mod extension_tx;
pub mod notify;
pub mod partition_maintainer;
pub mod pool;
pub mod replica_lease;
#[cfg(any(test, feature = "test-harness"))]
pub mod test_harness;

pub use baseline::{
    BaselineApplyReport, CE_BASELINE_V2_SQL, CE_MIGRATION_ADVISORY_LOCK_KEY,
    CE_MIGRATION_LEDGER_TABLE, apply_ce_baseline, apply_schema_extension, ce_baseline_sha256,
};
pub use capabilities::probe_capabilities;
pub use config::{DbConfig, DbConnectProfile, PgPoolConfig};
pub use domain_views::PgCeDomainViews;
pub use extension_tx::{PgExtensionTx, map_sqlx_error};
pub use notify::{ListenStatus, PgNotifyEvent, PgNotifyHub, PgNotifySignal};
pub use partition_maintainer::{
    CE_DAILY_DETACH_ORDER, CE_DAILY_PARTITION_SPECS, CE_DAILY_PARTITION_TABLES,
    CE_GIN_PARTITION_TABLES, CE_MONTHLY_DETACH_ORDER, CE_MONTHLY_PARTITION_TABLES,
    GinPendingCleanupReport, LeaderRunOutcome, PARTITION_MAINTAINER_ADVISORY_LOCK_KEY,
    PartitionMaintainer, PartitionMaintainerConfig, PartitionMaintenancePlan,
    PartitionMaintenanceReport, PartitionRunnerSummary,
};
pub use pool::DbPool;
pub use replica_lease::PgReplicaLease;
