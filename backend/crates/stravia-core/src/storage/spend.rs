//! 项目与密钥共用额度状态。读取只投影有效周期；入账或管理写入时才持久化。
use anyhow::{Context, Result, ensure};
use chrono::{SecondsFormat, Utc};
use sqlx::types::Json;

use super::money::parse_spend_limit;
use super::traits::ApiKeySpend;
use crate::spend_reset::SpendResetPolicy;

pub(crate) enum SpendChange {
    SetPolicy(Option<SpendResetPolicy>),
    Reset,
}

pub(super) fn merge_limit(
    current: Option<i64>,
    limit: Option<Option<String>>,
    policy: Option<Option<SpendResetPolicy>>,
) -> Result<(Option<i64>, Option<SpendChange>)> {
    let limit = match limit {
        Some(value) => parse_spend_limit(value.as_deref())?,
        None => current,
    };
    ensure!(
        limit.is_some() || !matches!(policy, Some(Some(_))),
        "spend_reset_policy requires a spend limit"
    );
    let change = match policy {
        Some(value) => Some(SpendChange::SetPolicy(value)),
        None if current.is_some() && limit.is_none() => Some(SpendChange::SetPolicy(None)),
        None => None,
    };
    Ok((limit, change))
}

impl ApiKeySpend {
    /// 不根据历史统计回推消费；尚未到达首次边界时，保留启用计划前的已用金额。
    pub(super) fn advance(&mut self, now: i64) -> Result<()> {
        if let Some(due) = self.next_reset_at
            && now >= due
        {
            let policy = self
                .reset_policy
                .as_ref()
                .context("missing spend reset policy")?;
            let (reset, next) = policy.rollover(due, now)?;
            self.spent_custom_nanos = 0;
            self.spent_usd_unconverted_nanos = 0;
            self.reset_at = Some(reset);
            self.next_reset_at = Some(next);
        }
        Ok(())
    }

    pub(super) fn apply_change(&mut self, change: SpendChange, now: i64) -> Result<()> {
        // 先结清旧计划；否则关闭或替换一个已到期的计划会复活上期消费。
        self.advance(now)?;
        match change {
            SpendChange::SetPolicy(policy) => {
                self.next_reset_at = policy
                    .as_ref()
                    .map(|p| p.window(now).map(|(_, end)| end))
                    .transpose()?;
                self.reset_policy = policy.map(Json);
            }
            SpendChange::Reset => {
                self.spent_custom_nanos = 0;
                self.spent_usd_unconverted_nanos = 0;
                self.reset_at = Some(jiff::Timestamp::from_second(now)?.to_string());
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) enum Owner {
    Key,
    Project,
}

// 两种后端使用相同的参数顺序和锁语义。首次建立累计行也必须先取得行锁，
// 不能读出缺行后再把并发触发器写入的金额覆盖成零。
impl Owner {
    fn select(self) -> &'static str {
        match self {
            Self::Key => {
                "SELECT spent_custom_nanos, spent_usd_unconverted_nanos, reset_at, reset_policy, next_reset_at FROM api_key_spend WHERE api_key_id=$1"
            }
            Self::Project => {
                "SELECT spent_custom_nanos, spent_usd_unconverted_nanos, reset_at, reset_policy, next_reset_at FROM project_spend WHERE project_id=$1"
            }
        }
    }

    fn lock(self) -> &'static str {
        match self {
            Self::Key => "INSERT INTO api_key_spend(api_key_id, updated_at) SELECT id, $2 FROM api_keys WHERE id=$1
                ON CONFLICT(api_key_id) DO UPDATE SET updated_at=excluded.updated_at
                RETURNING spent_custom_nanos, spent_usd_unconverted_nanos, reset_at, reset_policy, next_reset_at",
            Self::Project => "INSERT INTO project_spend(project_id, updated_at) SELECT id, $2 FROM projects WHERE id=$1
                ON CONFLICT(project_id) DO UPDATE SET updated_at=excluded.updated_at
                RETURNING spent_custom_nanos, spent_usd_unconverted_nanos, reset_at, reset_policy, next_reset_at",
        }
    }

    fn update(self) -> &'static str {
        match self {
            Self::Key => {
                "UPDATE api_key_spend SET spent_custom_nanos=$1, spent_usd_unconverted_nanos=$2, reset_at=$3, reset_policy=$4, next_reset_at=$5 WHERE api_key_id=$6"
            }
            Self::Project => {
                "UPDATE project_spend SET spent_custom_nanos=$1, spent_usd_unconverted_nanos=$2, reset_at=$3, reset_policy=$4, next_reset_at=$5 WHERE project_id=$6"
            }
        }
    }
}

#[derive(sqlx::FromRow)]
pub(super) struct ProjectRow {
    #[sqlx(flatten)]
    pub(super) project: crate::db::models::Project,
    #[sqlx(flatten)]
    pub(super) spend: ApiKeySpend,
}

macro_rules! store {
    ($module:ident, $pool:ty, $conn:ty) => {
        pub(in crate::storage) mod $module {
            use super::*;

            pub(in crate::storage) async fn get(
                pool: &$pool,
                owner: Owner,
                id: &str,
            ) -> Result<ApiKeySpend> {
                let mut spend = sqlx::query_as::<_, ApiKeySpend>(owner.select())
                    .bind(id)
                    .fetch_optional(pool)
                    .await?
                    .unwrap_or_default();
                spend.advance(Utc::now().timestamp())?;
                Ok(spend)
            }

            pub(in crate::storage) async fn change(
                tx: &mut $conn,
                owner: Owner,
                id: &str,
                change: SpendChange,
            ) -> Result<ApiKeySpend> {
                let mut row = sqlx::query_as::<_, ApiKeySpend>(owner.lock())
                    .bind(id)
                    .bind(Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true))
                    .fetch_optional(&mut *tx)
                    .await?
                    .with_context(|| match owner {
                        Owner::Key => format!("api key not found: {id}"),
                        Owner::Project => format!("project not found: {id}"),
                    })?;
                row.apply_change(change, Utc::now().timestamp())?;
                sqlx::query(owner.update())
                    .bind(row.spent_custom_nanos)
                    .bind(row.spent_usd_unconverted_nanos)
                    .bind(&row.reset_at)
                    .bind(&row.reset_policy)
                    .bind(row.next_reset_at)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                Ok(row)
            }
        }
    };
}

store!(sqlite, sqlx::SqlitePool, sqlx::SqliteConnection<'_>);
store!(postgres, sqlx::PgPool, sqlx::PgConnection<'_>);
