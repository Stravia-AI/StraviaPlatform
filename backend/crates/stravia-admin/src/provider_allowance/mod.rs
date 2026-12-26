use serde::{Deserialize, Serialize};

mod samples;
mod service;
mod suspension;

#[derive(Debug, thiserror::Error)]
pub enum ProviderAllowanceGuardError {
    #[error("Provider does not support allowance guards")]
    Unsupported,
    #[error("Allowance guard keys must be nonempty and have no surrounding whitespace")]
    InvalidKey,
    #[error("Model-level allowance items cannot be guarded")]
    ModelLevelKey,
}

pub(crate) use samples::AllowanceSampleStore;
pub(crate) use service::{ProviderAllowanceState, SAMPLE_INTERVAL, sample_scope};

/// Result of a non-initiating read for one provider's allowance:
/// - `Unavailable`: provider does not exist or does not support allowances (HTTP 404).
/// - `Uncached`: eligible provider has no cached snapshot and no in-flight fetch (HTTP 200 `{ data: null }`).
/// - `Snapshot`: cached, joined in-flight, disabled, or credential-invalid snapshot (HTTP 200 `{ data: snapshot }`).
#[derive(Debug, Clone, PartialEq)]
pub enum ProviderAllowanceLookup {
    Unavailable,
    Uncached,
    Snapshot(Box<ProviderAllowanceSnapshot>),
}

/// One eligible provider's entry in the non-blocking allowance list: identity
/// is always present, `snapshot` carries the cached state when one exists, and
/// `refreshing` marks that an upstream fetch is in flight for this provider.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProviderAllowanceTarget {
    pub provider_id: String,
    pub provider_name: String,
    pub catalog_provider_id: String,
    pub channel: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<ProviderAllowanceSnapshot>,
    pub refreshing: bool,
    pub guard_supported: bool,
    pub suspension: Option<stravia_core::db::models::AllowanceSuspension>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_hold: Option<stravia_core::db::models::ProviderAccountHold>,
}

/// Confirmed guard keys and the non-blocking state after the local commit.
/// The snapshot may be absent while the registered background read is pending.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProviderAllowanceGuardUpdate {
    pub keys: Vec<String>,
    pub target: ProviderAllowanceTarget,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProviderAllowanceSnapshot {
    pub provider_id: String,
    pub provider_name: String,
    pub catalog_provider_id: String,
    pub channel: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_label: Option<String>,
    /// Human-readable upstream account identity reported by the vendor
    /// (email, username or nickname); absent when the vendor has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_label: Option<String>,
    /// Billing mode and plan price the vendor plugin established for this
    /// account. A suggestion for the Provider cost plan, never applied
    /// automatically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing: Option<ProviderAllowanceBilling>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets: Option<ProviderAllowanceResets>,
    pub status: ProviderAllowanceStatus,
    pub allowances: Vec<Allowance>,
    pub models: Vec<ModelAllowance>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetched_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ProviderAllowanceError>,
    pub guard_supported: bool,
    pub missing_guarded_keys: Vec<String>,
    pub suspension: Option<stravia_core::db::models::AllowanceSuspension>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_hold: Option<stravia_core::db::models::ProviderAccountHold>,
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderAllowanceResetError {
    #[error(
        "This process cannot confirm the previous reset outcome. Review upstream Usage before taking further action."
    )]
    UnknownRequest,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProviderAllowanceResetRequest {
    pub grant_id: String,
    pub request_id: String,
    /// True only when reconciling a previously submitted request ID.
    #[serde(default)]
    pub retry: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderAllowanceResetResult {
    pub outcome: ProviderAllowanceResetOutcome,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAllowanceResetOutcome {
    Reset,
    AlreadyUsed,
    NotLimited,
    Cooldown,
    Ineligible,
    Unavailable,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderAllowanceResets {
    pub remaining: u32,
    pub grants: Vec<ProviderAllowanceResetGrant>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderAllowanceResetGrant {
    pub id: String,
    pub label: Option<String>,
    pub remaining: u32,
    pub expires_at: Option<i64>,
    pub usable: bool,
    pub unavailable_reason: Option<ProviderAllowanceResetUnavailableReason>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAllowanceResetUnavailableReason {
    Expired,
    NotStarted,
    Paused,
    NotLimited,
    Cooldown,
    Ineligible,
    Exhausted,
    Unavailable,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAllowanceStatus {
    Fresh,
    Stale,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderAllowanceBilling {
    pub kind: ProviderAllowanceBillingKind,
    /// Billing cycle of a subscription, when known. A price implies a period.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub period: Option<ProviderAllowanceBillingPeriod>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<ProviderAllowanceBillingPrice>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAllowanceBillingKind {
    Usage,
    Subscription,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAllowanceBillingPeriod {
    Month,
    Year,
}

/// Plan fee for one period. `amount` is a positive decimal string and
/// `currency` an upper-case ISO 4217 code; neither is converted by Core.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderAllowanceBillingPrice {
    pub amount: String,
    pub currency: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Allowance {
    pub guarded: bool,
    pub key: String,
    pub label: String,
    pub kind: AllowanceKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used: Option<AllowanceAmount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining: Option<AllowanceAmount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<AllowanceAmount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_allowed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub condition: Option<AllowanceCondition>,
    pub forecast: ExhaustionForecast,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AllowanceCondition {
    Normal,
    Tight,
    Exhausted,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ExhaustionForecast {
    pub status: ExhaustionForecastStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub projected_remaining_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exhausts_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ExhaustionForecastStatus {
    NoRisk,
    WillExhaust,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AllowanceKind {
    QuotaWindow,
    RequestAllowance,
    Balance,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AllowanceAmount {
    pub value: f64,
    pub unit: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelAllowance {
    pub model: String,
    pub allowances: Vec<Allowance>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAllowanceVerificationKind {
    Verify,
    Appeal,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderAllowanceVerification {
    pub kind: ProviderAllowanceVerificationKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub learn_more_url: Option<String>,
}

impl ProviderAllowanceVerification {
    pub(crate) fn hold_reason(&self) -> stravia_vendor_sdk::AccountHoldReason {
        match self.kind {
            ProviderAllowanceVerificationKind::Verify => {
                stravia_vendor_sdk::AccountHoldReason::VerificationRequired
            }
            ProviderAllowanceVerificationKind::Appeal => {
                stravia_vendor_sdk::AccountHoldReason::AppealRequired
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderAllowanceError {
    pub category: ProviderAllowanceErrorCategory,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<ProviderAllowanceVerification>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAllowanceErrorCategory {
    /// Upstream explicitly disabled the display of quota readings.
    VisibilityDisabled,
    /// The check succeeded without reporting a usable quota reading.
    NoData,
    /// The allowance request was denied; no inference about credential validity.
    PermissionDenied,
    Authentication,
    VerificationRequired,
    RateLimited,
    Timeout,
    UpstreamUnavailable,
    InvalidResponse,
}
