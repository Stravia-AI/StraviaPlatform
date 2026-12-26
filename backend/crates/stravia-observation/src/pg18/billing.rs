//! 计费只依赖结算快照；观测分区过期、密钥改绑或删除不改变历史归属。
use crate::{
    billing::{Amount, AttemptAmounts, BillingOutcome},
    spend_reset::SpendResetPolicy,
};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{PgTransaction, Row, types::Json};
use std::collections::BTreeMap;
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
    fn payload(&self) -> Result<Json<serde_json::Value>> {
        let (state, custom, usd) = self.charge();
        ensure!(custom >= 0 && usd >= 0, "negative charge");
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
        p - ARRAY['interaction_id','run_id','attempt_id'] FROM batch JOIN inserted USING(charged_at,attempt_id)
) SELECT n FROM batch JOIN inserted USING(charged_at,attempt_id)";

pub async fn settle(pool: &DbPool, entries: &[AttemptUsage]) -> Result<usize> {
    if entries.is_empty() {
        return Ok(0);
    }
    let payloads = entries
        .iter()
        .map(AttemptUsage::payload)
        .collect::<Result<Vec<_>>>()?;
    let mut tx = pool.primary().begin().await?;
    sqlx::query("SET LOCAL synchronous_commit = on")
        .execute(&mut *tx)
        .await?;
    let accepted: Vec<i64> = sqlx::query_scalar(ENQUEUE)
        .bind(payloads)
        .fetch_all(&mut *tx)
        .await?;
    let mut deltas = BTreeMap::new();
    for &index in &accepted {
        let entry = &entries[index as usize - 1];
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
        credit(&mut tx, deltas).await?;
    }
    tx.commit().await?;
    Ok(accepted.len())
}

async fn credit(
    tx: &mut PgTransaction<'_>,
    deltas: BTreeMap<(i16, &str), (i64, i64)>,
) -> Result<()> {
    let ((kinds, ids), (custom, usd)): ((Vec<_>, Vec<_>), (Vec<_>, Vec<_>)) =
        deltas.into_iter().unzip();
    // MERGE 对并发创建没有 ON CONFLICT 语义。先按数据库排序补齐空行，再按相同顺序锁定全部目标。
    sqlx::query("INSERT INTO spend_ledgers (owner_kind,owner_id) SELECT * FROM unnest($1::smallint[],$2::text[])
        ORDER BY 1,2 ON CONFLICT (owner_kind,owner_id) DO NOTHING").bind(&kinds).bind(&ids).execute(&mut **tx).await?;
    let locked=sqlx::query("SELECT n,reset_policy,next_reset_at,now() AS at FROM spend_ledgers s
        JOIN unnest($1::smallint[],$2::text[]) WITH ORDINALITY d(owner_kind,owner_id,n) USING(owner_kind,owner_id)
        ORDER BY owner_kind,owner_id FOR UPDATE OF s").bind(&kinds).bind(&ids).fetch_all(&mut **tx).await?;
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
            let Json(policy): Json<SpendResetPolicy> = row.try_get("reset_policy")?;
            let (reset, deadline) = policy.rollover(due.timestamp(), now.timestamp())?;
            let index = row.try_get::<i64, _>("n")? as usize - 1;
            resets[index] = Some(reset.parse()?);
            next[index] =
                Some(DateTime::from_timestamp_secs(deadline).context("invalid reset deadline")?);
        }
    }
    let changes=sqlx::query("MERGE INTO spend_ledgers s USING
        unnest($1::smallint[],$2::text[],$3::bigint[],$4::bigint[],$5::timestamptz[],$6::timestamptz[]) d(kind,id,custom,usd,reset,deadline)
        ON s.owner_kind=d.kind AND s.owner_id=d.id
        WHEN MATCHED THEN UPDATE SET
        spent_custom_nanos=(CASE WHEN d.reset IS NULL THEN s.spent_custom_nanos ELSE 0 END)+d.custom,
        spent_usd_unconverted_nanos=(CASE WHEN d.reset IS NULL THEN s.spent_usd_unconverted_nanos ELSE 0 END)+d.usd,
        reset_at=coalesce(d.reset,s.reset_at),next_reset_at=coalesce(d.deadline,s.next_reset_at),updated_at=now()
        RETURNING merge_action(), OLD.*, NEW.*")
        .bind(&kinds).bind(&ids).bind(custom).bind(usd).bind(resets).bind(next).fetch_all(&mut **tx).await?;
    ensure!(changes.len() == ids.len(), "incomplete spend merge");
    Ok(())
}
