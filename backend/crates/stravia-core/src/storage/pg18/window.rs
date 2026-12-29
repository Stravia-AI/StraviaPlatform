//! v2 精确前缀账与分钟聚合必须同进同退。分钟桶不能重建 24h 截点所在分钟的
//! 毫秒分布，CountOnly 恢复 Enforce 也要连续，因此两种模式都锁定精确序号。
//! 8 分片仅供运维按完整 UTC 分钟汇总 SUM(request_count)，不参与准入或回填迁移历史。
//! 只有在能无损还原毫秒边界后才能取消 CountOnly 的实例行锁（ADR-0118）。
use crate::instance_window::WindowError;
use stravia_db::PgExtensionTx;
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
    pub(crate) async fn lock(pool: &sqlx::PgPool, instance: &'a str) -> Result<Self, sqlx::Error> {
        let mut tx = PgExtensionTx::new(pool.migration_pool().begin().await?);
        let conn = &mut **tx.as_inner_mut();
        sqlx::query("SET LOCAL lock_timeout = '2s'")
            .execute(&mut *conn)
            .await?;
        const LOCK: &str =
            "SELECT last_clock_at FROM instance_window_state WHERE instance_id=$1 FOR UPDATE";
        if sqlx::query(LOCK)
            .bind(instance)
            .fetch_optional(&mut *conn)
            .await?
            .is_none()
        {
            // 并发初始化时等胜者提交，再以独立命令取得最新快照和行锁。
            sqlx::query("INSERT INTO instance_window_state(instance_id,last_clock_at) VALUES ($1,'epoch') ON CONFLICT(instance_id) DO NOTHING")
                .bind(instance).execute(&mut *conn).await?;
            sqlx::query(LOCK).bind(instance).fetch_one(conn).await?;
        }
        Ok(Self { tx, instance })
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
    ) -> Result<(i64, i64, i64), WindowError> {
        // 一次取样：回拨时不返回行，同毫秒不写堆元组，前进才更新一次。
        let row=sqlx::query_as("WITH sample AS MATERIALIZED (SELECT date_trunc('milliseconds',clock_timestamp()) AS at),
            clock AS (SELECT sample.at FROM instance_window_state, sample WHERE instance_id=$1 AND last_clock_at<=sample.at),
            advanced AS (UPDATE instance_window_state SET last_clock_at=clock.at, updated_at=clock.at FROM clock
                WHERE instance_id=$1 AND last_clock_at<clock.at)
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
        let new_bucket:bool=sqlx::query_scalar("WITH admitted AS (
            INSERT INTO instance_window_counts(instance_id,started_at,cumulative)
            VALUES ($1,timestamptz 'epoch'+$2::bigint*interval '1 millisecond',$3)
            ON CONFLICT(instance_id,started_at) DO UPDATE SET cumulative=excluded.cumulative
            RETURNING instance_id,started_at,cumulative)
          INSERT INTO instance_window_minute_buckets(instance_id,bucket_minute,shard,request_count)
            SELECT instance_id,date_trunc('minute',started_at,'UTC'),(cumulative%8)::smallint,1 FROM admitted
            ON CONFLICT(instance_id,bucket_minute,shard) DO UPDATE SET request_count=instance_window_minute_buckets.request_count+1
            RETURNING OLD.request_count IS NULL AND NEW.shard=0")
            .bind(self.instance).bind(now).bind(next).fetch_one(&mut *conn).await?;
        // 保留最后一个过期基点；分钟汇总只在 0 号分片首次写入该分钟时回收。
        if next % 128 == 0 && base > 0 {
            sqlx::query("DELETE FROM instance_window_counts WHERE instance_id=$1 AND started_at IN
                (SELECT started_at FROM instance_window_counts WHERE instance_id=$1 AND cumulative<$2 ORDER BY cumulative LIMIT 512)")
                .bind(self.instance).bind(base).execute(&mut *conn).await?;
        }
        if new_bucket && base > 0 {
            sqlx::query("DELETE FROM instance_window_minute_buckets WHERE instance_id=$1 AND (bucket_minute,shard) IN
                (SELECT bucket_minute,shard FROM instance_window_minute_buckets WHERE instance_id=$1 AND bucket_minute<date_trunc('minute',timestamptz 'epoch'+$2::bigint*interval '1 millisecond','UTC') ORDER BY bucket_minute,shard LIMIT 512)")
                .bind(self.instance).bind(now-window_ms).execute(conn).await?;
        }
        Ok(())
    }
    pub(crate) async fn first_after(&mut self, cut: i64) -> Result<i64, WindowError> {
        Ok(sqlx::query_scalar(
            "SELECT floor(extract(epoch FROM started_at)*1000)::bigint FROM instance_window_counts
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
