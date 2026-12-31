//! PG 18 额度快照、可丢失的采样历史与不可丢失的重置账本。
//! 暂停窗口与账号冻结仍由同一 Store 的 ProviderStore 实现负责。
use super::{Pg18DomainStore, map_sqlx_error};
use chrono::{DateTime, SubsecRound, TimeDelta, Utc};
use rust_decimal::Decimal;
use serde_json::Value;
use stravia_runtime_contract::db::DbError;

// 迁移保留的哈希键快照必须整批写入，恢复时只读取同一采样时刻的读数。
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct AllowanceSample {
    pub id: String,
    pub provider_id: String,
    pub allowance_key: String,
    pub sampled_at: i64,
    pub used_value: Option<f64>,
    pub remaining_value: Option<f64>,
    pub limit_value: Option<f64>,
    pub used_percent: Option<f64>,
    pub amount_unit: Option<String>,
    pub currency: Option<String>,
    pub reset_at: Option<i64>,
}

const EXPIRED: &str =
    "DELETE FROM provider_allowance_samples WHERE sampled_at < to_timestamp($1::bigint/1000.0)";
impl AllowanceSample {
    pub async fn record(pool: &sqlx::PgPool, samples: Vec<Self>) -> sqlx::Result<()> {
        let mut transaction = pool.begin().await?;
        // 同批通常只有一个 Provider；持锁至整批提交，避免删除侧清理后留下孤行。
        let providers: std::collections::BTreeSet<_> =
            samples.iter().map(|s| s.provider_id.as_str()).collect();
        for id in providers {
            sqlx::query("SELECT id FROM providers WHERE id=$1 FOR KEY SHARE")
                .bind(id)
                .fetch_one(&mut *transaction)
                .await?;
        }
        for sample in samples {
            sqlx::query(
                        "INSERT INTO provider_allowance_samples (
                            id, provider_id, allowance_key, sampled_at, used_value,
                            remaining_value, limit_value, used_percent, amount_unit,
                            currency, reset_at
                         ) VALUES ($1, $2, $3, to_timestamp($4::bigint/1000.0), $5, $6, $7, $8, $9, $10, to_timestamp($11::bigint/1000.0))",
                    )
                    .bind(sample.id)
                    .bind(sample.provider_id)
                    .bind(sample.allowance_key)
                    .bind(sample.sampled_at)
                    .bind(sample.used_value)
                    .bind(sample.remaining_value)
                    .bind(sample.limit_value)
                    .bind(sample.used_percent)
                    .bind(sample.amount_unit)
                    .bind(sample.currency)
                    .bind(sample.reset_at)
                    .execute(&mut *transaction)
                    .await?;
        }
        // 过期数据由独立的 cleanup 周期回收，不延长快照写事务。
        transaction.commit().await?;
        Ok(())
    }
    pub async fn cleanup(pool: &sqlx::PgPool, cutoff: i64) -> sqlx::Result<()> {
        sqlx::query(EXPIRED).bind(cutoff).execute(pool).await?;
        Ok(())
    }
    pub async fn latest(
        pool: &sqlx::PgPool,
        provider: &str,
        since: i64,
    ) -> sqlx::Result<Vec<Self>> {
        sqlx::query_as("SELECT id, provider_id, allowance_key, (extract(epoch FROM sampled_at)*1000)::bigint AS sampled_at, used_value,
            remaining_value, limit_value, used_percent, amount_unit,currency, (extract(epoch FROM reset_at)*1000)::bigint AS reset_at
            FROM provider_allowance_samples WHERE provider_id=$1 AND sampled_at=(SELECT max(sampled_at) FROM provider_allowance_samples WHERE provider_id=$1 AND sampled_at>=to_timestamp($2::bigint/1000.0))")
            .bind(provider).bind(since).fetch_all(pool).await
    }
    pub async fn history(
        pool: &sqlx::PgPool,
        provider: &str,
        key: &str,
        since: i64,
    ) -> sqlx::Result<Vec<Self>> {
        sqlx::query_as("SELECT id, provider_id, allowance_key, (extract(epoch FROM sampled_at)*1000)::bigint AS sampled_at, used_value,
            remaining_value, limit_value, used_percent, amount_unit,currency, (extract(epoch FROM reset_at)*1000)::bigint AS reset_at
            FROM provider_allowance_samples WHERE provider_id=$1 AND allowance_key=$2 AND sampled_at>=to_timestamp($3::bigint/1000.0) ORDER BY sampled_at,id")
            .bind(provider).bind(key).bind(since).fetch_all(pool).await
    }
}

#[derive(Debug, PartialEq, sqlx::FromRow)]
pub struct Latest {
    pub provider_id: String,
    pub account_identity: String,
    pub snapshot: Value,
    pub sampled_at: DateTime<Utc>,
    pub next_refresh_at: DateTime<Utc>,
    pub backoff_until: Option<DateTime<Utc>>,
    pub lease_owner: Option<String>,
    pub lease_until: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct Sample {
    pub provider_id: String,
    pub account_identity: String,
    pub model_id: Option<String>,
    pub raw_item_key: String,
    pub item_kind: String,
    pub window_seconds: Option<i64>,
    pub pool_group: Option<String>,
    pub condition: Option<String>,
    pub item_state: String,
    pub reset_mode: Option<String>,
    pub event_kind: String,
    pub used_value: Option<Decimal>,
    pub remaining_value: Option<Decimal>,
    pub limit_value: Option<Decimal>,
    pub used_percent: Option<Decimal>,
    pub amount_unit: Option<String>,
    pub currency: Option<String>,
    pub reset_at: Option<DateTime<Utc>>,
    pub sampled_at: DateTime<Utc>,
}

#[derive(Debug, PartialEq, sqlx::FromRow)]
pub struct ResetBaseline {
    pub provider_id: String,
    pub account_identity: String,
    pub snapshot: Value,
    pub remaining_value: Option<Decimal>,
    pub sampled_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, PartialEq, sqlx::FromRow)]
pub struct ResetRequest {
    pub status: String,
    pub result: Option<Value>,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

#[derive(Debug, PartialEq)]
pub enum ResetGrant {
    Granted,
    Replay(ResetRequest),
}

pub enum ResetOutcome {
    Succeeded(Value),
    Failed(Value),
}

impl Pg18DomainStore {
    pub async fn latest_allowance(&self, provider: &str) -> Result<Option<Latest>, DbError> {
        sqlx::query_as("SELECT * FROM provider_allowance_latest WHERE provider_id=$1")
            .bind(provider)
            .fetch_optional(self.pool.primary())
            .await
            .map_err(map_sqlx_error)
    }

    /// 手动写入不带租约，仅可覆盖无租约或租约已过期的行。后台刷新必须携带
    /// 认领时返回的 owner 和截止时间，拒绝过期或已被接管的结果。成功后释放租约。
    pub async fn save_latest_allowance(&self, row: &Latest) -> Result<bool, DbError> {
        if row.lease_owner.is_some() != row.lease_until.is_some() {
            return Err(DbError::Other("invalid refresh lease".into()));
        }
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        let result = sqlx::query(
            "INSERT INTO provider_allowance_latest AS l
             (provider_id,account_identity,snapshot,sampled_at,next_refresh_at,backoff_until)
             SELECT $1,$2,$3,$4,$5,$6 WHERE ($7::text IS NULL AND $8::timestamptz IS NULL)
                OR EXISTS (SELECT FROM provider_allowance_latest WHERE provider_id=$1
                           AND lease_owner=$7 AND lease_until=$8 AND lease_until>now() FOR UPDATE)
             ON CONFLICT (provider_id) DO UPDATE SET account_identity=excluded.account_identity,
                snapshot=excluded.snapshot,sampled_at=excluded.sampled_at,
                next_refresh_at=excluded.next_refresh_at,backoff_until=excluded.backoff_until,
                lease_owner=NULL,lease_until=NULL
             WHERE l.sampled_at<=excluded.sampled_at AND (
                 ($7 IS NULL AND (l.lease_until IS NULL OR l.lease_until<=now()))
                 OR (l.lease_owner=$7 AND l.lease_until=$8 AND l.lease_until>now())
             )",
        )
        .bind(&row.provider_id)
        .bind(&row.account_identity)
        .bind(&row.snapshot)
        .bind(row.sampled_at)
        .bind(row.next_refresh_at)
        .bind(row.backoff_until)
        .bind(&row.lease_owner)
        .bind(row.lease_until)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        if result.rows_affected() == 1 {
            super::routing_availability::publish_availability_changed(&mut tx).await?;
        }
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn claim_allowance_refreshes(
        &self,
        owner: &str,
        ttl: TimeDelta,
        limit: u32,
    ) -> Result<Vec<Latest>, DbError> {
        if owner.is_empty() || ttl.num_milliseconds() <= 0 {
            return Err(DbError::Other("invalid refresh lease".into()));
        }
        sqlx::query_as(
            "WITH due AS (
                SELECT provider_id FROM provider_allowance_latest
                WHERE next_refresh_at<=now() AND (backoff_until IS NULL OR backoff_until<=now())
                  AND (lease_until IS NULL OR lease_until<=now())
                ORDER BY next_refresh_at,provider_id LIMIT $1 FOR UPDATE SKIP LOCKED
             ) UPDATE provider_allowance_latest l SET lease_owner=$2,
                 lease_until=now()+$3::bigint*interval '1 millisecond'
               FROM due WHERE l.provider_id=due.provider_id RETURNING l.*",
        )
        .bind(i64::from(limit))
        .bind(owner)
        .bind(ttl.num_milliseconds())
        .fetch_all(self.pool.primary())
        .await
        .map_err(map_sqlx_error)
    }

    /// 同一 provider 的采样串行比较上次落盘值，不依赖进程缓存或热快照的写入次序。
    pub async fn record_allowance_sample(
        &self,
        s: &Sample,
        heartbeat: TimeDelta,
    ) -> Result<bool, DbError> {
        if heartbeat <= TimeDelta::zero() {
            return Err(DbError::Other("invalid heartbeat interval".into()));
        }
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        sqlx::query("SET LOCAL synchronous_commit = off")
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;
        // 在持锁查询中取数据库时钟，下一条语句直接绑定常量以便规划期裁剪。
        let history_since: DateTime<Utc> = sqlx::query_scalar(
            "SELECT now() - interval '30 days' FROM providers WHERE id=$1 FOR NO KEY UPDATE",
        )
        .bind(&s.provider_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|err| match err {
            sqlx::Error::RowNotFound => DbError::ForeignKeyViolation {
                constraint: None,
                message: "allowance sample provider does not exist".into(),
            },
            other => map_sqlx_error(other),
        })?;
        // 长期无采样时以本次值建立新基线；迟到样本和超长心跳仍须覆盖整个去重窗口。
        let dedup_since = s
            .sampled_at
            .checked_sub_signed(heartbeat)
            .ok_or_else(|| DbError::Other("invalid heartbeat interval".into()))?;
        let previous: Option<Sample> = sqlx::query_as(
            "SELECT * FROM provider_allowance_samples_v2
             WHERE provider_id=$1 AND account_identity=$2 AND raw_item_key=$3
               AND model_id IS NOT DISTINCT FROM $4 AND item_kind=$5
               AND window_seconds IS NOT DISTINCT FROM $6 AND pool_group IS NOT DISTINCT FROM $7
               AND sampled_at >= $8
             ORDER BY sampled_at DESC,id DESC LIMIT 1",
        )
        .bind(&s.provider_id)
        .bind(&s.account_identity)
        .bind(&s.raw_item_key)
        .bind(&s.model_id)
        .bind(&s.item_kind)
        .bind(s.window_seconds)
        .bind(&s.pool_group)
        .bind(history_since.min(dedup_since))
        .persistent(false)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        let mut is_heartbeat = false;
        if let Some(mut prev) = previous {
            // PG TIMESTAMPTZ 只存微秒，避免回读后把纳秒尾差误判为变点。
            let elapsed = s.sampled_at.trunc_subsecs(6) - prev.sampled_at;
            prev.sampled_at = s.sampled_at;
            if prev.reset_at == s.reset_at.map(|at| at.trunc_subsecs(6)) {
                prev.reset_at = s.reset_at;
            }
            is_heartbeat = prev == *s;
            if elapsed < TimeDelta::zero() || (is_heartbeat && elapsed < heartbeat) {
                tx.commit().await.map_err(map_sqlx_error)?;
                return Ok(false);
            }
        }
        sqlx::query(
            "INSERT INTO provider_allowance_samples_v2
             (provider_id,account_identity,model_id,raw_item_key,item_kind,window_seconds,pool_group,
              condition,item_state,reset_mode,event_kind,used_value,remaining_value,limit_value,
              used_percent,amount_unit,currency,reset_at,sampled_at,is_heartbeat)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20)",
        )
        .bind(&s.provider_id)
        .bind(&s.account_identity)
        .bind(&s.model_id)
        .bind(&s.raw_item_key)
        .bind(&s.item_kind)
        .bind(s.window_seconds)
        .bind(&s.pool_group)
        .bind(&s.condition)
        .bind(&s.item_state)
        .bind(&s.reset_mode)
        .bind(&s.event_kind)
        .bind(s.used_value)
        .bind(s.remaining_value)
        .bind(s.limit_value)
        .bind(s.used_percent)
        .bind(&s.amount_unit)
        .bind(&s.currency)
        .bind(s.reset_at)
        .bind(s.sampled_at)
        .bind(is_heartbeat)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(true)
    }

    /// 仅复合主键冲突可重放。不同请求争抢同一 provider 时保留部分唯一索引的 23505。
    pub async fn begin_allowance_reset(
        &self,
        provider: &str,
        request: &str,
    ) -> Result<ResetGrant, DbError> {
        if request.trim().is_empty() {
            return Err(DbError::Other("invalid reset request_id".into()));
        }
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        let inserted = sqlx::query(
            "INSERT INTO provider_allowance_reset_requests(provider_id,request_id) VALUES ($1,$2)
             ON CONFLICT (provider_id,request_id) DO NOTHING",
        )
        .bind(provider)
        .bind(request)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        let grant = if inserted.rows_affected() == 1 {
            ResetGrant::Granted
        } else {
            let existing = sqlx::query_as(
                "SELECT * FROM provider_allowance_reset_requests
                 WHERE provider_id=$1 AND request_id=$2",
            )
            .bind(provider)
            .bind(request)
            .fetch_one(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;
            ResetGrant::Replay(existing)
        };
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(grant)
    }

    pub async fn finish_allowance_reset(
        &self,
        provider: &str,
        request: &str,
        outcome: ResetOutcome,
    ) -> Result<bool, DbError> {
        let (status, value) = match outcome {
            ResetOutcome::Succeeded(v) => ("succeeded", v),
            ResetOutcome::Failed(v) => ("failed", v),
        };
        let updated = sqlx::query(
            "UPDATE provider_allowance_reset_requests SET status=$3,result=$4,finished_at=now()
             WHERE provider_id=$1 AND request_id=$2 AND status='in_flight'",
        )
        .bind(provider)
        .bind(request)
        .bind(status)
        .bind(value)
        .execute(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        Ok(updated.rows_affected() == 1)
    }

    pub async fn save_reset_baseline(&self, row: &ResetBaseline) -> Result<bool, DbError> {
        let result = sqlx::query(
            "INSERT INTO provider_allowance_reset_baselines AS b
             (provider_id,account_identity,snapshot,remaining_value,sampled_at,expires_at)
             VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT (provider_id) DO UPDATE SET
             account_identity=excluded.account_identity,snapshot=excluded.snapshot,
             remaining_value=excluded.remaining_value,sampled_at=excluded.sampled_at,expires_at=excluded.expires_at
             WHERE b.sampled_at<=excluded.sampled_at",
        )
        .bind(&row.provider_id)
        .bind(&row.account_identity)
        .bind(&row.snapshot)
        .bind(row.remaining_value)
        .bind(row.sampled_at)
        .bind(row.expires_at)
        .execute(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn reset_baseline(
        &self,
        provider: &str,
        identity: &str,
    ) -> Result<Option<ResetBaseline>, DbError> {
        sqlx::query_as(
            "SELECT * FROM provider_allowance_reset_baselines
             WHERE provider_id=$1 AND account_identity=$2 AND expires_at>now()",
        )
        .bind(provider)
        .bind(identity)
        .fetch_optional(self.pool.primary())
        .await
        .map_err(map_sqlx_error)
    }

    pub async fn delete_reset_baseline(&self, row: &ResetBaseline) -> Result<bool, DbError> {
        let result = sqlx::query(
            "DELETE FROM provider_allowance_reset_baselines
             WHERE provider_id=$1 AND account_identity=$2 AND sampled_at=$3",
        )
        .bind(&row.provider_id)
        .bind(&row.account_identity)
        .bind(row.sampled_at)
        .execute(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        Ok(result.rows_affected() == 1)
    }
}

#[cfg(test)]
#[tokio::test]
#[ignore = "pg18"]
async fn allowance_stale_history_and_missing_provider() -> anyhow::Result<()> {
    let db = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let pool = db.pool().primary();
    let old = Utc::now() - TimeDelta::days(31);
    let spec = stravia_db::partition_maintainer::CE_MONTHLY_PARTITION_TABLES
        .iter()
        .find(|s| s.parent_table == "provider_allowance_samples_v2")
        .unwrap();
    db.pool()
        .partition_maintainer()
        .ensure_monthly_partitions(spec, old)
        .await?;
    sqlx::query("INSERT INTO providers(id,name,protocol,base_url,api_key) VALUES ('a','a','openai','https://example.invalid','')").execute(pool).await?;
    let mut sample: Sample = sqlx::query_as("INSERT INTO provider_allowance_samples_v2(provider_id,account_identity,raw_item_key,item_kind,item_state,event_kind,sampled_at,is_heartbeat) VALUES ('a','acct','daily','credits','active','refresh',$1,false) RETURNING *").bind(old).fetch_one(pool).await?;
    let heartbeat = TimeDelta::minutes(5);
    assert!(!store.record_allowance_sample(&sample, heartbeat).await?);
    sample.sampled_at = Utc::now();
    assert!(
        !store
            .record_allowance_sample(&sample, TimeDelta::days(32))
            .await?
    );
    assert!(store.record_allowance_sample(&sample, heartbeat).await?);
    assert!(!sqlx::query_scalar::<_, bool>("SELECT is_heartbeat FROM provider_allowance_samples_v2 ORDER BY sampled_at DESC LIMIT 1").fetch_one(pool).await?);
    let legacy = AllowanceSample {
        id: "legacy".into(),
        provider_id: "a".into(),
        allowance_key: "daily".into(),
        sampled_at: sample.sampled_at.timestamp_millis(),
        used_value: Some(1.0),
        remaining_value: None,
        limit_value: None,
        used_percent: None,
        amount_unit: None,
        currency: None,
        reset_at: None,
    };
    let sample_pool = sqlx::PgPool::from_native(pool.clone());
    AllowanceSample::record(&sample_pool, vec![legacy.clone()]).await?;
    let mut deletion = pool.begin().await?;
    sqlx::query("DELETE FROM providers WHERE id='a'")
        .execute(&mut *deletion)
        .await?;
    // 等两个写入都确实阻塞在主体锁上再提交删除；不靠调度顺序碰运气。
    let commit = async {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while sqlx::query_scalar::<_, i64>("SELECT count(DISTINCT pid) FROM pg_locks WHERE NOT granted AND pg_backend_pid()=ANY(pg_blocking_pids(pid))")
                .fetch_one(&mut *deletion).await? < 2 {}
            deletion.commit().await
        }).await??;
        Ok::<_, anyhow::Error>(())
    };
    let (deleted, old_write, new_write) = tokio::join!(
        commit,
        AllowanceSample::record(&sample_pool, vec![legacy]),
        store.record_allowance_sample(&sample, heartbeat)
    );
    deleted?;
    assert!(matches!(old_write, Err(sqlx::Error::RowNotFound)));
    assert!(matches!(
        new_write,
        Err(DbError::ForeignKeyViolation { .. })
    ));
    assert!(sqlx::query_scalar::<_, bool>("SELECT NOT EXISTS (SELECT FROM provider_allowance_samples WHERE provider_id='a') AND NOT EXISTS (SELECT FROM provider_allowance_samples_v2 WHERE provider_id='a')").fetch_one(pool).await?);
    db.cleanup().await?;
    Ok(())
}
