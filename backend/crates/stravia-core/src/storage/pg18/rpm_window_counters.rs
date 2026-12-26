//! Tier C：UNLOGGED 不复制，崩溃或主备切换后从空窗 fail-open，60 秒重新预热。
//! 普通查询/写入故障仍显式返回。保留数据库时间戳精度，避免按整秒切桶提前放行。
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
        if key.1.trim().is_empty() {
            return Err(DbError::Other("blank RPM subject".into()));
        }
        Ok(key)
    }
}

const COUNT: &str = "SELECT coalesce(sum(request_count),0) FROM rpm_window_counters
    WHERE scope=$1 AND subject_id=$2 AND window_start > statement_timestamp()-interval '60 seconds'
      AND window_start <= statement_timestamp()";
const INCREMENT: &str =
    "INSERT INTO rpm_window_counters AS c(scope,subject_id,window_start,request_count)
    VALUES ($1,$2,clock_timestamp(),1) ON CONFLICT(scope,subject_id,window_start)
    DO UPDATE SET request_count=c.request_count+1 RETURNING request_count";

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

    /// 限额主体统一走此入口，不与无条件累加混用。窗外零值行仅串行化同一主体的准入，
    /// 清理时可安全回收；持锁后的下一条语句在 READ COMMITTED 下看到前任的提交。
    pub async fn try_admit_rpm(
        &self,
        subject: RpmSubject<'_>,
        limit: u32,
    ) -> Result<bool, DbError> {
        let (scope, id) = subject.key()?;
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        sqlx::query(
            "INSERT INTO rpm_window_counters(scope,subject_id,window_start,request_count)
            VALUES ($1,$2,'-infinity',0) ON CONFLICT(scope,subject_id,window_start)
            DO UPDATE SET request_count=0",
        )
        .bind(scope)
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        let count: i64 = sqlx::query_scalar(COUNT)
            .bind(scope)
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;
        let admitted = count < i64::from(limit);
        if admitted {
            sqlx::query(INCREMENT)
                .bind(scope)
                .bind(id)
                .execute(&mut *tx)
                .await
                .map_err(map_sqlx_error)?;
        }
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(admitted)
    }

    pub async fn prune_rpm_windows(&self, batch: u32) -> Result<u64, DbError> {
        sqlx::query("DELETE FROM rpm_window_counters WHERE ctid IN (
            SELECT ctid FROM rpm_window_counters WHERE window_start <= statement_timestamp()-interval '60 seconds'
            ORDER BY window_start LIMIT $1 FOR UPDATE SKIP LOCKED)")
            .bind(i64::from(batch)).execute(self.pool.primary()).await.map(|result|result.rows_affected()).map_err(map_sqlx_error)
    }
}
