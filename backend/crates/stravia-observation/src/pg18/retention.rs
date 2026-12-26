//! 仅由选主后的维护调用方执行。账单按月预建但永久保留，其他域的月表由各自策略处理。
use chrono::{DateTime, Utc};
use std::num::NonZeroU32;
use stravia_db::{
    DbPool, PartitionMaintainer, PartitionMaintenancePlan, PartitionMaintenanceReport,
};
use stravia_runtime_contract::db::DbError;

pub async fn maintain(
    pool: &DbPool,
    now: DateTime<Utc>,
    days: NonZeroU32,
) -> Result<PartitionMaintenanceReport, DbError> {
    let mut plan = PartitionMaintenancePlan::ce_default();
    for spec in &mut plan.daily_specs {
        spec.retention_units = Some(days.get());
    }
    plan.monthly_specs
        .retain(|s| s.parent_table == "billing_entries");
    plan.monthly_detach_order.clear();
    PartitionMaintainer::new(pool.direct().clone())
        .run_maintenance_cycle(&plan, now)
        .await
}
