//! 统一历史保留期句柄与 PostgreSQL 依赖回收咨询锁常量。

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

pub const DEFAULT_RETENTION_DAYS: u32 = 7;
pub const MIN_RETENTION_DAYS: u32 = 1;
pub const DAY_MILLIS: i64 = 24 * 60 * 60 * 1000;

/// 历史回收先取独占锁，批量确认先取共享锁，避免释放触发器与写入方以不同顺序锁行。
/// PG 18 脱敏映射按 gc_candidate_at 和行锁回收，不参与这把历史协调锁。
pub const PG_GC_LOCK: &str = "SELECT pg_advisory_xact_lock(8900089)";
pub const PG_GC_LOCK_SHARED: &str = "SELECT pg_advisory_xact_lock_shared(8900089)";

/// 共享正文存储的回收入口；必须在所有引用方回收之后调用。
#[derive(Clone)]
pub enum ContentGc {
    Sqlite(sqlx::SqlitePool),
    Postgres(sqlx::PgPool),
}

impl ContentGc {
    pub async fn sweep(&self) -> anyhow::Result<u64> {
        match self {
            Self::Sqlite(pool) => crate::content_store::sweep_sqlite(pool).await,
            Self::Postgres(pool) => crate::content_store::sweep_postgres(pool).await,
        }
    }
}

/// Gateway 持有的保留期句柄；各域读取同一份内存天数。
#[derive(Clone)]
pub struct HistoryRetention {
    days: Arc<AtomicU32>,
}

impl HistoryRetention {
    pub fn new(days: u32) -> Self {
        Self {
            days: Arc::new(AtomicU32::new(days.max(MIN_RETENTION_DAYS))),
        }
    }

    /// 测试用的默认保留期：与生产默认值相同，但生产构造必须显式传入句柄。
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_tests() -> Self {
        Self::new(DEFAULT_RETENTION_DAYS)
    }

    /// 解析 `log_retention_days` 配置值：缺失按默认值；无法解析时告警并回退默认值；
    /// 低于最小值的值按最小值处理。
    pub fn parse_setting_days(value: Option<&str>) -> u32 {
        let days = match value {
            None => DEFAULT_RETENTION_DAYS,
            Some(raw) => raw.trim().parse::<u32>().unwrap_or_else(|_| {
                tracing::warn!(
                    value = raw,
                    "history retention setting is not a day count; using the default"
                );
                DEFAULT_RETENTION_DAYS
            }),
        };
        days.max(MIN_RETENTION_DAYS)
    }

    pub fn days_to_window(days: u32) -> Duration {
        let millis = i64::from(days.max(MIN_RETENTION_DAYS)) * DAY_MILLIS;
        Duration::from_millis(u64::try_from(millis).unwrap_or(u64::MAX))
    }

    /// 启动时读取存储设置：缺失按默认值；无法解析时告警并回退默认值；
    /// 低于最小值的值按最小值处理。
    pub fn from_setting(value: Option<&str>) -> Self {
        Self::new(Self::parse_setting_days(value))
    }

    pub fn days(&self) -> u32 {
        self.days.load(Ordering::Acquire)
    }

    pub fn set_days(&self, days: u32) -> u32 {
        let days = days.max(MIN_RETENTION_DAYS);
        self.days.store(days, Ordering::Release);
        days
    }

    pub fn window_millis(&self) -> i64 {
        i64::from(self.days()) * DAY_MILLIS
    }

    pub fn window(&self) -> Duration {
        Duration::from_millis(u64::try_from(self.window_millis()).unwrap_or(u64::MAX))
    }

    /// 根对象计时：`since_ms + N`。
    pub fn deadline(&self, since_ms: i64) -> i64 {
        since_ms.saturating_add(self.window_millis())
    }
}

#[cfg(test)]
#[tokio::test]
#[ignore = "requires private PostgreSQL 18 cluster"]
async fn pg18_mapping_gc_respects_candidate_and_does_not_need_history_lock() -> anyhow::Result<()> {
    use stravia_credential_protection::store::{DetectedSecret, MappingStore, SqlMappingStore};
    use stravia_runtime_contract::Principal;

    let (_cluster, db) = crate::test_db::pg18().await?;
    let pool = sqlx::PgPool::from_native(db.pool().primary().clone());
    let mappings = SqlMappingStore::postgres(pool.clone());
    let principal = Principal::new("mapping-gc");
    let mut guard = pool.begin().await?;
    sqlx::query(PG_GC_LOCK).execute(&mut *guard).await?;
    let registered = mappings
        .intern(&principal, &[DetectedSecret::from("sample")])
        .await?;
    let mapping = &registered.mappings[0];
    tokio::time::timeout(
        Duration::from_secs(5),
        mappings.publish(&principal, std::slice::from_ref(&mapping.reference)),
    )
    .await??;
    guard.rollback().await?;

    let now = mapping.last_detected_at + 2 * DAY_MILLIS;
    sqlx::query(
        "UPDATE reversible_redaction_mappings SET gc_candidate_at=to_timestamp($1::bigint/1000.0)",
    )
    .bind(now + 1)
    .execute(&pool)
    .await?;
    let retention = HistoryRetention::days_to_window(1);
    assert_eq!(mappings.sweep(now, retention).await?, 0);
    assert_eq!(mappings.sweep(now + 1, retention).await?, 1);

    // v1 迁入但未进入旧回收队列的映射没有标记，也要按未发布期限回收。
    mappings
        .intern(&principal, &[DetectedSecret::from("pending")])
        .await?;
    sqlx::query("UPDATE reversible_redaction_mappings SET gc_candidate_at=NULL")
        .execute(&pool)
        .await?;
    assert_eq!(mappings.sweep(now, retention).await?, 1);
    Ok(())
}
