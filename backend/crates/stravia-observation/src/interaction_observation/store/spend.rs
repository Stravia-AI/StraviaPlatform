//! 周期清零在计费触发器累加之前执行，与尝试终态共用事务和保存点。
use crate::spend_reset::SpendResetPolicy;
use sqlx::types::Json;

// 归属与消费触发器一致：优先使用尝试/轮次冻结的项目，不能按已改绑的密钥搬迁消费。
// 只点查本次入账的各层；没有过期的计划时不传输或解析 JSON。
const DUE: &str = "WITH owners AS (
    SELECT t.api_key_id, COALESCE(NULLIF(a.project_id, ''), NULLIF(t.project_id, ''), k.project_id) AS project_id,
           COALESCE(i.cli_user_id, o.owner_user_id) AS user_id
    FROM target_attempt_observations a
    JOIN model_turn_observations t ON t.id = a.model_turn_id
    LEFT JOIN api_keys k ON k.id = t.api_key_id
    LEFT JOIN interaction_observations i ON i.id = t.interaction_id
    LEFT JOIN personal_key_owners o ON o.api_key_id = t.api_key_id
    WHERE a.id = $1 AND (a.billing_state IS NULL OR a.billing_state <> 'charged')
)
SELECT 0, s.api_key_id, s.reset_policy, s.next_reset_at FROM owners o
JOIN api_key_spend s ON s.api_key_id = o.api_key_id WHERE s.next_reset_at <= $2
UNION ALL
SELECT 1, s.project_id, s.reset_policy, s.next_reset_at FROM owners o
JOIN project_spend s ON s.project_id = o.project_id WHERE s.next_reset_at <= $2
UNION ALL
SELECT 2, s.user_id, s.reset_policy, s.next_reset_at FROM owners o
JOIN user_spend s ON s.user_id = o.user_id
WHERE s.next_reset_at <= $2";

const RESET_KEY: &str =
    "UPDATE api_key_spend SET spent_custom_nanos=0, spent_usd_unconverted_nanos=0,
    reset_at=$1, next_reset_at=$2 WHERE api_key_id=$3 AND next_reset_at=$4";
const RESET_PROJECT: &str =
    "UPDATE project_spend SET spent_custom_nanos=0, spent_usd_unconverted_nanos=0,
    reset_at=$1, next_reset_at=$2 WHERE project_id=$3 AND next_reset_at=$4";
const RESET_USER: &str =
    "UPDATE user_spend SET spent_custom_nanos=0, spent_usd_unconverted_nanos=0,
    reset_at=$1, next_reset_at=$2 WHERE user_id=$3 AND next_reset_at=$4";

pub(super) async fn sqlite(
    tx: &mut sqlx::SqliteConnection<'_>,
    attempt_id: &str,
    now: i64,
) -> anyhow::Result<()> {
    let due = sqlx::query_as::<_, (i32, String, Json<SpendResetPolicy>, i64)>(DUE)
        .bind(attempt_id)
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;
    for (owner, id, policy, deadline) in due {
        let (reset, next) = policy.rollover(deadline, now)?;
        let update = match owner {
            0 => RESET_KEY,
            1 => RESET_PROJECT,
            2 => RESET_USER,
            _ => unreachable!("unexpected spend owner"),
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

pub(super) async fn postgres(
    tx: &mut sqlx::PgConnection<'_>,
    attempt_id: &str,
    day: chrono::NaiveDate,
    amounts: &crate::billing::AttemptAmounts,
) -> anyhow::Result<()> {
    use crate::pg18::billing::{AttemptUsage, Backend, settle_in_tx};
    use sqlx::Row;
    // 尝试开始时间不会随终态重发而变化，和 attempt_id 共同构成结算幂等键。
    let r=sqlx::query("SELECT a.started_at,a.interaction_id,a.run_id,t.api_key_id,COALESCE(NULLIF(a.project_id,''),NULLIF(t.project_id,''),k.project_id) AS project_id,COALESCE(i.cli_user_id,i.api_key_owner_user_id) AS owner_user_id,a.provider_id,a.worker_id,t.route_id,a.upstream_model,a.input_tokens,a.output_tokens,a.cache_read_tokens,a.cache_write_tokens,
    jsonb_build_object('status',a.status,'error_source',a.error_source,
        'model_display_name',t.model_display_name,
        'backend_name',coalesce(a.provider_name,a.worker_name),'cli_user_id',i.cli_user_id,
        'reasoning_tokens',a.reasoning_tokens,'duration_ms',a.duration_ms,'first_token_ms',a.first_token_ms,
        'route_purpose',coalesce(a.route_purpose,t.route_purpose),'image_count',a.image_count,
        'input_characters',a.input_characters,'audio_duration_ms',a.audio_duration_ms) AS observation
 FROM target_attempt_observations a JOIN model_turn_observations t ON t.partition_day=a.partition_day AND t.id=a.model_turn_id JOIN interaction_observations i ON i.partition_day=a.partition_day AND i.id=a.interaction_id LEFT JOIN api_keys k ON k.id=t.api_key_id WHERE a.partition_day=$2 AND a.id=$1").bind(attempt_id).bind(day).fetch_one(&mut *tx).await?;
    let backend = match r.try_get("provider_id")? {
        Some(provider_id) => Backend::Provider { provider_id },
        None => Backend::Worker {
            worker_id: r.try_get("worker_id")?,
        },
    };
    settle_in_tx(
        tx,
        &[AttemptUsage {
            charged_at: r.try_get("started_at")?,
            attempt_id: attempt_id.to_owned(),
            backend,
            amounts: amounts.clone(),
            interaction_id: r.try_get("interaction_id")?,
            run_id: r.try_get("run_id")?,
            api_key_id: r.try_get("api_key_id")?,
            project_id: r.try_get("project_id")?,
            owner_user_id: r.try_get("owner_user_id")?,
            route_id: r.try_get("route_id")?,
            upstream_model: r.try_get("upstream_model")?,
            input_tokens: r.try_get("input_tokens")?,
            output_tokens: r.try_get("output_tokens")?,
            cache_read_tokens: r.try_get("cache_read_tokens")?,
            cache_write_tokens: r.try_get("cache_write_tokens")?,
        }],
        Some(vec![r.try_get("observation")?]),
    )
    .await?;
    Ok(())
}
