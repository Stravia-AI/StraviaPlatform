use super::*;
use identity::{
    AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef, AuthorizationDenied,
};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::str::FromStr;
use stravia_core::pricing::{CostBasis, CurrencyKind, CustomCurrency, SubscriptionPeriod};
use stravia_core::storage::traits::UserSpendChange;
use stravia_core::storage::traits::{ApiKeySpend, NewProviderCostPlan, ProviderCostPlan};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderCostPlanPriceInput {
    pub amount: String,
    pub currency: CurrencyKind,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderCostPlanInput {
    pub basis: CostBasis,
    #[serde(default)]
    pub period: Option<SubscriptionPeriod>,
    #[serde(default)]
    pub price: Option<ProviderCostPlanPriceInput>,
}

impl ProviderCostPlanInput {
    fn into_new(self) -> anyhow::Result<NewProviderCostPlan> {
        let currency = self.price.as_ref().map(|price| price.currency);
        let price = self
            .price
            .map(|price| {
                Decimal::from_str(price.amount.trim())
                    .context("price.amount must be a decimal number")
            })
            .transpose()?;
        Ok(NewProviderCostPlan {
            basis: self.basis,
            period: self.period,
            price,
            currency,
        })
    }
}

impl AdminService {
    /// 查询当前用户的跨项目消费，或在全局安全管理授权后变更本层额度。
    /// 只使用认证身份；权限、金额、周期和存储错误均返回给宿主。
    pub async fn user_spend(
        &self,
        principal: &AdminPrincipal,
        authorizer: &dyn AdminAuthorizer,
        change: Option<UserSpendChange>,
    ) -> anyhow::Result<Value> {
        let id = principal.user_id.as_str();
        if id.trim().is_empty() {
            return Err(
                AuthorizationDenied::forbidden("forbidden", "User identity required").into(),
            );
        }
        let access = if principal.project_scopes.is_some() {
            Err(AuthorizationDenied::forbidden(
                "forbidden",
                "Global security management required",
            ))
        } else {
            authorizer
                .authorize(
                    principal,
                    AdminAction::ManageSecurity,
                    &AdminResourceRef::new("user_quota", Some(id)),
                )
                .await
        };
        let can_manage = access.is_ok();
        let store = self.gw.storage.money();
        let writing = change.is_some();
        let row = match change {
            Some(change) => {
                access?;
                let expected = store.user_spend(id).await?;
                let _save = stravia_core::rpm::CONFIG_WRITE.lock().await;
                store.change_user_spend(id, change, &expected).await?
            }
            None => store.user_spend(id).await?,
        };
        let projected = async {
            with_spend(
                serde_json::json!({"user_id": id, "can_manage": can_manage}),
                row.spend_limit_nanos,
                &row.spend,
                self.custom_currency().await?.as_ref(),
            )
        }
        .await;
        if writing {
            projected.context(OperationCommitted)
        } else {
            projected
        }
    }

    pub async fn custom_currency(&self) -> anyhow::Result<Option<CustomCurrency>> {
        self.gw.storage.money().custom_currency().await
    }

    pub async fn save_custom_currency(
        &self,
        symbol: &str,
        usd_rate: &str,
    ) -> anyhow::Result<CustomCurrency> {
        let symbol = symbol.trim();
        anyhow::ensure!(!symbol.is_empty(), "currency symbol cannot be empty");
        let usd_rate =
            Decimal::from_str(usd_rate.trim()).context("usd_rate must be a decimal number")?;
        anyhow::ensure!(usd_rate > Decimal::ZERO, "usd_rate must be positive");
        let expected = self.custom_currency().await?;
        let _save = stravia_core::rpm::CONFIG_WRITE.lock().await;
        let currency = self
            .gw
            .storage
            .money()
            .save_custom_currency(symbol, usd_rate, expected.as_ref())
            .await?;
        self.gw.apply_custom_currency(Some(currency.clone()));
        stravia_core::storage::bump_config_epoch(self.gw.storage.settings())
            .await
            .context(OperationCommitted)?;
        Ok(currency)
    }

    pub async fn provider_cost_plans(
        &self,
        provider_id: &str,
    ) -> anyhow::Result<Vec<ProviderCostPlan>> {
        self.gw
            .storage
            .providers()
            .get(provider_id)
            .await?
            .with_context(|| crate::AdminErrorKind::NotFound.plain("provider not found"))?;
        self.gw
            .storage
            .money()
            .provider_cost_plans(provider_id)
            .await
    }

    pub async fn current_provider_cost_plan(
        &self,
        provider_id: &str,
    ) -> anyhow::Result<Option<ProviderCostPlan>> {
        self.gw
            .storage
            .money()
            .current_provider_cost_plan(provider_id)
            .await
    }

    /// The plan in effect per Provider, keyed by Provider id; batch form of
    /// [`AdminService::current_provider_cost_plan`].
    pub async fn current_provider_cost_plans(
        &self,
    ) -> anyhow::Result<HashMap<String, ProviderCostPlan>> {
        self.gw.storage.money().current_provider_cost_plans().await
    }

    pub async fn append_provider_cost_plan(
        &self,
        provider_id: &str,
        input: ProviderCostPlanInput,
    ) -> anyhow::Result<ProviderCostPlan> {
        let input = input.into_new()?;
        stravia_core::storage::money::validate_new_cost_plan(&input)?;
        anyhow::ensure!(
            input.currency != Some(CurrencyKind::Custom)
                || self.gw.custom_currency_snapshot().is_some(),
            "custom currency is not configured"
        );
        self.gw
            .storage
            .providers()
            .get(provider_id)
            .await?
            .with_context(|| crate::AdminErrorKind::NotFound.plain("provider not found"))?;
        let _save = stravia_core::rpm::CONFIG_WRITE.lock().await;
        let plan = self
            .gw
            .storage
            .money()
            .append_provider_cost_plan(provider_id, input)
            .await?;
        stravia_core::storage::bump_config_epoch(self.gw.storage.settings())
            .await
            .context(crate::OperationCommitted)?;
        Ok(plan)
    }

    /// Validate a proposed schedule without writing it. Returns the next RFC3339 UTC
    /// boundary using the server clock, or an error for invalid calendar settings.
    pub fn preview_spend_reset(
        policy: &stravia_core::spend_reset::SpendResetPolicy,
    ) -> anyhow::Result<String> {
        let (_, next) = policy.window(Utc::now().timestamp())?;
        reset_timestamp(next)
    }

    pub async fn api_key_spend(&self, id: &str) -> anyhow::Result<ApiKeySpend> {
        self.api_keys_store()?
            .get(id)
            .await?
            .with_context(|| crate::AdminErrorKind::NotFound.plain("api key not found"))?;
        self.gw.storage.money().api_key_spend(id).await
    }

    pub async fn reset_api_key_spend(&self, id: &str) -> anyhow::Result<ApiKeySpend> {
        self.gw.storage.money().reset_api_key_spend(id).await
    }

    pub async fn project_spend(
        &self,
        id: &str,
    ) -> anyhow::Result<stravia_core::storage::traits::ProjectSpend> {
        self.projects_store()?
            .get(id)
            .await?
            .with_context(|| crate::AdminErrorKind::NotFound.plain("project not found"))?;
        self.gw.storage.money().project_spend(id).await
    }

    pub async fn reset_project_spend(
        &self,
        id: &str,
    ) -> anyhow::Result<stravia_core::storage::traits::ProjectSpend> {
        self.gw.storage.money().reset_project_spend(id).await
    }

    pub async fn project_spend_json(
        &self,
        spend: &stravia_core::storage::traits::ProjectSpend,
    ) -> anyhow::Result<serde_json::Value> {
        let custom = self.custom_currency().await?;
        Self::project_spend_json_with_currency(spend, custom.as_ref())
    }

    pub fn project_spend_json_with_currency(
        spend: &stravia_core::storage::traits::ProjectSpend,
        custom: Option<&CustomCurrency>,
    ) -> anyhow::Result<serde_json::Value> {
        spend_value(spend, custom).map(|(_, value)| value)
    }

    pub async fn api_key_spend_json(
        &self,
        spend: &ApiKeySpend,
    ) -> anyhow::Result<serde_json::Value> {
        let custom = self.custom_currency().await?;
        Self::api_key_spend_json_with_currency(spend, custom.as_ref())
    }

    pub fn api_key_spend_json_with_currency(
        spend: &ApiKeySpend,
        custom: Option<&CustomCurrency>,
    ) -> anyhow::Result<serde_json::Value> {
        spend_value(spend, custom).map(|(_, value)| value)
    }

    /// Management projection with display-currency strings for spend.
    pub async fn api_key_json(
        &self,
        key: &stravia_core::db::models::ApiKeyWithBindings,
    ) -> anyhow::Result<serde_json::Value> {
        let custom = self.custom_currency().await?;
        self.api_key_json_with_currency(key, custom.as_ref())
    }

    /// 按管理面契约输出密钥、归属和指定币种的余额；金额转换或序列化失败时返回错误。
    pub fn api_key_json_with_currency(
        &self,
        key: &stravia_core::db::models::ApiKeyWithBindings,
        custom: Option<&CustomCurrency>,
    ) -> anyhow::Result<serde_json::Value> {
        let mut value = serde_json::to_value(key)?;
        let fields = value.as_object_mut().context("expected API key object")?;
        fields.remove("key");
        let preview = if key.token.chars().count() > 14 {
            let prefix: String = key.token.chars().take(6).collect();
            let suffix: String = key.token.chars().rev().take(4).collect();
            format!(
                "{prefix}••••••••{}",
                suffix.chars().rev().collect::<String>()
            )
        } else {
            "••••••••".to_owned()
        };
        fields.insert("key_preview".into(), preview.into());
        fields.insert(
            "ownership".into(),
            serde_json::to_value(crate::KeyOwnership::of(key))?,
        );
        with_spend(value, key.spend_limit_nanos, &key.spend, custom)
    }

    pub async fn project_json(
        &self,
        project: &stravia_core::db::models::ProjectWithBindings,
    ) -> anyhow::Result<serde_json::Value> {
        let custom = self.custom_currency().await?;
        self.project_json_with_currency(project, custom.as_ref())
    }

    pub fn project_json_with_currency(
        &self,
        project: &stravia_core::db::models::ProjectWithBindings,
        custom: Option<&CustomCurrency>,
    ) -> anyhow::Result<serde_json::Value> {
        with_spend(
            serde_json::to_value(project)?,
            project.spend_limit_nanos,
            &project.spend,
            custom,
        )
    }
}

fn reset_timestamp(seconds: i64) -> anyhow::Result<String> {
    Ok(DateTime::<Utc>::from_timestamp(seconds, 0)
        .context("spend reset timestamp out of range")?
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

// Keep the display-currency nanos for available balance rather than converting twice.
fn spend_value(
    spend: &ApiKeySpend,
    custom: Option<&CustomCurrency>,
) -> anyhow::Result<(i64, Value)> {
    let spent = stravia_core::pricing::display_nanos(
        spend.spent_custom_nanos,
        spend.spent_usd_unconverted_nanos,
        custom,
    )
    .context("spent amount exceeds the supported range")?;
    let value = serde_json::json!({
        "spent": stravia_core::pricing::nanos_to_decimal_string(spent),
        "reset_at": spend.reset_at,
        "next_reset_at": spend.next_reset_at.map(reset_timestamp).transpose()?,
    });
    Ok((spent, value))
}

fn with_spend(
    mut value: Value,
    limit: Option<i64>,
    spend: &ApiKeySpend,
    custom: Option<&CustomCurrency>,
) -> anyhow::Result<Value> {
    let (spent, summary) = spend_value(spend, custom)?;
    let object = value
        .as_object_mut()
        .context("spend projection is not an object")?;
    let amount = |nanos| Value::String(stravia_core::pricing::nanos_to_decimal_string(nanos));
    object.insert("spend_limit".into(), limit.map_or(Value::Null, amount));
    object.insert(
        "spend_reset_policy".into(),
        serde_json::to_value(&spend.reset_policy)?,
    );
    object.insert("spend".into(), summary);
    object.insert(
        "spend_available".into(),
        limit.map_or(Value::Null, |limit| {
            amount(limit.saturating_sub(spent).max(0))
        }),
    );
    Ok(value)
}

/// Management projection for one Provider cost plan. `Custom` prices must
/// carry their frozen custom amount; a missing side is an internal error, never
/// a silent USD fallback.
pub fn provider_cost_plan_value(plan: &ProviderCostPlan) -> anyhow::Result<serde_json::Value> {
    let price = match (plan.price.as_ref(), plan.price_currency) {
        (None, _) => None,
        (Some(_), None) => {
            anyhow::bail!("cost plan price currency is missing");
        }
        (Some(amount), Some(currency)) => Some(serde_json::json!({
            "amount": stravia_core::storage::money::amount_in_currency(amount, currency)?,
            "currency": currency,
        })),
    };
    Ok(serde_json::json!({
        "id": plan.id,
        "provider_id": plan.provider_id,
        "effective_from": plan.effective_from,
        "basis": plan.basis,
        "period": plan.period,
        "price": price,
        "created_at": plan.created_at,
    }))
}
