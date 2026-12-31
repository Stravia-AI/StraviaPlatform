//! Tier C：UNLOGGED 不复制，崩溃或主备切换后从空窗 fail-open，60 秒重新预热。
//! 普通查询/写入故障仍显式返回。保留数据库时间戳精度，避免按整秒切桶提前放行。
//! 单 (scope, subject_id) 建议安全上限约 450 RPS，并非硬限流。每秒桶 offsets_us 每次追加
//! 4 B，按行头与固定列约 48 B、数组头 24 B 估算，约 492 req/s 触及默认 2,040 B TOAST
//! 阈值（受主体长度影响）；行锁串行且每次重写数组，单桶累计写放大为 O(N²)。
use super::{Pg18DomainStore, map_sqlx_error};
use stravia_runtime_contract::{db::DbError, principal::PrincipalScope};

/// 4、5 为后续项目/池内终端用户预留，本阶段不写入。操作员必须带已验证的主体上下文。
#[derive(Clone, Copy)]
pub enum RpmSubject<'a> {
    ApiKey(&'a str),
    Project(&'a str),
    Operator {
        user_id: &'a str,
        principal: &'a PrincipalScope,
    },
}

impl<'a> RpmSubject<'a> {
    fn key(self) -> Result<(i16, &'a str), DbError> {
        let key = match self {
            Self::ApiKey(id) => (1, id),
            Self::Project(id) => (2, id),
            Self::Operator { user_id, principal } => {
                if principal.end_user_id.is_some()
                    || principal.tenant_id.trim().is_empty()
                    || principal.context_scope_id.trim().is_empty()
                {
                    return Err(DbError::Other(
                        "global RPM requires an operator principal".into(),
                    ));
                }
                (3, user_id)
            }
        };
        if key.1.is_empty() || key.1.trim() != key.1 {
            return Err(DbError::Other("invalid RPM subject".into()));
        }
        Ok(key)
    }
}

const COUNT: &str =
    "SELECT coalesce(sum(hits),0) FROM rpm_window_hits($1,$2,statement_timestamp())";

// 无条件累加和多主体准入共用同一条写入路径。旧整秒行若恰好冲突，原计数的偏移均为 0。
macro_rules! increment {
    ($source:literal) => {
        concat!(
            "INSERT INTO rpm_window_counters AS c(scope,subject_id,window_start,request_count,offsets_us)
             SELECT scope,subject_id,date_trunc('second',statement_timestamp()),1,
                    ARRAY[extract(microseconds FROM statement_timestamp())::int % 1000000] FROM ",
            $source,
            " ON CONFLICT(scope,subject_id,window_start) DO UPDATE SET
                request_count=c.request_count+1,
                offsets_us=coalesce(c.offsets_us,array_fill(0,ARRAY[c.request_count])) || excluded.offsets_us
              RETURNING request_count"
        )
    };
}
const INCREMENT: &str = increment!("(VALUES ($1::smallint,$2::text)) s(scope,subject_id)");

#[derive(Debug, PartialEq, Eq)]
pub struct RpmRejection {
    /// 第一个超限主体在传入列表中的下标（调用方按项目、密钥、操作员排列）。
    pub subject_index: usize,
    pub retry_after_secs: u64,
}

impl Pg18DomainStore {
    /// 当前 (t-60s,t] 窗口的观测值，不能把预读结果当作原子准入凭证。
    pub async fn rpm_count(&self, subject: RpmSubject<'_>) -> Result<i64, DbError> {
        let (scope, id) = subject.key()?;
        sqlx::query_scalar(COUNT)
            .bind(scope)
            .bind(id)
            .fetch_one(self.pool.primary())
            .await
            .map_err(map_sqlx_error)
    }

    /// 单语句原子累加，返回当前时间戳桶的计数（非整个滑窗）。
    pub async fn increment_rpm(&self, subject: RpmSubject<'_>) -> Result<i32, DbError> {
        let (scope, id) = subject.key()?;
        sqlx::query_scalar(INCREMENT)
            .bind(scope)
            .bind(id)
            .fetch_one(self.pool.primary())
            .await
            .map_err(map_sqlx_error)
    }

    pub async fn try_admit_rpm(
        &self,
        subject: RpmSubject<'_>,
        limit: u32,
    ) -> Result<bool, DbError> {
        Ok(self.admit_rpm(&[(subject, limit)]).await?.is_none())
    }

    /// 限额主体不与无条件累加混用。按主键顺序锁定窗外哨兵，下一条语句在 READ COMMITTED
    /// 下可见前任提交。全层同一时刻判定、同扣；倒序累计至限额处即为降额后可放行的时间。
    pub async fn admit_rpm(
        &self,
        limits: &[(RpmSubject<'_>, u32)],
    ) -> Result<Option<RpmRejection>, DbError> {
        if limits.is_empty() {
            return Ok(None);
        }
        let mut scopes = Vec::new();
        let mut ids = Vec::new();
        let mut maxima = Vec::new();
        for &(subject, limit) in limits {
            let (scope, id) = subject.key()?;
            if scopes.contains(&scope) {
                return Err(DbError::Other("duplicate RPM scope".into()));
            }
            scopes.push(scope);
            ids.push(id);
            maxima.push(i64::from(limit));
        }
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        // 逐个按主键顺序补缺再锁，避免先锁高序号哨兵再补低序号导致逆序。
        let mut keys: Vec<_> = scopes.iter().zip(&ids).collect();
        keys.sort_unstable();
        for (scope, id) in keys {
            const LOCK: &str = "SELECT 1 FROM rpm_window_counters WHERE scope=$1 AND subject_id=$2 AND window_start='-infinity' FOR UPDATE";
            if sqlx::query(LOCK)
                .bind(scope)
                .bind(id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_sqlx_error)?
                .is_none()
            {
                sqlx::query("INSERT INTO rpm_window_counters(scope,subject_id,window_start,request_count) VALUES ($1,$2,'-infinity',0) ON CONFLICT DO NOTHING")
                    .bind(scope).bind(id).execute(&mut *tx).await.map_err(map_sqlx_error)?;
                sqlx::query(LOCK)
                    .bind(scope)
                    .bind(id)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(map_sqlx_error)?;
            }
        }
        let denied: Option<(i64,i64)> = sqlx::query_as(concat!(
            "WITH subjects AS (
                SELECT * FROM unnest($1::smallint[],$2::text[],$3::bigint[]) WITH ORDINALITY s(scope,subject_id,cap,pos)
             ), history AS (
                SELECT pos,cap,started,hits,offsets_us,
                       sum(hits) OVER (PARTITION BY pos ORDER BY started DESC) AS running
                FROM subjects CROSS JOIN LATERAL rpm_window_hits(scope,subject_id,statement_timestamp())
             ), blocked AS (
                SELECT pos,1::bigint AS retry FROM subjects WHERE cap=0
                UNION ALL
                SELECT pos,ceil(extract(epoch FROM started + interval '60 seconds' - statement_timestamp()
                    + coalesce((SELECT us FROM unnest(offsets_us) us ORDER BY us DESC
                                OFFSET (cap - (running - hits) - 1) LIMIT 1),0) * interval '1 microsecond'))::bigint
                FROM history WHERE running >= cap AND running - hits < cap
             ), admitted AS (",
                increment!("subjects WHERE NOT EXISTS (SELECT FROM blocked)"),
             ") SELECT pos-1,retry FROM blocked ORDER BY pos LIMIT 1",
        )).bind(&scopes).bind(&ids).bind(&maxima).fetch_optional(&mut *tx).await.map_err(map_sqlx_error)?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(denied.map(|(pos, retry)| RpmRejection {
            subject_index: pos as usize,
            retry_after_secs: retry as u64,
        }))
    }

    /// 低频回收已无任何计数的主体。独立批次，不争用过期窗口的清理配额。
    pub async fn prune_idle_rpm_subjects(&self, batch: u32) -> Result<u64, DbError> {
        sqlx::query("DELETE FROM rpm_window_counters WHERE ctid IN (
            SELECT s.ctid FROM rpm_window_counters s WHERE s.window_start='-infinity'
              AND NOT EXISTS (SELECT FROM rpm_window_counters c WHERE c.scope=s.scope AND c.subject_id=s.subject_id
                AND c.window_start>'-infinity') LIMIT $1 FOR UPDATE OF s SKIP LOCKED)")
            .bind(i64::from(batch)).execute(self.pool.primary()).await.map(|result|result.rows_affected()).map_err(map_sqlx_error)
    }

    pub async fn prune_rpm_windows(&self, batch: u32) -> Result<u64, DbError> {
        sqlx::query("DELETE FROM rpm_window_counters WHERE ctid IN (
            SELECT ctid FROM rpm_window_counters WHERE window_start > '-infinity' AND window_start <= statement_timestamp()-interval '60 seconds'
            AND (offsets_us IS NULL OR window_start <= statement_timestamp()-interval '61 seconds'
                 OR NOT EXISTS (SELECT FROM unnest(offsets_us) us WHERE window_start + us * interval '1 microsecond' > statement_timestamp()-interval '60 seconds'))
            ORDER BY window_start LIMIT $1 FOR UPDATE SKIP LOCKED)")
            .bind(i64::from(batch)).execute(self.pool.primary()).await.map(|result|result.rows_affected()).map_err(map_sqlx_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    const SECONDS: u32 = 5;
    const TOTAL: u32 = 500 * SECONDS;

    // 每 20 ms 并发 10 次，持续 5 秒。分别测无条件累加和有行锁的原子准入，不能混用同一主体。
    async fn drive_500_rps(
        store: &Pg18DomainStore,
        id: &'static str,
        limited: bool,
    ) -> anyhow::Result<i32> {
        let subject = RpmSubject::Project(id);
        let mut clock = tokio::time::interval(Duration::from_millis(20));
        let mut requests = tokio::task::JoinSet::new();
        for _ in 0..50 * SECONDS {
            clock.tick().await;
            for _ in 0..10 {
                let store = store.clone();
                requests.spawn(async move {
                    let start = Instant::now();
                    if limited {
                        assert!(store.try_admit_rpm(subject, TOTAL).await?);
                    } else {
                        assert!(store.increment_rpm(subject).await? > 0);
                    }
                    Ok::<_, DbError>(start.elapsed())
                });
            }
        }
        let mut latency = Vec::new();
        while let Some(result) = requests.join_next().await {
            latency.push(result??);
        }
        latency.sort_unstable();
        assert_eq!(latency.len(), TOTAL as usize);
        let rows: Vec<(i32, i32, bool)> = sqlx::query_as(
            "SELECT request_count, cardinality(offsets_us), 0 <= ALL(offsets_us) AND 1000000 > ALL(offsets_us) \
             FROM rpm_window_counters WHERE scope=2 AND subject_id=$1 AND window_start>'-infinity' ORDER BY window_start",
        ).bind(id).fetch_all(store.pool.primary()).await?;
        eprintln!(
            "{id} 500 RPS: p50={:?} p99={:?} buckets={rows:?}",
            latency[latency.len() / 2 - 1],
            latency[latency.len() * 99 / 100 - 1]
        );
        assert!(
            rows.iter()
                .all(|(n, offsets, valid)| n == offsets && *valid)
        );
        assert_eq!(rows.iter().map(|row| row.0).sum::<i32>(), TOTAL as i32);
        assert_eq!(store.rpm_count(subject).await?, i64::from(TOTAL));
        Ok(rows.iter().map(|row| row.0).max().unwrap())
    }

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn single_subject_500_rps() -> anyhow::Result<()> {
        let template = stravia_db::test_harness::TemplateDb::shared(&[]).await?;
        let db = template.clone_isolated().await?;
        let store = Pg18DomainStore::new(db.pool().clone());
        // 共享写入路径必须实际跨越 TOAST 估值；准入路径另测排队延迟和超限后的滑窗语义。
        assert!(drive_500_rps(&store, "increment", false).await? >= 492);
        drive_500_rps(&store, "admission", true).await?;
        let subject = RpmSubject::Project("admission");
        let rejection = store.admit_rpm(&[(subject, TOTAL)]).await?.unwrap();
        assert_eq!(rejection.subject_index, 0);
        assert!((1..=60).contains(&rejection.retry_after_secs));
        assert_eq!(store.rpm_count(subject).await?, i64::from(TOTAL));
        db.cleanup().await?;
        Ok(())
    }
}
