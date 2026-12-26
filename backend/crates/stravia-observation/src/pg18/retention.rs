//! 维护前检查副本租约并争取单活执行权。账单按月预建但永久保留，其他域的月表由各自策略处理。
use chrono::{DateTime, Utc};
use std::num::NonZeroU32;
use stravia_db::{DbPool, LeaderRunOutcome, PartitionMaintainer, PartitionMaintenancePlan};
use stravia_runtime_contract::{db::DbError, replica_lease::ReplicaLease};

pub async fn maintain(
    pool: &DbPool,
    lease: &dyn ReplicaLease,
    now: DateTime<Utc>,
    days: NonZeroU32,
) -> Result<LeaderRunOutcome, DbError> {
    let mut plan = PartitionMaintenancePlan::ce_default();
    for spec in &mut plan.daily_specs {
        spec.retention_units = Some(days.get());
    }
    plan.monthly_specs
        .retain(|s| s.parent_table == "billing_entries");
    plan.monthly_detach_order.clear();
    PartitionMaintainer::new(pool.direct().clone())
        .try_run_once_as_leader(lease, &plan, now)
        .await
}
