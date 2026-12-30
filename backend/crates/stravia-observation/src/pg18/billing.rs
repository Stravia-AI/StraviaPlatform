//! 计费只依赖结算快照；观测分区过期、密钥改绑或删除不改变历史归属。
use crate::{
    billing::{Amount, AttemptAmounts, BillingOutcome},
    spend_reset::SpendResetPolicy,
};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{Executor, Postgres, Row, types::Json};
use std::collections::BTreeMap;
mod group;
pub(crate) use group::{BillingSettler, Settlement};

use stravia_db::DbPool;

#[derive(Clone, Serialize)]
#[serde(tag = "backend_kind", rename_all = "snake_case")]
pub enum Backend {
    Provider { provider_id: String },
    Worker { worker_id: String },
}

#[derive(Clone, Serialize)]
pub struct AttemptUsage {
    /// 重试必须复用原始结算时间，不能传重试时间。唯一键精度为微秒。
    pub charged_at: DateTime<Utc>,
    pub attempt_id: String,
    pub interaction_id: String,
    pub run_id: String,
    pub api_key_id: Option<String>,
    pub project_id: Option<String>,
    /// 仅开发者/后台操作员，不得传外部终端用户。
    pub owner_user_id: Option<String>,
    #[serde(flatten)]
    pub backend: Backend,
    pub route_id: String,
    pub upstream_model: String,
    /// 含缓存读取的总输入。推理汇总仅在两项均已知时统计净输入，无缓存传 Some(0)。
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_write_tokens: Option<i64>,
    #[serde(skip)]
    pub amounts: AttemptAmounts,
}

impl AttemptUsage {
    fn charge(&self) -> (&'static str, i64, i64) {
        match self.amounts.billing {
            Some(BillingOutcome::Charged(Amount {
                custom_nanos: Some(custom),
                ..
            })) => ("charged", custom, 0),
            Some(BillingOutcome::Charged(amount)) => ("charged", 0, amount.usd_nanos),
            Some(BillingOutcome::Unknown) => ("unknown", 0, 0),
            None => ("unbilled", 0, 0),
        }
    }
    pub(super) fn validate(&self) -> Result<()> {
        let backend = match &self.backend {
            Backend::Provider { provider_id } => provider_id,
            Backend::Worker { worker_id } => worker_id,
        };
        for id in [
            Some(&self.attempt_id),
            Some(&self.interaction_id),
            Some(&self.run_id),
            Some(backend),
            Some(&self.route_id),
            Some(&self.upstream_model),
            self.api_key_id.as_ref(),
            self.project_id.as_ref(),
            self.owner_user_id.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            ensure!(
                !id.trim().is_empty() && !id.contains('\0'),
                "invalid settlement identifier"
            );
        }
        let valid = |a: &Amount| a.usd_nanos >= 0 && a.custom_nanos.is_none_or(|n| n >= 0);
        ensure!(
            self.amounts.cost.as_ref().is_none_or(valid),
            "negative cost"
        );
        if let Some(BillingOutcome::Charged(a)) = &self.amounts.billing {
            ensure!(valid(a), "negative charge");
        }
        ensure!(
            [
                self.input_tokens,
                self.output_tokens,
                self.cache_read_tokens,
                self.cache_write_tokens
            ]
            .into_iter()
            .flatten()
            .all(|n| n >= 0),
            "negative token count"
        );
        Ok(())
    }
    fn payload(&self) -> Result<Json<serde_json::Value>> {
        self.validate()?;
        let (state, custom, usd) = self.charge();
        let basis = self.amounts.cost_basis.attempt_basis();
        let cost = basis.and(self.amounts.cost);
        let mut p = serde_json::to_value(self)?;
        p["billing_state"] = state.into();
        p["billing_custom_nanos"] = custom.into();
        p["billing_usd_unconverted_nanos"] = usd.into();
        p["cost_basis"] = serde_json::to_value(basis)?;
        p["cost_usd_nanos"] = cost.map(|c| c.usd_nanos).into();
        p["cost_custom_nanos"] = cost.and_then(|c| c.custom_nanos).into();
        Ok(Json(p))
    }
}

// 同批重复仅取首条；跨批及并发重试由唯一约束仲裁。只有 INSERT RETURNING 的赢家写增量。
const ENQUEUE: &str = "WITH batch AS MATERIALIZED (
    SELECT DISTINCT ON (b.charged_at,b.attempt_id) b.*,p,n FROM unnest($1::jsonb[]) WITH ORDINALITY AS u(p,n)
    CROSS JOIN LATERAL jsonb_populate_record(NULL::billing_entries,p) b ORDER BY b.charged_at,b.attempt_id,n
), inserted AS (
    INSERT INTO billing_entries (charged_at,attempt_id,interaction_id,run_id,api_key_id,project_id,owner_user_id,
        backend_kind,provider_id,worker_id,route_id,upstream_model,cost_basis,cost_usd_nanos,cost_custom_nanos,
        billing_state,billing_custom_nanos,billing_usd_unconverted_nanos)
    SELECT charged_at,attempt_id,interaction_id,run_id,api_key_id,project_id,owner_user_id,
        backend_kind,provider_id,worker_id,route_id,upstream_model,cost_basis,cost_usd_nanos,cost_custom_nanos,
        billing_state,billing_custom_nanos,billing_usd_unconverted_nanos FROM batch ORDER BY charged_at,attempt_id
    ON CONFLICT (charged_at,attempt_id) DO NOTHING RETURNING charged_at,attempt_id
), queued AS (
    INSERT INTO stats_rollup_outbox (source_kind,source_id,bucket_start,payload)
    SELECT 3,attempt_id,date_bin('15 minutes',charged_at,timestamptz '1970-01-01 00:00:00+00'),
        (p - ARRAY['interaction_id','run_id','attempt_id']) || coalesce(($2::jsonb[])[n],'{}'::jsonb)
    FROM batch JOIN inserted USING(charged_at,attempt_id)
) SELECT n FROM batch JOIN inserted USING(charged_at,attempt_id)";

fn ordinal(n: i64, len: usize) -> Result<usize> {
    usize::try_from(n)
        .ok()
        .and_then(|i| i.checked_sub(1))
        .filter(|&i| i < len)
        .context("invalid settlement ordinality")
}

pub async fn settle(pool: &DbPool, entries: &[AttemptUsage]) -> Result<usize> {
    if entries.is_empty() {
        return Ok(0);
    }
    settle_observed(
        &sqlx::PgPool::from_native(pool.primary().clone()),
        entries,
        None,
    )
    .await
}

pub(super) async fn settle_observed(
    pool: &sqlx::PgPool,
    entries: &[AttemptUsage],
    observations: Option<Vec<Json<serde_json::Value>>>,
) -> Result<usize> {
    let mut tx = pool.begin().await?;
    let n = settle_in_tx(&mut *tx, entries, observations).await?;
    tx.commit().await?;
    Ok(n)
}

pub(crate) async fn settle_in_tx<C>(
    tx: &mut C,
    entries: &[AttemptUsage],
    observations: Option<Vec<Json<serde_json::Value>>>,
) -> Result<usize>
where
    for<'a> &'a mut C: Executor<'a, Database = Postgres>,
{
    ensure!(
        observations
            .as_ref()
            .is_none_or(|values| values.len() == entries.len()),
        "settlement observation count mismatch"
    );
    let payloads = entries
        .iter()
        .map(AttemptUsage::payload)
        .collect::<Result<Vec<_>>>()?;

    sqlx::query("SET LOCAL synchronous_commit = on")
        .execute(&mut *tx)
        .await?;
    let accepted: Vec<i64> = sqlx::query_scalar(ENQUEUE)
        .bind(payloads)
        .bind(observations)
        .fetch_all(&mut *tx)
        .await?;
    let mut deltas = BTreeMap::new();
    for &index in &accepted {
        let entry = &entries[ordinal(index, entries.len())?];
        let (state, custom, usd) = entry.charge();
        if state != "charged" {
            continue;
        }
        for (kind, id) in [
            (1_i16, &entry.api_key_id),
            (2, &entry.project_id),
            (3, &entry.owner_user_id),
        ] {
            if let Some(id) = id {
                let (c, u) = deltas.entry((kind, id.as_str())).or_insert((0_i64, 0_i64));
                *c = c.checked_add(custom).context("custom charge overflow")?;
                *u = u.checked_add(usd).context("USD charge overflow")?;
            }
        }
    }
    if !deltas.is_empty() {
        credit(tx, deltas).await?;
    }
    Ok(accepted.len())
}

async fn credit<C>(tx: &mut C, deltas: BTreeMap<(i16, &str), (i64, i64)>) -> Result<()>
where
    for<'a> &'a mut C: Executor<'a, Database = Postgres>,
{
    let ((kinds, ids), (custom, usd)): ((Vec<_>, Vec<_>), (Vec<_>, Vec<_>)) =
        deltas.into_iter().unzip();
    // MERGE 对并发创建没有 ON CONFLICT 语义。先按数据库排序补齐空行，再按相同顺序锁定全部目标。
    sqlx::query("INSERT INTO spend_ledgers (owner_kind,owner_id) SELECT * FROM unnest($1::smallint[],$2::text[])
        ORDER BY 1,2 ON CONFLICT (owner_kind,owner_id) DO NOTHING").bind(&kinds).bind(&ids).execute(&mut *tx).await?;
    let locked=sqlx::query("SELECT n,reset_policy,next_reset_at,now() AS at FROM spend_ledgers s
        JOIN unnest($1::smallint[],$2::text[]) WITH ORDINALITY d(owner_kind,owner_id,n) USING(owner_kind,owner_id)
        ORDER BY owner_kind,owner_id FOR UPDATE OF s").bind(&kinds).bind(&ids).fetch_all(&mut *tx).await?;
    ensure!(
        locked.len() == ids.len(),
        "spend ledger disappeared during settlement"
    );
    let mut resets = vec![None::<DateTime<Utc>>; ids.len()];
    let mut next = vec![None::<DateTime<Utc>>; ids.len()];
    for row in locked {
        let now: DateTime<Utc> = row.try_get("at")?;
        if let Some(due) = row.try_get::<Option<DateTime<Utc>>, _>("next_reset_at")?
            && due <= now
        {
            let Some(Json(policy)) =
                row.try_get::<Option<Json<SpendResetPolicy>>, _>("reset_policy")?
            else {
                tracing::warn!("due spend ledger has no reset policy; preserving balance");
                continue;
            };
            let (reset, deadline) = policy.rollover(due.timestamp(), now.timestamp())?;
            let index = ordinal(row.try_get("n")?, ids.len())?;
            resets[index] = Some(reset.parse()?);
            next[index] =
                Some(DateTime::from_timestamp_secs(deadline).context("invalid reset deadline")?);
        }
    }
    let changes:Vec<bool>=sqlx::query_scalar("MERGE INTO spend_ledgers s USING
        unnest($1::smallint[],$2::text[],$3::bigint[],$4::bigint[],$5::timestamptz[],$6::timestamptz[]) d(kind,id,custom,usd,reset,deadline)
        ON s.owner_kind=d.kind AND s.owner_id=d.id
        WHEN MATCHED AND d.reset IS NULL THEN UPDATE SET
        spent_custom_nanos=s.spent_custom_nanos+d.custom,
        spent_usd_unconverted_nanos=s.spent_usd_unconverted_nanos+d.usd,updated_at=now()
        WHEN MATCHED THEN UPDATE SET
        spent_custom_nanos=d.custom,spent_usd_unconverted_nanos=d.usd,
        reset_at=d.reset,next_reset_at=d.deadline,updated_at=now()
        RETURNING merge_action()='UPDATE' AND (OLD.owner_kind,OLD.owner_id)=(NEW.owner_kind,NEW.owner_id)
          AND NEW.spent_custom_nanos-d.custom=CASE WHEN d.reset IS NULL THEN OLD.spent_custom_nanos ELSE 0 END
          AND NEW.spent_usd_unconverted_nanos-d.usd=CASE WHEN d.reset IS NULL THEN OLD.spent_usd_unconverted_nanos ELSE 0 END")
        .bind(&kinds).bind(&ids).bind(custom).bind(usd).bind(resets).bind(next).fetch_all(&mut *tx).await?;
    ensure!(
        changes.len() == ids.len() && changes.iter().all(|&valid| valid),
        "incomplete spend merge"
    );
    Ok(())
}
