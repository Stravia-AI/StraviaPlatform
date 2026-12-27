//! Observation, flight recorder, history recall, content store, history markers, and performance telemetry.

pub mod billing;
pub mod content_store;
pub mod flight_recorder;
pub mod history_marker;
pub mod history_recall;
pub mod history_retention;
pub mod history_tail;
pub mod interaction_observation;
pub mod performance;
pub mod pg18;
pub mod recovery;
pub mod seam;
pub mod spend_reset;
pub mod startup_progress;
pub mod storage_codec;
#[cfg(feature = "test-support")]
pub mod storage_test_faults;
#[cfg(test)]
pub mod test_db {
    use std::sync::Arc;

    pub use stravia_observation_test_support::test_db::*;

    pub(crate) async fn pg18() -> anyhow::Result<(
        Arc<stravia_db::test_harness::TemplateDb>,
        stravia_db::test_harness::IsolatedTestDb,
    )> {
        let template = stravia_db::test_harness::TemplateDb::shared(&[]).await?;
        let db = template.clone_isolated().await?;
        Ok((template, db))
    }

    /// 按场景的固定毫秒时间补齐历史分区，不改变生产分区窗口。
    pub(crate) async fn pg18_fixture(
        url: &str,
        at: i64,
        connections: u32,
    ) -> anyhow::Result<(stravia_db::test_harness::IsolatedTestDb, sqlx::PgPool)> {
        let template = stravia_db::test_harness::TemplateDb::get_or_create(url, &[]).await?;
        let db = template.clone_isolated().await?;
        let day = chrono::DateTime::from_timestamp_millis(at)
            .unwrap()
            .date_naive();
        let maintainer = db.pool().partition_maintainer();
        for spec in stravia_db::PartitionMaintenancePlan::ce_default().daily_specs {
            maintainer.ensure_daily_partitions(&spec, day, day).await?;
        }
        // 验证事件序号连续性的用例沿用单连接，避免不同会话各自缓存的 ID 段交错。
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(connections)
            .connect(db.database_url())
            .await?;
        Ok((db, pool))
    }

    pub(crate) fn noop_generations() -> Arc<dyn crate::seam::AncestorHistorySource> {
        Arc::new(crate::seam::NoopAncestorHistorySource)
    }
}
pub mod types;

/// 本进程在所有 PG 观测与 History Marker 写入中复用的副本身份。
pub fn replica_id() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(stravia_runtime_contract::identifier::new_id)
}
