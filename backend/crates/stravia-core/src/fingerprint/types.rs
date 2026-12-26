use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

macro_rules! values {
    ($name:ident {$($variant:ident),+}) => {
        #[derive(Debug,Clone,Copy,PartialEq,Eq,Deserialize,Serialize,ToSchema)]
        #[serde(rename_all="snake_case")]
        pub enum $name { $($variant),+ }
    };
}
values!(FingerprintEffort {
    Off,
    Minimal,
    Low,
    Medium,
    High
});
values!(FingerprintTargetMode { Auto, Manual });
values!(FingerprintMatchKind {
    Exact,
    Normalized,
    Manual,
    Unmatched
});
values!(FingerprintRunOutcome {
    Passed,
    Mismatch,
    Inconclusive
});
values!(FingerprintInconclusiveReason {
    BankUnavailable,
    TargetUnmatched,
    Cancelled,
    Timeout,
    UpstreamError,
    StreamInterrupted,
    Truncated,
    Unscorable,
    Uncalibrated
});
values!(FingerprintState {
    Untested,
    Matched,
    Mismatch,
    Checking,
    Unmatched,
    Inconclusive
});
values!(FingerprintSampleState {
    Skipped,
    Completed,
    Failed
});

#[derive(Clone, Debug)]
pub struct FingerprintProbeRequest {
    pub provider_id: String,
    pub model_id: String,
    pub target_override: Option<String>,
    pub top_k: u8,
    pub min_confidence: f64,
    pub effort: FingerprintEffort,
    pub persist_latest: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct FingerprintScore {
    pub model_id: String,
    pub score: f64,
    pub probability: Option<f64>,
}
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct FingerprintSample {
    pub state: FingerprintSampleState,
    pub finish_reason: Option<String>,
    pub http_status: Option<u16>,
    pub valid: bool,
}
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct FingerprintActiveProbe {
    pub run_id: String,
    pub started_at_unix_ms: i64,
}
#[derive(Clone, Debug, Serialize)]
pub struct FingerprintProbeOutcome {
    pub provider_id: String,
    pub model_id: String,
    pub run_id: String,
    pub started_at_unix_ms: i64,
    pub finished_at_unix_ms: i64,
    pub expected_target_id: Option<String>,
    pub target_match_kind: FingerprintMatchKind,
    pub outcome: FingerprintRunOutcome,
    pub inconclusive_reason: Option<FingerprintInconclusiveReason>,
    pub scores: Vec<FingerprintScore>,
    pub samples: Vec<FingerprintSample>,
    pub bank_version: Option<String>,
    pub bank_sha256: Option<String>,
}
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct FingerprintStatusProjection {
    pub automatic_target_id: Option<String>,
    pub automatic_match_kind: FingerprintMatchKind,
    pub state: FingerprintState,
    pub resolved_target_id: Option<String>,
    pub target_match_kind: FingerprintMatchKind,
    pub active_probe: Option<FingerprintActiveProbe>,
    pub last_run_id: Option<String>,
    pub last_checked_at_unix_ms: Option<i64>,
    pub last_expected_target_id: Option<String>,
    pub last_target_match_kind: Option<FingerprintMatchKind>,
    pub last_outcome: Option<FingerprintRunOutcome>,
    pub last_inconclusive_reason: Option<FingerprintInconclusiveReason>,
    pub last_top1_model_id: Option<String>,
    pub last_top1_confidence: Option<f64>,
    pub last_scores: Vec<FingerprintScore>,
    pub last_samples: Vec<FingerprintSample>,
    pub last_bank_version: Option<String>,
    pub last_bank_sha256: Option<String>,
}
#[derive(Clone, Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FingerprintTargetUpdate {
    pub model_id: String,
    pub target_mode: FingerprintTargetMode,
    pub manual_target_id: Option<String>,
    pub top_k: u8,
    pub min_confidence: f64,
    pub reasoning_effort: FingerprintEffort,
    pub revision: Option<i64>,
}
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct FingerprintDetail {
    pub model_id: String,
    pub target_mode: FingerprintTargetMode,
    pub manual_target_id: Option<String>,
    pub top_k: u8,
    pub min_confidence: f64,
    pub reasoning_effort: FingerprintEffort,
    pub revision: i64,
    pub status: FingerprintStatusProjection,
}
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct FingerprintBankModel {
    pub id: String,
    pub display_name: String,
    pub family: String,
    pub family_name: String,
}
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct FingerprintBankSummary {
    pub available: bool,
    pub read_only: bool,
    pub bank_version: Option<String>,
    pub bank_sha256: Option<String>,
    pub models: Vec<FingerprintBankModel>,
}
#[derive(Debug, thiserror::Error)]
pub enum FingerprintProbeError {
    #[error("provider_not_found")]
    ProviderNotFound,
    #[error("provider_model_not_found")]
    ModelNotFound,
    #[error("invalid_fingerprint_policy")]
    InvalidPolicy,
    #[error("invalid_fingerprint_target")]
    InvalidTarget,
    #[error("fingerprint_revision_conflict")]
    RevisionConflict,
    #[error("fingerprint_probe_in_progress")]
    InProgress,
    #[error("fingerprint_model_ineligible")]
    Ineligible,
    #[error("fingerprint_bank_unavailable")]
    BankUnavailable,
    #[error("fingerprint_bank_refresh_failed")]
    RefreshFailed,
    #[error("fingerprint_internal_error")]
    Internal(#[from] anyhow::Error),
}
