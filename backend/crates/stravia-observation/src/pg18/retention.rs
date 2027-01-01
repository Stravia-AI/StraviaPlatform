//! 日表跟随动态保留期；月表预建、卸旧和 GIN 清理由独立的维护循环负责。
use chrono::{DateTime, Utc};
use std::num::NonZeroU32;
use stravia_db::{
    CE_DAILY_DETACH_ORDER, DbPool, LeaderRunOutcome, PartitionMaintainerConfig,
    PartitionMaintenancePlan,
};
use stravia_runtime_contract::{db::DbError, replica_lease::ReplicaLease};

pub fn monthly_and_gin() -> PartitionMaintainerConfig {
    let mut config = PartitionMaintainerConfig::default();
    config.plan.daily_specs.clear();
    config.plan.daily_detach_order.clear();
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

pub(crate) const DAY_DDL_BUDGET: std::time::Duration = std::time::Duration::from_secs(1);

pub(crate) enum DailyPhase {
    Prebuild,
    RecoverPending,
    Standalone,
}

/// 写者在用量屏障前只预建，屏障后才允许善后半卸载叶表。
pub(crate) async fn prepare(
    pool: &DbPool,
    lease: &dyn ReplicaLease,
    now: DateTime<Utc>,
    days: NonZeroU32,
    phase: DailyPhase,
) -> Result<(LeaderRunOutcome, DateTime<Utc>), DbError> {
    let cutoff = now
        .checked_sub_days(chrono::Days::new(days.get().into()))
        .ok_or_else(|| DbError::Other("invalid retention cutoff".into()))?;
    let mut plan = daily_plan(days);
    plan.detach_expired_daily = false;
    match phase {
        DailyPhase::Prebuild => plan.daily_detach_order.clear(),
        DailyPhase::RecoverPending => plan.daily_specs.clear(),
        DailyPhase::Standalone => {}
    }
    let result = pool
        .partition_maintainer()
        .try_run_once_as_leader(lease, &plan, now)
        .await?;
    Ok((result, cutoff))
}

/// 供没有运行中 Writer 的独立存储维护调用。网关必须经过
/// `InteractionObservation::maintain_partitions` 的用量屏障与提交后失效。
pub async fn maintain(
    pool: &DbPool,
    lease: &dyn ReplicaLease,
    now: DateTime<Utc>,
    days: NonZeroU32,
) -> Result<LeaderRunOutcome, DbError> {
    let (mut result, cutoff) = prepare(pool, lease, now, days, DailyPhase::Standalone).await?;
    if let LeaderRunOutcome::Executed(report) = &mut result {
        let maintainer = pool.partition_maintainer();
        let mut first_error = None;
        for day in maintainer.expired_history_days(cutoff.date_naive()).await? {
            match maintainer
                .drop_history_day(day, cutoff, DAY_DDL_BUDGET)
                .await
            {
                Err(error) => {
                    tracing::warn!(%day, %error, "observation partition removal failed");
                    first_error.get_or_insert(error);
                }
                Ok(None) => {}
                Ok(Some(_)) => report.detached_partitions.extend(
                    CE_DAILY_DETACH_ORDER
                        .iter()
                        .map(|parent| format!("{parent}_p{}", day.format("%Y%m%d"))),
                ),
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
    }
    Ok(result)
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
        assert_eq!(daily.daily_specs.len(), 11);
        assert_eq!(config.plan.monthly_specs.len(), 8);
        assert_eq!(
            config.plan.monthly_detach_order,
            stravia_db::CE_MONTHLY_DETACH_ORDER
        );
        for spec in &config.plan.monthly_specs {
            if matches!(
                spec.parent_table,
                "billing_entries" | "audit_events" | "usage_rollups_15m" | "model_rollups_15m"
            ) {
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
