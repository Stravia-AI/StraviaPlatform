//! 项目与密钥共用额度状态。读取只投影有效周期；入账或管理写入时才持久化。
use anyhow::{Context, Result, ensure};
use chrono::{SecondsFormat, Utc};
use sqlx::types::Json;

use super::money::parse_spend_limit;
use super::traits::{ApiKeySpend, UserSpend, UserSpendChange};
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

impl UserSpend {
    // 配置更新保留并发入账；清零还必须确认消费快照未变。
    pub(super) fn apply_checked(
        &mut self,
        change: UserSpendChange,
        expected: &UserSpend,
    ) -> Result<()> {
        let now = Utc::now().timestamp();
        self.spend.advance(now)?;
        ensure!(
            self.spend_limit_nanos == expected.spend_limit_nanos
                && self.spend.reset_policy == expected.spend.reset_policy
                && (!matches!(change, UserSpendChange::Reset) || self.spend == expected.spend),
            "spend write conflict"
        );
        self.apply(change, now)
    }
    pub(super) fn apply(&mut self, change: UserSpendChange, now: i64) -> Result<()> {
        match change {
            UserSpendChange::Reset => self.spend.apply_change(SpendChange::Reset, now),
            UserSpendChange::Update(input) => {
                let (limit, change) = merge_limit(
                    self.spend_limit_nanos,
                    input.spend_limit,
                    input.spend_reset_policy,
                )?;
                if let Some(change) = change {
                    self.spend.apply_change(change, now)?;
                } else {
                    self.spend.advance(now)?;
                }
                self.spend_limit_nanos = limit;
                Ok(())
            }
        }
    }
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

            pub(in crate::storage) async fn get_user(pool: &$pool, id: &str) -> Result<UserSpend> {
                let mut row = sqlx::query_as::<_, UserSpend>("SELECT * FROM user_spend WHERE user_id=$1")
                    .bind(id).fetch_optional(pool).await?.unwrap_or_default();
                row.spend.advance(Utc::now().timestamp())?;
                Ok(row)
            }

            pub(in crate::storage) async fn change_user(tx: &mut $conn, id: &str, change: UserSpendChange, expected:&UserSpend) -> Result<UserSpend> {
                let mut row = sqlx::query_as::<_, UserSpend>("INSERT INTO user_spend(user_id) VALUES ($1)
                    ON CONFLICT(user_id) DO UPDATE SET user_id=excluded.user_id RETURNING *")
                    .bind(id).fetch_one(&mut *tx).await?;
                row.apply_checked(change,expected)?;
                sqlx::query("UPDATE user_spend SET spend_limit_nanos=$1, spent_custom_nanos=$2,
                    spent_usd_unconverted_nanos=$3, reset_at=$4, reset_policy=$5, next_reset_at=$6 WHERE user_id=$7")
                    .bind(row.spend_limit_nanos).bind(row.spend.spent_custom_nanos)
                    .bind(row.spend.spent_usd_unconverted_nanos).bind(&row.spend.reset_at)
                    .bind(&row.spend.reset_policy).bind(row.spend.next_reset_at).bind(id)
                    .execute(&mut *tx).await?;
                Ok(row)
            }

            pub(in crate::storage) async fn convert_user_limits(tx: &mut $conn, currency: &crate::pricing::CustomCurrency) -> Result<()> {
                let rows = sqlx::query_as::<_, (String, i64)>("SELECT user_id, spend_limit_nanos FROM user_spend WHERE spend_limit_nanos IS NOT NULL")
                    .fetch_all(&mut *tx).await?;
                for (id, nanos) in rows {
                    let converted = crate::pricing::display_nanos(0, nanos, Some(currency))
                        .context("user spend limit exceeds the supported range")?;
                    sqlx::query("UPDATE user_spend SET spend_limit_nanos=$1 WHERE user_id=$2")
                        .bind(converted).bind(id).execute(&mut *tx).await?;
                }
                Ok(())
            }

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

#[cfg(test)]
mod account_tests {
    use super::*;
    use crate::storage::{PostgresStorage, SqliteStorage, Storage};
    async fn concurrent(a: &dyn Storage, b: &dyn Storage) -> Result<()> {
        let (x, y) = tokio::join!(
            a.money().save_custom_currency("A", 1.into(), None),
            b.money().save_custom_currency("B", 2.into(), None)
        );
        fn winner<T>(x: Result<T>, y: Result<T>) -> T {
            match (x, y) {
                (Ok(value), Err(e)) | (Err(e), Ok(value)) => {
                    assert!(e.to_string().contains("conflict"));
                    value
                }
                _ => panic!("expected exactly one committed write"),
            }
        }
        let saved = winner(x, y);
        assert_eq!(Some(saved), a.money().custom_currency().await?);
        let id = "user";
        let (left, right) = (a.api_keys().unwrap(), b.api_keys().unwrap());
        let (x, y) = tokio::join!(
            left.set_user_rpm_limit(id, Some(3), None),
            right.set_user_rpm_limit(id, Some(5), None)
        );
        winner(x, y);
        let rpm = left.user_rpm_limit(id).await?;
        assert!(matches!(rpm, Some(3 | 5)));
        left.set_user_rpm_limit(id, None, rpm).await?;
        assert_eq!(right.user_rpm_limit(id).await?, None);
        let update = |amount: &str| {
            UserSpendChange::Update(crate::db::models::UpdateUserSpend {
                spend_limit: Some(Some(amount.into())),
                spend_reset_policy: None,
            })
        };
        let before = a.money().user_spend(id).await?;
        let (x, y) = tokio::join!(
            a.money().change_user_spend(id, update("4"), &before),
            b.money().change_user_spend(id, update("7"), &before)
        );
        let spent = winner(x, y);
        assert!(
            b.money()
                .change_user_spend(id, UserSpendChange::Reset, &before)
                .await
                .is_err()
        );
        let reset = b
            .money()
            .change_user_spend(id, UserSpendChange::Reset, &spent)
            .await?;
        assert!(reset.spend.reset_at.is_some());
        assert_eq!(reset.spend_limit_nanos, spent.spend_limit_nanos);
        Ok(())
    }
    #[tokio::test]
    async fn sqlite_account_conflicts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pool = crate::test_support::migrated_sqlite_file_pool(dir.path()).await?;
        concurrent(
            &SqliteStorage::from_pool(pool.clone()),
            &SqliteStorage::from_pool(pool),
        )
        .await
    }
    #[tokio::test]
    async fn postgres_account_conflicts() -> Result<()> {
        let Ok(url) = std::env::var("STRAVIA_TEST_POSTGRES_URL") else {
            return Ok(());
        };
        let isolated =
            crate::test_support::IsolatedPostgresSchema::connect_latest(&url, "stravia_quota", 10)
                .await?;
        let result = concurrent(
            &PostgresStorage::from_pool(isolated.pool.clone()),
            &PostgresStorage::from_pool(isolated.pool.clone()),
        )
        .await;
        isolated.close().await?;
        result
    }
}
