//! v2 精确前缀账与分钟聚合必须同进同退。分钟桶不能重建 24h 截点所在分钟的
//! 毫秒分布，CountOnly 恢复 Enforce 也要连续，因此仅精确序号使用实例级行锁。
use crate::instance_window::WindowError;
use stravia_db::{DbPool, PgExtensionTx};
use stravia_runtime_contract::db::{DbError, ExtensionTx};

pub(crate) struct Ledger<'a> {
    tx: PgExtensionTx<'static>,
    instance: &'a str,
}
fn unavailable(error: DbError) -> WindowError {
    tracing::warn!(%error,"PG 18 instance ledger unavailable");
    WindowError::Unavailable
}
impl<'a> Ledger<'a> {
    pub(crate) async fn lock(pool: &DbPool, instance: &'a str) -> Result<Self, WindowError> {
        let mut tx = pool.begin_tx().await.map_err(unavailable)?;
        let conn = &mut **tx.as_inner_mut();
        sqlx::query("SET LOCAL lock_timeout = '2s'")
            .execute(&mut *conn)
            .await?;
        // 首次并发初始化与后续加锁共用一条语句。策略固定后再用新快照取时钟。
        sqlx::query(
            "INSERT INTO instance_window_state(instance_id,last_clock_at) VALUES ($1,'epoch')
           ON CONFLICT(instance_id) DO UPDATE SET updated_at=clock_timestamp()",
        )
        .bind(instance)
        .execute(conn)
        .await?;
        Ok(Self { tx, instance })
    }
    pub(crate) fn policy_tx(&mut self) -> &mut dyn ExtensionTx {
        &mut self.tx
    }
    pub(crate) async fn snapshot(
        &mut self,
        window_ms: i64,
    ) -> Result<(i64, i64, i64), WindowError> {
        let row=sqlx::query_as("WITH sample AS (SELECT date_trunc('milliseconds',clock_timestamp()) AS at),
            clock AS (UPDATE instance_window_state SET last_clock_at=sample.at FROM sample
                WHERE instance_id=$1 AND last_clock_at<=sample.at RETURNING NEW.last_clock_at AS at)
            SELECT (extract(epoch FROM clock.at)*1000)::bigint,
                COALESCE((SELECT cumulative FROM instance_window_counts WHERE instance_id=$1 ORDER BY started_at DESC LIMIT 1),0),
                COALESCE((SELECT cumulative FROM instance_window_counts WHERE instance_id=$1 AND started_at<=clock.at-($2::bigint*INTERVAL '1 millisecond') ORDER BY started_at DESC LIMIT 1),0)
            FROM clock")
            .bind(self.instance).bind(window_ms).fetch_optional(&mut **self.tx.as_inner_mut()).await?;
        row.ok_or(WindowError::Clock)
    }
    pub(crate) async fn increment(
        &mut self,
        now: i64,
        next: i64,
        base: i64,
        window_ms: i64,
    ) -> Result<(), WindowError> {
        let conn = &mut **self.tx.as_inner_mut();
        // 以累计序号轮转分片，跨副本也均匀。OLD 在首次插入时为空。
        let delta:i64=sqlx::query_scalar("WITH admitted AS (
            INSERT INTO instance_window_counts(instance_id,started_at,cumulative)
            VALUES ($1,to_timestamp($2::bigint/1000.0),$3)
            ON CONFLICT(instance_id,started_at) DO UPDATE SET cumulative=excluded.cumulative
            RETURNING instance_id,started_at,cumulative)
          INSERT INTO instance_window_minute_buckets(instance_id,bucket_minute,shard,request_count)
            SELECT instance_id,date_trunc('minute',started_at,'UTC'),(cumulative%8)::smallint,1 FROM admitted
            ON CONFLICT(instance_id,bucket_minute,shard) DO UPDATE SET request_count=instance_window_minute_buckets.request_count+1
            RETURNING NEW.request_count-COALESCE(OLD.request_count,0)")
            .bind(self.instance).bind(now).bind(next).fetch_one(&mut *conn).await?;
        if delta != 1 {
            return Err(WindowError::Unavailable);
        }
        // 保留最后一个过期基点。两种表都分批清理，不能让长停机后的第一次准入扫全表。
        if next % 128 == 0 && base > 0 {
            sqlx::query("WITH expired AS (DELETE FROM instance_window_counts WHERE instance_id=$1 AND started_at IN
                (SELECT started_at FROM instance_window_counts WHERE instance_id=$1 AND cumulative<$2 ORDER BY cumulative LIMIT 512))
                DELETE FROM instance_window_minute_buckets WHERE instance_id=$1 AND (bucket_minute,shard) IN
                (SELECT bucket_minute,shard FROM instance_window_minute_buckets WHERE instance_id=$1 AND bucket_minute<date_trunc('minute',to_timestamp($3::bigint/1000.0),'UTC') ORDER BY bucket_minute,shard LIMIT 512)")
                .bind(self.instance).bind(base).bind(now-window_ms).execute(conn).await?;
        }
        Ok(())
    }
    pub(crate) async fn first_after(&mut self, cut: i64) -> Result<i64, WindowError> {
        Ok(sqlx::query_scalar(
            "SELECT (extract(epoch FROM started_at)*1000)::bigint FROM instance_window_counts
            WHERE instance_id=$1 AND cumulative>$2 ORDER BY cumulative LIMIT 1",
        )
        .bind(self.instance)
        .bind(cut)
        .fetch_one(&mut **self.tx.as_inner_mut())
        .await?)
    }
    pub(crate) async fn commit(self) -> Result<(), WindowError> {
        self.tx.commit().await.map_err(unavailable)
    }
    pub(crate) async fn rollback(self) -> Result<(), WindowError> {
        self.tx.rollback().await.map_err(unavailable)
    }
}
