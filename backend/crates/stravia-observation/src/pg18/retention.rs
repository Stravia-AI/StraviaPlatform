//! 日表跟随动态保留期；月表预建和 GIN 清理由独立的维护循环负责。
use chrono::{DateTime, Utc};
use std::num::NonZeroU32;
use stravia_db::{DbPool, LeaderRunOutcome, PartitionMaintainerConfig, PartitionMaintenancePlan};
use stravia_runtime_contract::{db::DbError, replica_lease::ReplicaLease};

pub fn monthly_and_gin() -> PartitionMaintainerConfig {
    let mut config = PartitionMaintainerConfig::default();
    config.plan.daily_specs.clear();
    config.plan.daily_detach_order.clear();
    // 月表仅预建；有跨表外键，不能在此循环卸载。
    config.plan.monthly_detach_order.clear();
    config
}

fn daily_plan(days: NonZeroU32) -> PartitionMaintenancePlan {
    let mut plan = PartitionMaintenancePlan::ce_default();
    for spec in &mut plan.daily_specs {
        spec.retention_units = Some(days.get());
    }
    plan.monthly_specs.clear();
    plan.monthly_detach_order.clear();
    plan.gin_parent_tables.clear();
    plan
}

pub async fn maintain(
    pool: &DbPool,
    lease: &dyn ReplicaLease,
    now: DateTime<Utc>,
    days: NonZeroU32,
) -> Result<LeaderRunOutcome, DbError> {
    pool.partition_maintainer()
        .try_run_once_as_leader(lease, &daily_plan(days), now)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_rolling_windows_route_all_ce_tables() -> anyhow::Result<()> {
        let (_template, db) = crate::test_db::pg18().await?;
        let maintainer = db.pool().partition_maintainer();
        let config = monthly_and_gin();
        let daily = daily_plan(NonZeroU32::new(365).unwrap());
        assert_eq!(daily.daily_specs.len(), 12);
        assert_eq!(config.plan.monthly_specs.len(), 6);
        assert!(config.plan.monthly_detach_order.is_empty());
        for spec in &config.plan.monthly_specs {
            if matches!(spec.parent_table, "billing_entries" | "audit_events") {
                assert_eq!(spec.retention_units, None);
            }
        }
        let now = Utc::now();
        for months in [2, 6] {
            let target = now + chrono::Months::new(months);
            maintainer
                .run_maintenance_cycle(&config.plan, target - chrono::Months::new(2))
                .await?;
            maintainer.run_maintenance_cycle(&daily, target).await?;
            // 路由到叶子后才会遇到缺失的必填字段。缺分区的 23514 不会被捕获。
            for spec in daily.daily_specs.iter().chain(&config.plan.monthly_specs) {
                let probe = format!(
                    "DO $$ BEGIN INSERT INTO {} ({}) VALUES ('{}'); EXCEPTION WHEN not_null_violation THEN NULL; END $$",
                    spec.parent_table,
                    spec.partition_column,
                    target.date_naive()
                );
                sqlx::raw_sql(sqlx::AssertSqlSafe(probe))
                    .execute(db.pool().primary())
                    .await?;
            }
        }
        Ok(())
    }
}
