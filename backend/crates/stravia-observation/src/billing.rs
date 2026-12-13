//! Frozen dual-currency amounts and attempt billing facts shared between observation and pricing.

use chrono::DateTime;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};

const NANOS_PER_UNIT: i64 = 1_000_000_000;

pub mod decimal_string {
    use std::str::FromStr;

    use rust_decimal::Decimal;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &Decimal, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Decimal, D::Error> {
        let value = String::deserialize(deserializer)?;
        Decimal::from_str(&value).map_err(serde::de::Error::custom)
    }
}

/// 金额取整只使用「中点远离零」，与设计文档一致。
fn round_away(value: Decimal) -> Decimal {
    value.round_dp_with_strategy(0, RoundingStrategy::MidpointAwayFromZero)
}

/// 非负 Decimal 乘法；溢出返回 `None`，避免 rust_decimal 的 panic 路径。
fn mul_checked(left: Decimal, right: Decimal) -> Option<Decimal> {
    debug_assert!(!left.is_sign_negative() && !right.is_sign_negative());
    left.checked_mul(right)
}

/// 一笔已冻结的双币种金额，单位为纳（10⁻⁹ 币种单位）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Amount {
    pub usd_nanos: i64,
    /// 已设定自定义币种时按当时汇率冻结的自定义币种金额。
    pub custom_nanos: Option<i64>,
}

impl Amount {
    pub const ZERO: Self = Self {
        usd_nanos: 0,
        custom_nanos: None,
    };

    /// 单笔记录的展示金额（币种单位）。有自定义金额时用它，否则美元 × 首次汇率。
    /// 换算溢出时返回 `None`，不伪造金额。
    pub fn display(self, currency: Option<&CustomCurrency>) -> Option<Decimal> {
        if self.usd_nanos < 0 || self.custom_nanos.is_some_and(|nanos| nanos < 0) {
            tracing::warn!("amount is negative");
            return None;
        }
        let nanos = match currency {
            None => Decimal::from(self.usd_nanos),
            Some(currency) => match self.custom_nanos {
                Some(custom_nanos) => Decimal::from(custom_nanos),
                None => mul_checked(Decimal::from(self.usd_nanos), currency.first_rate)?,
            },
        };
        Some(round_away(nanos) / Decimal::from(NANOS_PER_UNIT))
    }

    /// 单笔记录的展示金额（纳单位）；溢出时返回 `None`。
    pub fn display_nanos(self, currency: Option<&CustomCurrency>) -> Option<i64> {
        if self.usd_nanos < 0 || self.custom_nanos.is_some_and(|nanos| nanos < 0) {
            tracing::warn!("amount is negative");
            return None;
        }
        match currency {
            None => Some(self.usd_nanos),
            Some(currency) => match self.custom_nanos {
                Some(custom_nanos) => Some(custom_nanos),
                None => round_away(mul_checked(
                    Decimal::from(self.usd_nanos),
                    currency.first_rate,
                )?)
                .to_i64(),
            },
        }
    }
}

/// 实例唯一的自定义币种。汇率表示「1 美元 = X 自定义币种」。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomCurrency {
    pub symbol: String,
    #[serde(with = "decimal_string")]
    pub usd_rate: Decimal,
    /// 首次设定时的汇率，写入后永不改变。
    #[serde(with = "decimal_string")]
    pub first_rate: Decimal,
    pub configured_at: String,
}

impl CustomCurrency {
    pub fn validate(&self) -> anyhow::Result<()> {
        let symbol = self.symbol.trim();
        if symbol.is_empty() || symbol.chars().count() > 8 || symbol.chars().any(char::is_control) {
            anyhow::bail!("custom currency symbol must be 1-8 characters after trimming");
        }
        if self.usd_rate <= Decimal::ZERO {
            anyhow::bail!("custom currency rate must be greater than 0");
        }
        if self.first_rate <= Decimal::ZERO {
            anyhow::bail!("custom currency first rate must be greater than 0");
        }
        if DateTime::parse_from_rfc3339(&self.configured_at).is_err() {
            anyhow::bail!("custom currency configured_at must be an RFC 3339 timestamp");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CurrencyKind {
    Usd,
    Custom,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostBasis {
    /// 不计算成本：尝试不记录成本基准，统计既不显示金额也不计入未知。
    #[serde(rename = "none")]
    Untracked,
    #[default]
    Usage,
    Subscription,
}

impl CostBasis {
    /// 尝试记录使用的成本基准；`Untracked` 的尝试不写成本基准，也不估算金额。
    pub fn attempt_basis(self) -> Option<Self> {
        match self {
            Self::Untracked => None,
            Self::Usage | Self::Subscription => Some(self),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", content = "amount", rename_all = "snake_case")]
pub enum BillingOutcome {
    Charged(Amount),
    Unknown,
}

/// 一次 Target 尝试结束时要写入观测的成本与计费事实。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttemptAmounts {
    pub cost_basis: CostBasis,
    /// `None` = 成本未知。
    pub cost: Option<Amount>,
    /// `None` = 不计费。
    pub billing: Option<BillingOutcome>,
}
