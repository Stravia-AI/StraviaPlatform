use chrono::{SecondsFormat, Utc};
use rust_decimal::Decimal;

use super::*;
use crate::pricing::{Amount, CostBasis, CustomCurrency};
use crate::storage::money;
use crate::storage::spend::{Owner, SpendChange, postgres as spends};
use crate::storage::traits::{
    ApiKeySpend, MoneyStore, NewProviderCostPlan, ProjectSpend, ProviderCostPlan, UserSpend,
    UserSpendChange,
};

const CURRENCY_WRITE_LOCK: i64 = 0x0053_5452_4156_4941;

/// 与观测事务的序列独占锁互斥，管理写之间仍可并发。先于主体行锁取得，
/// 防止首次启用计划或清零跨过边界时，入账读到旧计划却累加进新周期行。
pub(super) async fn lock_spend_change(tx: &mut sqlx::PgConnection<'_>) -> anyhow::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtext(current_schema()),hashtext('observation_event_sequence'))")
        .execute(tx)
        .await?;
    Ok(())
}

type PlanRow = (
    String,
    String,
    i64,
    String,
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<String>,
    String,
);

fn plan_from_row(row: PlanRow) -> anyhow::Result<ProviderCostPlan> {
    let (id, provider_id, effective_from, basis, period, usd, custom, currency, created_at) = row;
    let period = period
        .as_deref()
        .map(money::parse_subscription_period)
        .transpose()?;
    let price_currency = currency
        .as_deref()
        .map(money::parse_currency_kind)
        .transpose()?;
    Ok(ProviderCostPlan {
        id,
        provider_id,
        effective_from,
        basis: money::parse_cost_basis(&basis)?,
        period,
        price: usd.map(|usd_nanos| Amount {
            usd_nanos,
            custom_nanos: custom,
        }),
        price_currency,
        created_at,
    })
}

impl PostgresStorage {
    fn now_rfc3339() -> String {
        Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
    }
}

#[async_trait]
impl MoneyStore for PostgresStorage {
    async fn custom_currency(&self) -> anyhow::Result<Option<CustomCurrency>> {
        let row: Option<(String,)> = sqlx::query_as("SELECT value FROM settings WHERE name = $1")
            .bind(money::CUSTOM_CURRENCY_SETTING_KEY)
            .fetch_optional(&self.pool)
            .await?;
        row.map(|(value,)| money::parse_custom_currency(&value))
            .transpose()
    }

    async fn save_custom_currency(
        &self,
        symbol: &str,
        usd_rate: Decimal,
        expected: Option<&CustomCurrency>,
    ) -> anyhow::Result<CustomCurrency> {
        let symbol = symbol.trim().to_string();
        let mut tx = self.pool.begin_write().await?;
        // First setup converts every spend limit exactly once; serialize all
        // currency writes with a transaction-scoped advisory lock.
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(CURRENCY_WRITE_LOCK)
            .execute(&mut *tx)
            .await?;
        let existing: Option<(String,)> =
            sqlx::query_as("SELECT value FROM settings WHERE name = $1")
                .bind(money::CUSTOM_CURRENCY_SETTING_KEY)
                .fetch_optional(&mut *tx)
                .await?;
        let current = existing
            .map(|(raw,)| money::parse_custom_currency(&raw))
            .transpose()?;
        anyhow::ensure!(current.as_ref() == expected, "currency write conflict");
        let currency = match current {
            Some(mut currency) => {
                currency.symbol = symbol;
                currency.usd_rate = usd_rate;
                currency.validate()?;
                currency
            }
            None => {
                let currency = CustomCurrency {
                    symbol,
                    usd_rate,
                    first_rate: usd_rate,
                    configured_at: Self::now_rfc3339(),
                };
                currency.validate()?;
                // The only limit conversion ever performed: management config,
                // in the same transaction as the first setting write.
                let limits: Vec<(String, i64)> = sqlx::query_as(
                    "SELECT id, spend_limit_nanos FROM api_keys WHERE spend_limit_nanos IS NOT NULL",
                )
                .fetch_all(&mut *tx)
                .await?;
                for (id, nanos) in limits {
                    let converted = crate::pricing::display_nanos(0, nanos, Some(&currency))
                        .context("spend limit exceeds the supported range")?;
                    sqlx::query("UPDATE api_keys SET spend_limit_nanos = $1 WHERE id = $2")
                        .bind(converted)
                        .bind(id)
                        .execute(&mut *tx)
                        .await?;
                }
                let project_limits: Vec<(String, i64)> = sqlx::query_as(
                    "SELECT id, spend_limit_nanos FROM projects WHERE spend_limit_nanos IS NOT NULL",
                )
                .fetch_all(&mut *tx)
                .await?;
                for (id, nanos) in project_limits {
                    let converted = crate::pricing::display_nanos(0, nanos, Some(&currency))
                        .context("project spend limit exceeds the supported range")?;
                    sqlx::query("UPDATE projects SET spend_limit_nanos = $1 WHERE id = $2")
                        .bind(converted)
                        .bind(id)
                        .execute(&mut *tx)
                        .await?;
                }
                spends::convert_user_limits(&mut tx, &currency).await?;
                currency
            }
        };
        let encoded = money::encode_custom_currency(&currency)?;
        sqlx::query(
            "INSERT INTO settings (name, value, updated_at) VALUES ($1, $2, CURRENT_TIMESTAMP) \
             ON CONFLICT(name) DO UPDATE SET value=EXCLUDED.value, \
             updated_at=EXCLUDED.updated_at",
        )
        .bind(money::CUSTOM_CURRENCY_SETTING_KEY)
        .bind(encoded)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(currency)
    }

    async fn provider_cost_plans(
        &self,
        provider_id: &str,
    ) -> anyhow::Result<Vec<ProviderCostPlan>> {
        let rows: Vec<PlanRow> = sqlx::query_as(
            "SELECT id, provider_id, effective_from, basis, period, price_usd_nanos, \
             price_custom_nanos, price_currency, created_at FROM provider_cost_plans \
             WHERE provider_id = $1 ORDER BY effective_from DESC, id DESC",
        )
        .bind(provider_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(plan_from_row).collect()
    }

    async fn all_provider_cost_plans(&self) -> anyhow::Result<Vec<ProviderCostPlan>> {
        let rows: Vec<PlanRow> = sqlx::query_as(
            "SELECT id, provider_id, effective_from, basis, period, price_usd_nanos, \
             price_custom_nanos, price_currency, created_at FROM provider_cost_plans \
             ORDER BY provider_id ASC, effective_from ASC, id ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(plan_from_row).collect()
    }

    async fn append_provider_cost_plan(
        &self,
        provider_id: &str,
        input: NewProviderCostPlan,
    ) -> anyhow::Result<ProviderCostPlan> {
        money::validate_new_cost_plan(&input)?;
        let mut tx = self.pool.begin_write().await?;
        let exists: Option<String> =
            sqlx::query_scalar("SELECT id FROM providers WHERE id = $1 FOR UPDATE")
                .bind(provider_id)
                .fetch_optional(&mut *tx)
                .await?;
        anyhow::ensure!(exists.is_some(), "provider not found: {provider_id}");
        let custom = {
            let row: Option<(String,)> =
                sqlx::query_as("SELECT value FROM settings WHERE name = $1")
                    .bind(money::CUSTOM_CURRENCY_SETTING_KEY)
                    .fetch_optional(&mut *tx)
                    .await?;
            row.map(|(value,)| money::parse_custom_currency(&value))
                .transpose()?
        };
        let (period, price, currency) = match input.basis {
            CostBasis::Untracked | CostBasis::Usage => (None, None, None),
            CostBasis::Subscription => {
                let period = input.period.context("subscription requires a period")?;
                let amount = input.price.context("subscription requires a price")?;
                let currency = input
                    .currency
                    .context("subscription requires a price currency")?;
                let frozen = crate::pricing::freeze_amount(amount, currency, custom.as_ref())
                    .context("subscription price could not be frozen")?;
                (Some(period), Some(frozen), Some(currency))
            }
        };
        let id = stravia_runtime_contract::identifier::new_type_id(
            stravia_runtime_contract::identifier::prefix::PRV,
        );
        let now = Utc::now();
        let previous: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(effective_from), 0) FROM provider_cost_plans \
             WHERE provider_id = $1",
        )
        .bind(provider_id)
        .fetch_one(&mut *tx)
        .await?;
        let effective_from = now.timestamp_millis().max(
            previous
                .checked_add(1)
                .context("cost plan timestamp overflow")?,
        );
        let created_at = now.to_rfc3339_opts(SecondsFormat::Millis, true);
        sqlx::query(
            "INSERT INTO provider_cost_plans (id, provider_id, effective_from, basis, period, \
             price_usd_nanos, price_custom_nanos, price_currency, created_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(&id)
        .bind(provider_id)
        .bind(effective_from)
        .bind(money::cost_basis_str(input.basis))
        .bind(period.map(money::subscription_period_str))
        .bind(price.as_ref().map(|price| price.usd_nanos))
        .bind(price.as_ref().and_then(|price| price.custom_nanos))
        .bind(currency.map(money::currency_kind_str))
        .bind(&created_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(ProviderCostPlan {
            id,
            provider_id: provider_id.to_string(),
            effective_from,
            basis: input.basis,
            period,
            price,
            price_currency: currency,
            created_at,
        })
    }

    async fn user_spend(&self, user_id: &str) -> anyhow::Result<UserSpend> {
        spends::get_user(&self.pool, user_id).await
    }

    async fn change_user_spend(
        &self,
        user_id: &str,
        change: UserSpendChange,
        expected: &UserSpend,
    ) -> anyhow::Result<UserSpend> {
        let mut tx = self.pool.begin_write().await?;
        sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
            .bind(CURRENCY_WRITE_LOCK)
            .execute(&mut *tx)
            .await?;
        lock_spend_change(&mut tx).await?;
        let row = spends::change_user(&mut tx, user_id, change, expected).await?;
        tx.commit().await?;
        Ok(row)
    }

    async fn api_key_spend(&self, api_key_id: &str) -> anyhow::Result<ApiKeySpend> {
        spends::get(&self.pool, Owner::Key, api_key_id).await
    }

    async fn reset_api_key_spend(&self, api_key_id: &str) -> anyhow::Result<ApiKeySpend> {
        let mut tx = self.pool.begin().await?;
        lock_spend_change(&mut tx).await?;
        let spend = spends::change(&mut tx, Owner::Key, api_key_id, SpendChange::Reset).await?;
        tx.commit().await?;
        Ok(spend)
    }

    async fn project_spend(&self, project_id: &str) -> anyhow::Result<ProjectSpend> {
        spends::get(&self.pool, Owner::Project, project_id).await
    }

    async fn reset_project_spend(&self, project_id: &str) -> anyhow::Result<ProjectSpend> {
        let mut tx = self.pool.begin().await?;
        lock_spend_change(&mut tx).await?;
        let spend = spends::change(&mut tx, Owner::Project, project_id, SpendChange::Reset).await?;
        tx.commit().await?;
        Ok(spend)
    }
}
