//! 同一事务内删除已认领增量并更新两类桶。提交前失败会恢复队列和两个桶，提交后重启不会重复折叠。
use sqlx::{PgPool, Postgres, Transaction};
use std::time::Duration;
use stravia_db::DbPool;
use tokio::sync::watch;

const CLAIM:&str="SELECT id FROM stats_rollup_outbox
    WHERE NOT (payload ? '_dead') AND coalesce((payload->>'_retry_at')::timestamptz,'-infinity')<=now()
    ORDER BY id LIMIT 256 FOR UPDATE SKIP LOCKED";

// attempt 只贡献上游请求，逻辑请求由 run/turn 计数。与历史桶使用相同的裸 ID 和空串哨兵。
// 两类桶都按主键排序加锁；只有个人 Key 边际桶记录不可换绑的归属快照。
const FOLD:&str="WITH claimed AS (
    DELETE FROM stats_rollup_outbox WHERE id=ANY($1) RETURNING source_kind,bucket_start,payload
), facts AS MATERIALIZED (
    SELECT source_kind,bucket_start,b.*,coalesce(provider_id,worker_id) AS backend_id,
        source_kind=3 AND coalesce(status,'completed')='completed' AS success,
        source_kind=3 AND status='failed' AND error_source='upstream' AS upstream_error,
        coalesce(route_purpose,'inference')='inference' AS inference,
        CASE WHEN input_tokens IS NOT NULL AND (cache_read_tokens IS NOT NULL OR route_purpose<>'inference')
            THEN greatest(input_tokens-coalesce(cache_read_tokens,0),0) END AS net_input
    FROM claimed CROSS JOIN LATERAL jsonb_to_record(payload) b(
        terminal boolean,failed boolean,recovered boolean,known boolean,cli_user_id text,
        api_key_name text,project_name text,backend_name text,model_display_name text,
        status text,error_source text,route_purpose text,duration_ms bigint,first_token_ms bigint,
        reasoning_tokens bigint,image_count bigint,input_characters bigint,audio_duration_ms bigint,
        charged_at timestamptz,api_key_id text,project_id text,owner_user_id text,backend_kind text,
        provider_id text,worker_id text,route_id text,upstream_model text,input_tokens bigint,output_tokens bigint,
        cache_read_tokens bigint,cache_write_tokens bigint,cost_basis text,cost_custom_nanos bigint,cost_usd_nanos bigint,
        billing_state text,billing_custom_nanos bigint,billing_usd_unconverted_nanos bigint)
), usage AS (
    INSERT INTO usage_rollups_15m AS u (scope,identity,bucket_start,entity_id,owner_user_id,label,
        request_count,terminal_request_count,failed_request_count,recovered_request_count,recovery_known_request_count,
        upstream_error_count,reasoning_tokens_sum,reasoning_tokens_known,
        duration_ms_sum,duration_ms_count,first_token_ms_sum,first_token_ms_count,
        successful_attempt_count,successful_output_known_count,successful_duration_known_count,
        successful_output_sum,successful_duration_sum,tps_excluded_attempt_count,
        image_count_sum,input_characters_sum,audio_duration_ms_sum,audio_duration_known_count,
        upstream_request_count,input_tokens_sum,input_tokens_known,output_tokens_sum,output_tokens_known,
        cache_read_tokens_sum,cache_read_tokens_known,cache_write_tokens_sum,cache_write_tokens_known,last_used_at,
        cost_custom_nanos,cost_usd_unconverted_nanos,cost_known_count,cost_unknown_count,
        payg_cost_custom_nanos,payg_cost_usd_unconverted_nanos,payg_cost_known_count,payg_cost_unknown_count,
        billing_custom_nanos,billing_usd_unconverted_nanos,billing_charged_count,billing_unknown_count)
    SELECT scope,entity,bucket_start,nullif(entity,''),max(owner_user_id) FILTER (WHERE scope='api_key'),coalesce(max(nullif(name,'')),entity),
        count(*) FILTER (WHERE source_kind<>3 AND terminal IS NULL AND duration_ms IS NULL),count(*) FILTER (WHERE terminal),
        count(*) FILTER (WHERE failed),count(*) FILTER (WHERE recovered),count(*) FILTER (WHERE known),
        count(*) FILTER (WHERE scope<>'model' AND upstream_error),
        coalesce(sum(reasoning_tokens) FILTER (WHERE success),0),count(reasoning_tokens) FILTER (WHERE success),
        coalesce(sum(duration_ms) FILTER (WHERE source_kind=2 OR scope IN ('provider','worker')),0),
        count(duration_ms) FILTER (WHERE source_kind=2 OR scope IN ('provider','worker')),
        coalesce(sum(first_token_ms) FILTER (WHERE success),0),count(first_token_ms) FILTER (WHERE success),
        count(*) FILTER (WHERE success),count(output_tokens) FILTER (WHERE success AND inference),
        count(duration_ms) FILTER (WHERE success AND inference AND output_tokens IS NOT NULL),
        coalesce(sum(output_tokens) FILTER (WHERE success AND inference),0),
        coalesce(sum(duration_ms) FILTER (WHERE success AND inference AND output_tokens IS NOT NULL),0),
        count(*) FILTER (WHERE success AND NOT inference),coalesce(sum(image_count) FILTER (WHERE success),0),
        coalesce(sum(input_characters) FILTER (WHERE success),0),coalesce(sum(audio_duration_ms) FILTER (WHERE success),0),
        count(audio_duration_ms) FILTER (WHERE success),
        count(*) FILTER (WHERE scope<>'model' AND (success OR upstream_error)),
        coalesce(sum(net_input) FILTER (WHERE success),0),count(net_input) FILTER (WHERE success),
        coalesce(sum(output_tokens) FILTER (WHERE success),0),count(output_tokens) FILTER (WHERE success),
        coalesce(sum(cache_read_tokens) FILTER (WHERE success),0),count(cache_read_tokens) FILTER (WHERE success),
        coalesce(sum(cache_write_tokens) FILTER (WHERE success),0),count(cache_write_tokens) FILTER (WHERE success),max(charged_at),
        coalesce(sum(cost_custom_nanos),0),coalesce(sum(cost_usd_nanos) FILTER (WHERE cost_custom_nanos IS NULL),0),
        count(cost_usd_nanos),count(*) FILTER (WHERE cost_basis IS NOT NULL AND cost_usd_nanos IS NULL),
        coalesce(sum(cost_custom_nanos) FILTER (WHERE cost_basis='usage'),0),
        coalesce(sum(cost_usd_nanos) FILTER (WHERE cost_basis='usage' AND cost_custom_nanos IS NULL),0),
        count(cost_usd_nanos) FILTER (WHERE cost_basis='usage'),count(*) FILTER (WHERE cost_basis='usage' AND cost_usd_nanos IS NULL),
        coalesce(sum(billing_custom_nanos),0),coalesce(sum(billing_usd_unconverted_nanos),0),count(*) FILTER (WHERE billing_state='charged'),count(*) FILTER (WHERE billing_state='unknown')
    FROM facts CROSS JOIN LATERAL (VALUES
        ('global',CASE WHEN (source_kind<>2 OR duration_ms IS NOT NULL) AND (source_kind<>1 OR backend_kind IS NULL) THEN '' END,NULL),
        ('model',route_id,model_display_name),('api_key',CASE WHEN cli_user_id IS NULL THEN api_key_id END,api_key_name),
        ('cli',cli_user_id,NULL),('project',project_id,project_name),
        ('project_cli:'||project_id,cli_user_id,NULL),
        ('project_api_key:'||project_id,CASE WHEN cli_user_id IS NULL AND source_kind<>1 THEN api_key_id END,api_key_name),
        (backend_kind,backend_id,backend_name)) d(scope,entity,name)
    WHERE scope IS NOT NULL AND entity IS NOT NULL GROUP BY scope,entity,bucket_start ORDER BY 1,2,3
    ON CONFLICT (scope,identity,bucket_start) DO UPDATE SET
        label=CASE WHEN excluded.label<>excluded.identity THEN excluded.label ELSE u.label END,
        request_count=u.request_count+excluded.request_count,
        terminal_request_count=u.terminal_request_count+excluded.terminal_request_count,
        failed_request_count=u.failed_request_count+excluded.failed_request_count,
        recovered_request_count=u.recovered_request_count+excluded.recovered_request_count,
        recovery_known_request_count=u.recovery_known_request_count+excluded.recovery_known_request_count,
        upstream_error_count=u.upstream_error_count+excluded.upstream_error_count,
        reasoning_tokens_sum=u.reasoning_tokens_sum+excluded.reasoning_tokens_sum,
        reasoning_tokens_known=u.reasoning_tokens_known+excluded.reasoning_tokens_known,
        duration_ms_sum=u.duration_ms_sum+excluded.duration_ms_sum,duration_ms_count=u.duration_ms_count+excluded.duration_ms_count,
        first_token_ms_sum=u.first_token_ms_sum+excluded.first_token_ms_sum,first_token_ms_count=u.first_token_ms_count+excluded.first_token_ms_count,
        successful_attempt_count=u.successful_attempt_count+excluded.successful_attempt_count,
        successful_output_known_count=u.successful_output_known_count+excluded.successful_output_known_count,
        successful_duration_known_count=u.successful_duration_known_count+excluded.successful_duration_known_count,
        successful_output_sum=u.successful_output_sum+excluded.successful_output_sum,
        successful_duration_sum=u.successful_duration_sum+excluded.successful_duration_sum,
        tps_excluded_attempt_count=u.tps_excluded_attempt_count+excluded.tps_excluded_attempt_count,
        image_count_sum=u.image_count_sum+excluded.image_count_sum,input_characters_sum=u.input_characters_sum+excluded.input_characters_sum,
        audio_duration_ms_sum=u.audio_duration_ms_sum+excluded.audio_duration_ms_sum,audio_duration_known_count=u.audio_duration_known_count+excluded.audio_duration_known_count,
        upstream_request_count=u.upstream_request_count+excluded.upstream_request_count,
        input_tokens_sum=u.input_tokens_sum+excluded.input_tokens_sum,input_tokens_known=u.input_tokens_known+excluded.input_tokens_known,
        output_tokens_sum=u.output_tokens_sum+excluded.output_tokens_sum,output_tokens_known=u.output_tokens_known+excluded.output_tokens_known,
        cache_read_tokens_sum=u.cache_read_tokens_sum+excluded.cache_read_tokens_sum,cache_read_tokens_known=u.cache_read_tokens_known+excluded.cache_read_tokens_known,
        cache_write_tokens_sum=u.cache_write_tokens_sum+excluded.cache_write_tokens_sum,cache_write_tokens_known=u.cache_write_tokens_known+excluded.cache_write_tokens_known,
        last_used_at=greatest(u.last_used_at,excluded.last_used_at),cost_custom_nanos=u.cost_custom_nanos+excluded.cost_custom_nanos,
        cost_usd_unconverted_nanos=u.cost_usd_unconverted_nanos+excluded.cost_usd_unconverted_nanos,
        cost_known_count=u.cost_known_count+excluded.cost_known_count,cost_unknown_count=u.cost_unknown_count+excluded.cost_unknown_count,
        owner_user_id=coalesce(u.owner_user_id,excluded.owner_user_id),
        payg_cost_custom_nanos=u.payg_cost_custom_nanos+excluded.payg_cost_custom_nanos,
        payg_cost_usd_unconverted_nanos=u.payg_cost_usd_unconverted_nanos+excluded.payg_cost_usd_unconverted_nanos,
        payg_cost_known_count=u.payg_cost_known_count+excluded.payg_cost_known_count,
        payg_cost_unknown_count=u.payg_cost_unknown_count+excluded.payg_cost_unknown_count,
        billing_custom_nanos=u.billing_custom_nanos+excluded.billing_custom_nanos,
        billing_usd_unconverted_nanos=u.billing_usd_unconverted_nanos+excluded.billing_usd_unconverted_nanos,
        billing_charged_count=u.billing_charged_count+excluded.billing_charged_count,billing_unknown_count=u.billing_unknown_count+excluded.billing_unknown_count
)
INSERT INTO model_rollups_15m AS m (filter_scope,filter_id,model_kind,bucket_start,provider_id,model_key,label,request_count,
    input_tokens_sum,input_tokens_known,output_tokens_sum,output_tokens_known,
    cache_read_tokens_sum,cache_read_tokens_known,cache_write_tokens_sum,cache_write_tokens_known)
SELECT scope,entity,kind,bucket_start,backend,model,
    coalesce(max(nullif(model_display_name,'')) FILTER (WHERE kind='route'),model),
    count(*) FILTER (WHERE source_kind=2 OR kind='upstream' OR scope IN ('provider','worker')),
    coalesce(sum(net_input) FILTER (WHERE success),0),count(net_input) FILTER (WHERE success),
    coalesce(sum(output_tokens) FILTER (WHERE success),0),count(output_tokens) FILTER (WHERE success),
    coalesce(sum(cache_read_tokens) FILTER (WHERE success),0),count(cache_read_tokens) FILTER (WHERE success),
    coalesce(sum(cache_write_tokens) FILTER (WHERE success),0),count(cache_write_tokens) FILTER (WHERE success)
FROM facts CROSS JOIN LATERAL (VALUES (backend_kind,backend_id),('api_key',api_key_id),('project',project_id)) d(scope,entity)
CROSS JOIN LATERAL (VALUES ('upstream',backend_id,upstream_model),('route','',route_id)) m(kind,backend,model)
WHERE (success OR upstream_error OR (source_kind=2 AND duration_ms IS NULL))
    AND (kind<>'route' OR scope NOT IN ('api_key','project') OR source_kind=2 OR success)
    AND model IS NOT NULL AND entity IS NOT NULL GROUP BY scope,entity,kind,bucket_start,backend,model ORDER BY 1,2,3,4,5,6
ON CONFLICT (filter_scope,filter_id,model_kind,bucket_start,provider_id,model_key) DO UPDATE SET
    label=coalesce(nullif(excluded.label,excluded.model_key),m.label),
    request_count=m.request_count+excluded.request_count,
    input_tokens_sum=m.input_tokens_sum+excluded.input_tokens_sum,input_tokens_known=m.input_tokens_known+excluded.input_tokens_known,
    output_tokens_sum=m.output_tokens_sum+excluded.output_tokens_sum,output_tokens_known=m.output_tokens_known+excluded.output_tokens_known,
    cache_read_tokens_sum=m.cache_read_tokens_sum+excluded.cache_read_tokens_sum,cache_read_tokens_known=m.cache_read_tokens_known+excluded.cache_read_tokens_known,
    cache_write_tokens_sum=m.cache_write_tokens_sum+excluded.cache_write_tokens_sum,cache_write_tokens_known=m.cache_write_tokens_known+excluded.cache_write_tokens_known";

#[derive(Clone)]
pub struct StatsRollupWorker {
    pool: PgPool,
}

impl StatsRollupWorker {
    pub fn new(pool: DbPool) -> Self {
        Self {
            pool: PgPool::from_native(pool.primary().clone()),
        }
    }

    pub(crate) fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }

    /// 消费事务内快照的请求、轮次、尝试和拒绝增量。失败时在保存点内二分定位，单次事务仅提交一个成功子批或一条错误，
    /// 避免跨子批乱序加桶锁；原始 payload 与 SQLSTATE 留在队列，可修复后清除重试标记再投递。
    pub async fn fold_once(&self) -> Result<usize, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET LOCAL synchronous_commit = on")
            .execute(&mut *tx)
            .await?;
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

async fn record_error(
    tx: &mut Transaction<'_, Postgres>,
    id: i64,
    code: &str,
) -> Result<(), sqlx::Error> {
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
