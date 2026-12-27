use chrono::{SecondsFormat, Utc};
use rust_decimal::Decimal;

use super::{Pg18DomainStore, async_trait, providers, spends};
use crate::pricing::{Amount, CostBasis, CustomCurrency};
use crate::storage::money;
use crate::storage::spend::{Owner, SpendChange};
use crate::storage::traits::{
    ApiKeySpend, MoneyStore, NewProviderCostPlan, ProjectSpend, ProviderCostPlan, UserSpend,
    UserSpendChange,
};
use anyhow::Context;

const CURRENCY_WRITE_LOCK: i64 = 0x0053_5452_4156_4941;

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

const PLAN_SQL: &str = r#"SELECT id,provider_id,(extract(epoch FROM effective_from)*1000)::bigint,basis,period,price_usd_nanos,price_custom_nanos,price_currency,
    to_char(created_at AT TIME ZONE 'UTC','YYYY-MM-DD"T"HH24:MI:SS.MS"Z"') FROM provider_cost_plans"#;

#[async_trait]
impl MoneyStore for Pg18DomainStore {
    async fn custom_currency(&self) -> anyhow::Result<Option<CustomCurrency>> {
        let row: Option<(String,)> = sqlx::query_as("SELECT value FROM settings WHERE name = $1")
            .bind(money::CUSTOM_CURRENCY_SETTING_KEY)
            .fetch_optional(self.pool.primary())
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
        let mut tx = self.pool.primary().begin().await?;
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
                    configured_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
                };
                currency.validate()?;
                // The only limit conversion ever performed: management config,
                // in the same transaction as the first setting write.
                for (read, write) in [
                    (
                        "SELECT id,spend_limit_nanos FROM api_keys WHERE spend_limit_nanos IS NOT NULL FOR UPDATE",
                        "UPDATE api_keys SET spend_limit_nanos=$1 WHERE id=$2",
                    ),
                    (
                        "SELECT id,spend_limit_nanos FROM projects WHERE spend_limit_nanos IS NOT NULL FOR UPDATE",
                        "UPDATE projects SET spend_limit_nanos=$1 WHERE id=$2",
                    ),
                    (
                        "SELECT owner_id,spend_limit_nanos FROM spend_ledgers WHERE owner_kind=3 AND spend_limit_nanos IS NOT NULL FOR UPDATE",
                        "UPDATE spend_ledgers SET spend_limit_nanos=$1 WHERE owner_kind=3 AND owner_id=$2",
                    ),
                ] {
                    let limits: Vec<(String, i64)> =
                        sqlx::query_as(read).fetch_all(&mut *tx).await?;
                    for (id, nanos) in limits {
                        let converted = crate::pricing::display_nanos(0, nanos, Some(&currency))
                            .context("spend limit exceeds the supported range")?;
                        sqlx::query(write)
                            .bind(converted)
                            .bind(id)
                            .execute(&mut *tx)
                            .await?;
                    }
                }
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
        let rows: Vec<PlanRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{PLAN_SQL} WHERE provider_id = $1 ORDER BY effective_from DESC, id DESC"
        )))
        .bind(provider_id)
        .fetch_all(self.pool.primary())
        .await?;
        rows.into_iter().map(plan_from_row).collect()
    }

    async fn all_provider_cost_plans(&self) -> anyhow::Result<Vec<ProviderCostPlan>> {
        let rows: Vec<PlanRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{PLAN_SQL} ORDER BY provider_id ASC, effective_from ASC, id ASC"
        )))
        .fetch_all(self.pool.primary())
        .await?;
        rows.into_iter().map(plan_from_row).collect()
    }

    async fn append_provider_cost_plan(
        &self,
        provider_id: &str,
        input: NewProviderCostPlan,
    ) -> anyhow::Result<ProviderCostPlan> {
        money::validate_new_cost_plan(&input)?;
        let mut tx = self.pool.primary().begin().await?;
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
            "SELECT COALESCE(floor(extract(epoch FROM MAX(effective_from))*1000)::bigint, 0) FROM provider_cost_plans \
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
        let plan = ProviderCostPlan {
            id,
            provider_id: provider_id.to_string(),
            effective_from,
            basis: input.basis,
            period,
            price,
            price_currency: currency,
            created_at,
        };
        // 同一 Provider 已加行锁；在插入新计划之前闭合旧区间，二者共享同一毫秒边界。
        sqlx::query("UPDATE provider_cost_plans SET effective_to=to_timestamp($2::bigint/1000.0) WHERE provider_id=$1 AND effective_to IS NULL")
            .bind(provider_id).bind(effective_from).execute(&mut *tx).await?;
        providers::insert_plan(&mut tx, &plan, None).await?;
        tx.commit().await?;
        Ok(plan)
    }

    async fn user_spend(&self, user_id: &str) -> anyhow::Result<UserSpend> {
        spends::get(self, None, user_id).await
    }

    async fn change_user_spend(
        &self,
        user_id: &str,
        change: UserSpendChange,
        expected: &UserSpend,
    ) -> anyhow::Result<UserSpend> {
        let mut tx = self.pool.primary().begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
            .bind(CURRENCY_WRITE_LOCK)
            .execute(&mut *tx)
            .await?;
        let row = spends::change_user(&mut tx, user_id, change, expected).await?;
        tx.commit().await?;
        Ok(row)
    }

    async fn api_key_spend(&self, api_key_id: &str) -> anyhow::Result<ApiKeySpend> {
        Ok(spends::get(self, Some(Owner::Key), api_key_id).await?.spend)
    }

    async fn reset_api_key_spend(&self, api_key_id: &str) -> anyhow::Result<ApiKeySpend> {
        let mut tx = self.pool.primary().begin().await?;
        let spend = spends::change(&mut tx, Owner::Key, api_key_id, SpendChange::Reset).await?;
        tx.commit().await?;
        Ok(spend)
    }

    async fn project_spend(&self, project_id: &str) -> anyhow::Result<ProjectSpend> {
        Ok(spends::get(self, Some(Owner::Project), project_id)
            .await?
            .spend)
    }

    async fn reset_project_spend(&self, project_id: &str) -> anyhow::Result<ProjectSpend> {
        let mut tx = self.pool.primary().begin().await?;
        let spend = spends::change(&mut tx, Owner::Project, project_id, SpendChange::Reset).await?;
        tx.commit().await?;
        Ok(spend)
    }
}
