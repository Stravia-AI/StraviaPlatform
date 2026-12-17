//! 周期清零在计费触发器累加之前执行，与尝试终态共用事务和保存点。
use crate::spend_reset::SpendResetPolicy;
use sqlx::types::Json;

// 归属与消费触发器一致：优先使用尝试/轮次冻结的项目，不能按已改绑的密钥搬迁消费。
// 只点查本次入账的两行；没有过期的计划时不传输或解析 JSON。
const DUE: &str = "WITH owners AS (
    SELECT t.api_key_id, COALESCE(NULLIF(a.project_id, ''), NULLIF(t.project_id, ''), k.project_id) AS project_id
    FROM target_attempt_observations a
    JOIN model_turn_observations t ON t.id = a.model_turn_id
    LEFT JOIN api_keys k ON k.id = t.api_key_id
    WHERE a.id = $1 AND (a.billing_state IS NULL OR a.billing_state <> 'charged')
)
SELECT 0, s.api_key_id, s.reset_policy, s.next_reset_at FROM owners o
JOIN api_key_spend s ON s.api_key_id = o.api_key_id WHERE s.next_reset_at <= $2
UNION ALL
SELECT 1, s.project_id, s.reset_policy, s.next_reset_at FROM owners o
JOIN project_spend s ON s.project_id = o.project_id WHERE s.next_reset_at <= $2";

const RESET_KEY: &str =
    "UPDATE api_key_spend SET spent_custom_nanos=0, spent_usd_unconverted_nanos=0,
    reset_at=$1, next_reset_at=$2 WHERE api_key_id=$3 AND next_reset_at=$4";
const RESET_PROJECT: &str =
    "UPDATE project_spend SET spent_custom_nanos=0, spent_usd_unconverted_nanos=0,
    reset_at=$1, next_reset_at=$2 WHERE project_id=$3 AND next_reset_at=$4";

macro_rules! rollover {
    ($name:ident, $conn:ty) => {
        pub(super) async fn $name(
            tx: &mut $conn,
            attempt_id: &str,
            now: i64,
        ) -> anyhow::Result<()> {
            let due = sqlx::query_as::<_, (i32, String, Json<SpendResetPolicy>, i64)>(DUE)
                .bind(attempt_id)
                .bind(now)
                .fetch_all(&mut *tx)
                .await?;
            for (project, id, policy, deadline) in due {
                let (reset, next) = policy.rollover(deadline, now)?;
                // PostgreSQL 等锁期间若已清零或修改计划，不可清掉另一个写者的新消费。
                let update = if project == 1 {
                    RESET_PROJECT
                } else {
                    RESET_KEY
                };
                sqlx::query(update)
                    .bind(reset)
                    .bind(next)
                    .bind(id)
                    .bind(deadline)
                    .execute(&mut *tx)
                    .await?;
            }
            Ok(())
        }
    };
}

rollover!(sqlite, sqlx::SqliteConnection<'_>);
rollover!(postgres, sqlx::PgConnection<'_>);
