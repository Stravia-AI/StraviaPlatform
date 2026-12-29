//! 批内 Run 仍逐条推进，归属、交付和统计都读得到已写入的事实。只合并不参与
//! 批内决策的 Interaction 活动投影；单 Run 的收尾与活动共用序号门控；多 Run、等待工具证据仍在事务内重算。
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct ActivityBatch {
    changes: BTreeMap<String, Activity>,
    // 只在 SQLite 单写事务内分配，外部读者仍只能看到上次已提交水位。
    pub(super) sqlite_next: Option<i64>,
    // 准入成功仅代表命令保存点结算，分区提示必须等外层提交。
    pub(super) run_days: Vec<(super::RunDaySlot, chrono::NaiveDate)>,
}

struct Activity {
    at: i64,
    sequence: i64,
    status: Option<(i64, &'static str)>,
    input: Option<i64>,
}

impl ActivityBatch {
    /// 可选诊断在自己的保存点内推进水位，不能盖掉此前尚未提交的状态变化。
    pub(super) fn pending_status(&self, id: &str) -> Option<(i64, &'static str)> {
        self.changes.get(id)?.status
    }

    pub(super) fn record(
        &mut self,
        id: &str,
        at: i64,
        sequence: i64,
        status: Option<&'static str>,
        input: Option<i64>,
    ) {
        let status = status.map(|value| (sequence, value));
        if let Some(previous) = self.changes.get_mut(id) {
            previous.at = previous.at.max(at);
            previous.sequence = previous.sequence.max(sequence);
            if status.is_some() && status.map(|s| s.0) >= previous.status.map(|s| s.0) {
                previous.status = status;
            }
            previous.input = previous.input.max(input);
        } else {
            self.changes.insert(
                id.to_owned(),
                Activity {
                    at,
                    sequence,
                    status,
                    input,
                },
            );
        }
    }
}

// 一次写入每个 Interaction 的最终值。较晚的准入、交付、断开或终态可能已直接
// 更新此行，按各自的序号防止回退；只有活动时间不随事件顺序而取最后一个值。
const APPLY: &str = ") UPDATE interaction_observations AS i SET
    last_active_at = CASE WHEN d.at > i.last_active_at THEN d.at ELSE i.last_active_at END,
    last_event_sequence = CASE WHEN d.seq > i.last_event_sequence THEN d.seq ELSE i.last_event_sequence END,
    status = CASE WHEN d.status_seq >= i.last_event_sequence THEN d.status ELSE i.status END,
    input_sequence = CASE WHEN i.input_sequence IS NULL OR d.input_seq > i.input_sequence
        THEN d.input_seq ELSE i.input_sequence END
    FROM changes AS d WHERE i.id = d.id AND (d.seq > i.last_event_sequence OR d.at > i.last_active_at
        OR d.status_seq >= i.last_event_sequence OR (d.input_seq IS NOT NULL AND (i.input_sequence IS NULL OR d.input_seq > i.input_sequence)))";

macro_rules! commit_activity {
    ($commit:ident, $db:ty, $sqlite:literal, $time:expr) => {
        pub(super) async fn $commit(
            mut tx: sqlx::WriteTransaction<$db>,
            batch: ActivityBatch,
            batch_usage: bool,
        ) -> anyhow::Result<bool> {
            if !batch.changes.is_empty() {
                let mut query = sqlx::QueryBuilder::<$db>::new(
                    "WITH changes(id,at,seq,status_seq,status,input_seq) AS (",
                );
                query.push_values(batch.changes, |mut row, (id, activity)| {
                    row.push_bind(id)
                        .push_bind(($time)(activity.at))
                        .push_bind(activity.sequence)
                        .push_bind(activity.status.map(|s| s.0))
                        .push_bind(activity.status.map(|s| s.1))
                        .push_bind(activity.input);
                });
                query.push(APPLY);
                if let Err(error) = query.build().execute(&mut *tx).await {
                    tx.rollback().await?;
                    return Err(error.into());
                }
            }
            // 结算与事实、水位和消费同事务提交。标记不存在也不能发布该批事件。
            if $sqlite
                && batch_usage
                && let Err(error) =
                    sqlx::query("DELETE FROM stats_usage_batch WHERE id = 1 RETURNING id")
                        .fetch_one(&mut *tx)
                        .await
            {
                tx.rollback().await?;
                return Err(error.into());
            }
            tx.commit().await?;
            for (slot, day) in batch.run_days {
                super::remember_run_day(slot, day);
            }
            Ok(true)
        }
    };
}

commit_activity!(apply_sqlite, sqlx::Sqlite, true, std::convert::identity);

pub(super) async fn commit_sqlite(
    mut tx: sqlx::WriteTransaction<sqlx::Sqlite>,
    batch: ActivityBatch,
    batch_usage: bool,
) -> anyhow::Result<bool> {
    if let Some(next) = batch.sqlite_next {
        let result = sqlx::query("UPDATE observation_sequence SET next_sequence=? WHERE singleton_id=1 RETURNING next_sequence")
            .bind(next).fetch_one(&mut *tx).await;
        if let Err(error) = result {
            tx.rollback().await?;
            return Err(error.into());
        }
    }
    apply_sqlite(tx, batch, batch_usage).await
}

commit_activity!(
    commit_postgres,
    sqlx::Postgres,
    false,
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis
);
