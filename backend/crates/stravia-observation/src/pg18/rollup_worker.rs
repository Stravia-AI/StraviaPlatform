//! 同一事务内删除已认领增量并更新两类桶。提交前失败会恢复队列和两个桶，提交后重启不会重复折叠。
use super::tier_b;
use sqlx::{Acquire, PgTransaction};
use std::time::Duration;
use stravia_db::DbPool;
use tokio::sync::watch;

const CLAIM:&str="SELECT id FROM stats_rollup_outbox WHERE source_kind=3
    AND NOT (payload ? '_dead') AND coalesce((payload->>'_retry_at')::timestamptz,'-infinity')<=now()
    ORDER BY id LIMIT 256 FOR UPDATE SKIP LOCKED";

// 每个结算事实分别贡献一次 API Key（无 Key 时项目或后端）用量和一次上游模型用量。
// owner 参与桶键，避免同一 Key 变更归属后把旧账转给新操作员。两个目标都按主键排序加锁。
const FOLD:&str="WITH claimed AS (
    DELETE FROM stats_rollup_outbox WHERE id=ANY($1) RETURNING bucket_start,payload
), facts AS MATERIALIZED (
    SELECT bucket_start,b.*,coalesce(provider_id,worker_id) AS backend_id,
        CASE WHEN api_key_id IS NOT NULL THEN 'api_key' WHEN project_id IS NOT NULL THEN 'project' ELSE backend_kind END AS scope,
        coalesce(api_key_id,project_id,provider_id,worker_id) AS entity
    FROM claimed CROSS JOIN LATERAL jsonb_to_record(payload) b(
        charged_at timestamptz,api_key_id text,project_id text,owner_user_id text,backend_kind text,
        provider_id text,worker_id text,upstream_model text,input_tokens bigint,output_tokens bigint,
        cache_read_tokens bigint,cache_write_tokens bigint,cost_basis text,cost_custom_nanos bigint,cost_usd_nanos bigint,
        billing_state text,billing_custom_nanos bigint,billing_usd_unconverted_nanos bigint)
), usage AS (
    INSERT INTO usage_rollups_15m AS u (scope,identity,bucket_start,entity_id,owner_user_id,label,
        upstream_request_count,input_tokens_sum,input_tokens_known,output_tokens_sum,output_tokens_known,
        cache_read_tokens_sum,cache_read_tokens_known,cache_write_tokens_sum,cache_write_tokens_known,last_used_at,
        cost_custom_nanos,cost_usd_unconverted_nanos,cost_known_count,cost_unknown_count,
        billing_custom_nanos,billing_usd_unconverted_nanos,billing_charged_count,billing_unknown_count)
    SELECT scope,jsonb_build_array(entity,owner_user_id)::text,bucket_start,entity,owner_user_id,entity,
        count(*),coalesce(sum(input_tokens),0),count(input_tokens),coalesce(sum(output_tokens),0),count(output_tokens),
        coalesce(sum(cache_read_tokens),0),count(cache_read_tokens),coalesce(sum(cache_write_tokens),0),count(cache_write_tokens),max(charged_at),
        coalesce(sum(cost_custom_nanos),0),coalesce(sum(cost_usd_nanos) FILTER (WHERE cost_custom_nanos IS NULL),0),
        count(cost_usd_nanos),count(*) FILTER (WHERE cost_basis IS NOT NULL AND cost_usd_nanos IS NULL),
        sum(billing_custom_nanos),sum(billing_usd_unconverted_nanos),count(*) FILTER (WHERE billing_state='charged'),count(*) FILTER (WHERE billing_state='unknown')
    FROM facts GROUP BY scope,entity,owner_user_id,bucket_start ORDER BY 1,2,3
    ON CONFLICT (scope,identity,bucket_start) DO UPDATE SET
        upstream_request_count=u.upstream_request_count+excluded.upstream_request_count,
        input_tokens_sum=u.input_tokens_sum+excluded.input_tokens_sum,input_tokens_known=u.input_tokens_known+excluded.input_tokens_known,
        output_tokens_sum=u.output_tokens_sum+excluded.output_tokens_sum,output_tokens_known=u.output_tokens_known+excluded.output_tokens_known,
        cache_read_tokens_sum=u.cache_read_tokens_sum+excluded.cache_read_tokens_sum,cache_read_tokens_known=u.cache_read_tokens_known+excluded.cache_read_tokens_known,
        cache_write_tokens_sum=u.cache_write_tokens_sum+excluded.cache_write_tokens_sum,cache_write_tokens_known=u.cache_write_tokens_known+excluded.cache_write_tokens_known,
        last_used_at=greatest(u.last_used_at,excluded.last_used_at),cost_custom_nanos=u.cost_custom_nanos+excluded.cost_custom_nanos,
        cost_usd_unconverted_nanos=u.cost_usd_unconverted_nanos+excluded.cost_usd_unconverted_nanos,
        cost_known_count=u.cost_known_count+excluded.cost_known_count,cost_unknown_count=u.cost_unknown_count+excluded.cost_unknown_count,
        billing_custom_nanos=u.billing_custom_nanos+excluded.billing_custom_nanos,
        billing_usd_unconverted_nanos=u.billing_usd_unconverted_nanos+excluded.billing_usd_unconverted_nanos,
        billing_charged_count=u.billing_charged_count+excluded.billing_charged_count,billing_unknown_count=u.billing_unknown_count+excluded.billing_unknown_count
)
INSERT INTO model_rollups_15m AS m (filter_scope,filter_id,model_kind,bucket_start,provider_id,model_key,label,request_count,
    input_tokens_sum,input_tokens_known,output_tokens_sum,output_tokens_known,
    cache_read_tokens_sum,cache_read_tokens_known,cache_write_tokens_sum,cache_write_tokens_known)
SELECT scope,entity,'upstream',bucket_start,backend_id,upstream_model,upstream_model,count(*),
    coalesce(sum(input_tokens),0),count(input_tokens),coalesce(sum(output_tokens),0),count(output_tokens),
    coalesce(sum(cache_read_tokens),0),count(cache_read_tokens),coalesce(sum(cache_write_tokens),0),count(cache_write_tokens)
FROM facts GROUP BY scope,entity,bucket_start,backend_id,upstream_model ORDER BY 1,2,3,4,5,6
ON CONFLICT (filter_scope,filter_id,model_kind,bucket_start,provider_id,model_key) DO UPDATE SET
    request_count=m.request_count+excluded.request_count,
    input_tokens_sum=m.input_tokens_sum+excluded.input_tokens_sum,input_tokens_known=m.input_tokens_known+excluded.input_tokens_known,
    output_tokens_sum=m.output_tokens_sum+excluded.output_tokens_sum,output_tokens_known=m.output_tokens_known+excluded.output_tokens_known,
    cache_read_tokens_sum=m.cache_read_tokens_sum+excluded.cache_read_tokens_sum,cache_read_tokens_known=m.cache_read_tokens_known+excluded.cache_read_tokens_known,
    cache_write_tokens_sum=m.cache_write_tokens_sum+excluded.cache_write_tokens_sum,cache_write_tokens_known=m.cache_write_tokens_known+excluded.cache_write_tokens_known";

#[derive(Clone)]
pub struct StatsRollupWorker {
    pool: DbPool,
}

impl StatsRollupWorker {
    pub fn new(pool: DbPool) -> Self {
        Self { pool }
    }

    /// 只消费本模块生成的 attempt。失败时在保存点内二分定位，单次事务仅提交一个成功子批或一条错误，
    /// 避免跨子批乱序加桶锁；原始 payload 与 SQLSTATE 留在队列，可修复后清除重试标记再投递。
    pub async fn fold_once(&self) -> Result<usize, sqlx::Error> {
        let mut tx = tier_b(&self.pool).await?;
        let ids: Vec<i64> = sqlx::query_scalar(CLAIM).fetch_all(&mut *tx).await?;
        let mut batch = &ids[..];
        while !batch.is_empty() {
            let mut sp = tx.begin().await?;
            match sqlx::query(FOLD).bind(batch).execute(&mut *sp).await {
                Ok(_) => {
                    sp.commit().await?;
                    break;
                }
                Err(sqlx::Error::Database(e)) => {
                    sp.rollback().await?;
                    let code = e.code().unwrap_or_default();
                    if !code.starts_with("22") && !code.starts_with("23") {
                        return Err(sqlx::Error::Database(e));
                    }
                    if batch.len() == 1 {
                        record_error(&mut tx, batch[0], &code).await?;
                        break;
                    }
                    batch = &batch[..batch.len() / 2];
                }
                Err(e) => return Err(e),
            }
        }
        tx.commit().await?;
        Ok(batch.len())
    }

    /// 停机前先关闭生产者，再发出 shutdown；延迟重试和死信保留在持久队列中。
    pub async fn run(&self, mut shutdown: watch::Receiver<bool>) -> Result<(), sqlx::Error> {
        let mut delay = Duration::from_millis(100);
        loop {
            match self.fold_once().await {
                Ok(n) => {
                    delay = Duration::from_millis(100);
                    if n != 0 {
                        continue;
                    }
                    if *shutdown.borrow() || shutdown.has_changed().is_err() {
                        return Ok(());
                    }
                }
                Err(e) => {
                    if *shutdown.borrow() || shutdown.has_changed().is_err() {
                        return Err(e);
                    }
                    tracing::warn!(error=%e,"rollup transaction failed; retrying");
                    delay = (delay * 2).min(Duration::from_secs(30));
                }
            }
            tokio::select! { _=tokio::time::sleep(delay)=>{}, _=shutdown.changed()=>{} }
        }
    }
}

async fn record_error(tx: &mut PgTransaction<'_>, id: i64, code: &str) -> Result<(), sqlx::Error> {
    let tries:i32=sqlx::query_scalar("WITH retry AS (SELECT coalesce((payload->>'_tries')::integer,0)+1 AS n FROM stats_rollup_outbox WHERE id=$1)
        UPDATE stats_rollup_outbox SET payload=payload || jsonb_build_object('_tries',n,'_sqlstate',$2::text,
            '_retry_at',now()+make_interval(secs=>power(2,n))) || CASE WHEN n>=5 THEN '{\"_dead\":true}'::jsonb ELSE '{}'::jsonb END
        FROM retry WHERE id=$1 RETURNING n").bind(id).bind(code).fetch_one(&mut **tx).await?;
    tracing::warn!(
        id,
        code,
        tries,
        dead = tries >= 5,
        "rollup delta retained after data error"
    );
    Ok(())
}
