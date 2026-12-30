//! 各片独立维护毫秒前缀。分钟桶只用于汇总，不参与准入或回填。
//! READ COMMITTED 下先锁再取新快照；严禁持有单片锁升级全片锁。
use crate::instance_window::WindowError;
use stravia_db::PgExtensionTx;
use stravia_runtime_contract::db::{DbError, ExtensionTx};

pub(crate) const SHARDS: usize = 32;

pub(crate) struct Ledger<'a> {
    tx: PgExtensionTx<'static>,
    instance: &'a str,
    shard: i16,
    cleanup: Option<Cleanup>,
}
fn unavailable(error: DbError) -> WindowError {
    tracing::warn!(%error,"PG 18 instance ledger unavailable");
    WindowError::Unavailable
}
impl<'a> Ledger<'a> {
    pub(crate) async fn lock(
        pool: &sqlx::PgPool,
        instance: &'a str,
        shard: i16,
        all: bool,
    ) -> Result<Self, sqlx::Error> {
        let mut tx = PgExtensionTx::new(pool.migration_pool().begin().await?);
        let conn = &mut **tx.as_inner_mut();
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(&mut *conn)
            .await?;
        sqlx::query("SELECT set_config('lock_timeout','2s',true),set_config('synchronous_commit','on',true)")
            .execute(&mut *conn).await?;
        let lock = || {
            sqlx::query("SELECT shard_id FROM instance_window_shard_state WHERE instance_id=$1 AND ($2 OR shard_id=$3) ORDER BY shard_id FOR UPDATE")
            .bind(instance).bind(all).bind(shard)
        };
        let mut rows = lock().fetch_all(&mut *conn).await?;
        if rows.is_empty() {
            // 并发初始化时等胜者提交，再取新快照。旧版和 v1 导入的时钟是初始下界。
            sqlx::query("INSERT INTO instance_window_shard_state(instance_id,shard_id,last_clock_at)
                SELECT $1,i,COALESCE((SELECT last_clock_at FROM instance_window_state WHERE instance_id=$1),'epoch')
                FROM generate_series(0,$2::integer-1) i ORDER BY i ON CONFLICT DO NOTHING")
                .bind(instance).bind(SHARDS as i32).execute(&mut *conn).await?;
            rows = lock().fetch_all(conn).await?;
        }
        if rows.len() != if all { SHARDS } else { 1 } {
            return Err(sqlx::Error::RowNotFound);
        }
        Ok(Self {
            tx,
            instance,
            shard,
            cleanup: None,
        })
    }
    pub(crate) fn transaction(&mut self) -> &mut sqlx::postgres::PgTransaction<'static> {
        self.tx.as_inner_mut()
    }
    pub(crate) fn policy_tx(&mut self) -> &mut dyn ExtensionTx {
        &mut self.tx
    }
    pub(crate) async fn snapshot(
        &mut self,
        window_ms: i64,
        aggregate: bool,
    ) -> Result<(i64, i64, i64), WindowError> {
        // CountOnly 非查询路径只需要本片序号；两种模式均校验全局时钟。
        let row=sqlx::query_as("WITH sample AS MATERIALIZED (SELECT date_trunc('milliseconds',clock_timestamp()) AS at),
            clock AS MATERIALIZED (SELECT at FROM sample WHERE at >= (SELECT max(last_clock_at) FROM instance_window_shard_state WHERE instance_id=$1)),
            advanced AS (UPDATE instance_window_shard_state SET last_clock_at=clock.at FROM clock
                WHERE instance_id=$1 AND shard_id=$3 AND last_clock_at<clock.at),
            totals AS MATERIALIZED (SELECT s.shard_id,
                COALESCE((SELECT cumulative FROM instance_window_counts WHERE instance_id=$1 AND shard_id=s.shard_id ORDER BY started_at DESC LIMIT 1),0) AS top,
                CASE WHEN $4 THEN COALESCE((SELECT cumulative FROM instance_window_counts WHERE instance_id=$1 AND shard_id=s.shard_id AND started_at<=clock.at-($2::bigint*INTERVAL '1 millisecond') ORDER BY started_at DESC LIMIT 1),0) ELSE 0 END AS base
                FROM instance_window_shard_state s,clock WHERE instance_id=$1 AND ($4 OR s.shard_id=$3))
            SELECT (extract(epoch FROM clock.at)*1000)::bigint, (SELECT top FROM totals WHERE shard_id=$3),
                (SELECT sum(top-base)::bigint FROM totals HAVING bool_and(top>=base)) FROM clock")
            .bind(self.instance).bind(window_ms).bind(self.shard).bind(aggregate).fetch_optional(&mut **self.tx.as_inner_mut()).await?;
        row.ok_or(WindowError::Clock)
    }
    pub(crate) async fn increment(
        &mut self,
        now: i64,
        next: i64,
        window_ms: i64,
    ) -> Result<(), WindowError> {
        let new_bucket:bool=sqlx::query_scalar("WITH admitted AS (
            INSERT INTO instance_window_counts(instance_id,started_at,cumulative,shard_id)
            VALUES ($1,timestamptz 'epoch'+$2::bigint*interval '1 millisecond',$3,$4)
            ON CONFLICT(instance_id,shard_id,started_at) DO UPDATE SET cumulative=excluded.cumulative
            RETURNING instance_id,started_at,shard_id)
          INSERT INTO instance_window_minute_buckets(instance_id,bucket_minute,shard,request_count)
            SELECT instance_id,date_trunc('minute',started_at,'UTC'),shard_id,1 FROM admitted
            ON CONFLICT(instance_id,bucket_minute,shard) DO UPDATE SET request_count=instance_window_minute_buckets.request_count+1
            RETURNING OLD.request_count IS NULL")
            .bind(self.instance).bind(now).bind(next).bind(self.shard).fetch_one(&mut **self.tx.as_inner_mut()).await?;
        if next % 128 == 0 || new_bucket {
            self.cleanup = Some(Cleanup {
                shard: self.shard,
                cutoff: now - window_ms,
            });
        }
        Ok(())
    }
    // 只在全片锁内调用。未超额时每片只定位首个有效时间戳。
    pub(crate) async fn first_after(
        &mut self,
        mut cutoff: i64,
        mut end: i64,
        total: i64,
        limit: i64,
    ) -> Result<i64, WindowError> {
        if total <= limit {
            return Ok(sqlx::query_scalar("SELECT (extract(epoch FROM min(p.started_at))*1000)::bigint
                FROM instance_window_shard_state s CROSS JOIN LATERAL
                (SELECT started_at FROM instance_window_counts WHERE instance_id=$1 AND shard_id=s.shard_id
                    AND started_at>timestamptz 'epoch'+$2::bigint*interval '1 millisecond' ORDER BY started_at LIMIT 1) p
                WHERE s.instance_id=$1")
                .bind(self.instance).bind(cutoff).fetch_one(&mut **self.tx.as_inner_mut()).await?);
        }
        // 超额时二分首个使剩余笔数 < limit 的毫秒（同毫秒整组退出）。
        // 24h 至多 27 轮，每片两次索引定位，与 CountOnly 历史深度无关。
        while end - cutoff > 1 {
            let mid = cutoff + (end - cutoff) / 2;
            let remaining:i64=sqlx::query_scalar("SELECT sum(
                COALESCE((SELECT cumulative FROM instance_window_counts WHERE instance_id=$1 AND shard_id=s.shard_id ORDER BY started_at DESC LIMIT 1),0) -
                COALESCE((SELECT cumulative FROM instance_window_counts WHERE instance_id=$1 AND shard_id=s.shard_id AND started_at<=timestamptz 'epoch'+$2::bigint*interval '1 millisecond' ORDER BY started_at DESC LIMIT 1),0)
                )::bigint FROM instance_window_shard_state s WHERE instance_id=$1")
                .bind(self.instance).bind(mid).fetch_one(&mut **self.tx.as_inner_mut()).await?;
            if remaining < limit {
                end = mid;
            } else {
                cutoff = mid;
            }
        }
        Ok(end)
    }
    pub(crate) async fn commit(self) -> Result<Option<Cleanup>, WindowError> {
        self.tx.commit().await.map_err(unavailable)?;
        Ok(self.cleanup)
    }
    pub(crate) async fn rollback(self) -> Result<(), WindowError> {
        self.tx.rollback().await.map_err(unavailable)
    }
}

pub(crate) struct Cleanup {
    shard: i16,
    cutoff: i64,
}
impl Cleanup {
    pub(crate) async fn run(self, pool: &sqlx::PgPool, instance: &str) -> Result<(), sqlx::Error> {
        // 只回收已提交窗口之前的数据，并保留最后一个过期前缀。
        sqlx::query("WITH boundary AS (SELECT timestamptz 'epoch'+$3::bigint*interval '1 millisecond' AS at),
            old AS (DELETE FROM instance_window_counts WHERE ctid IN (SELECT ctid FROM instance_window_counts
            WHERE instance_id=$1 AND shard_id=$2 AND started_at < (SELECT started_at FROM instance_window_counts,boundary WHERE instance_id=$1 AND shard_id=$2 AND started_at<=at ORDER BY started_at DESC LIMIT 1)
            ORDER BY started_at LIMIT 512 FOR UPDATE SKIP LOCKED))
            DELETE FROM instance_window_minute_buckets WHERE ctid IN (SELECT ctid FROM instance_window_minute_buckets
            WHERE instance_id=$1 AND shard=$2 AND bucket_minute < (SELECT date_trunc('minute',at,'UTC') FROM boundary) ORDER BY bucket_minute LIMIT 512 FOR UPDATE SKIP LOCKED)")
            .bind(instance).bind(self.shard).bind(self.cutoff).execute(pool).await?;
        Ok(())
    }
}
