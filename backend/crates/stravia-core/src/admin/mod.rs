use anyhow::Context;
use chrono::{DateTime, Utc};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Gateway;
use crate::auth::types::{
    AuthBindingStatus, AuthCompletionInput, AuthCompletionValue, AuthScheme, AuthSession,
    AuthSessionCandidate, AuthSessionInitData, AuthSessionReadyData, AuthSessionStatus,
    AuthSessionStatusData, CredentialBundle, OAuthCallbackMode, OAuthSessionStartOptions,
    StoredCredential, UpdateAuthSession,
};
use crate::db::models::*;

mod api_keys;
mod auth_data;
mod connect_clients;
mod credential_masking;
mod credential_protection;
mod extensions;
pub mod identity;
mod media;
mod media_generation;
mod model_data;
mod money;
mod oauth;
mod platform_llm;
mod projects;
pub(crate) use oauth::runtime::{OAuthRefreshRuntime, provider_oauth_needs_refresh};
mod observability;
mod observation_masking;
#[cfg(feature = "test-support")]
mod observation_test_support;
#[cfg(feature = "test-support")]
pub use observation_test_support::SeededInteraction;
pub mod provider_account_hold;
pub mod provider_allowance;
mod provider_connection;
pub(crate) mod routes;
pub mod settings;
pub mod updates;
mod web_access;
mod web_search;
pub mod worker_components;
pub mod worker_models;
pub mod workers;

pub use crate::flight_recorder::{
    PlatformErrorDetail, PlatformErrorPage, PlatformErrorQuery, PlatformErrorSummary,
};
pub use crate::interaction_observation::CredentialVisibility;
pub use crate::interaction_observation::{
    BundleRequest, BundleResourceKind, BundleStream, ClearHistoryResult, ClientErrorDetail,
    ClientErrorPage, ClientErrorQuery, ClientErrorSummary, ConfirmedUsage,
    CredentialDiscoveryError, CredentialDiscoveryField, CredentialDiscoveryHit,
    CredentialDiscoveryHitDetail, CredentialDiscoveryItem, CredentialDiscoveryPage,
    CredentialDiscoveryQuery, CredentialDiscoveryReuse, CredentialDiscoveryReuseQuery,
    CredentialDiscoveryReuses, DebugState, DownloadTicket, ForestPage, ForestQuery, ForestRoot,
    InteractionDetail, InteractionEventsPage, InteractionEventsQuery, InteractionSnapshot,
    InteractionSummary, KnownInteraction, ObservationChange, ObservationContentBatch,
    ObservationEvent, ObservationQueryError, ObservationStream, ObservationUpdate, RejectionDetail,
    RejectionPage, RejectionQuery, RejectionSummary, RootChange, RootChangesBaseline,
    RootChangesPage, RootChangesQuery, RunDetail, TraceManifest, UpstreamAttemptTiming,
    UpstreamErrorDetail, UpstreamErrorPage, UpstreamErrorQuery, UpstreamErrorSummary,
    UsageCoverage,
};
pub use crate::performance::PerformanceRecordingState;
pub use money::{ProviderCostPlanInput, provider_cost_plan_value};
pub use projects::ProjectModel;
pub use provider_connection::{
    ProviderConfigurationPreview, ProviderConfigurationPreviewInput, ProviderConnectionCheckInput,
    ProviderNetworkPermission,
};
pub use routes::{
    BindRouteInput, RouteTargetStatus, TargetGroupThinkingRegenerateInput,
    TargetGroupThinkingResetInput, UnbindRouteInput,
};

use auth_data::*;
use model_data::*;

#[cfg(test)]
#[path = "tests/media_generation.rs"]
mod media_generation_tests;
#[cfg(test)]
mod session_tests;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CopyProviderOptions {
    #[serde(default)]
    pub append_targets: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderOAuthStatusData {
    pub provider_id: String,
    pub provider_name: String,
    pub driver_key: String,
    pub status: String,
    pub expires_at: Option<String>,
    pub resource_url: Option<String>,
    pub subject_id: Option<String>,
    pub last_error: Option<String>,
    pub updated_at: Option<String>,
    pub has_refresh_token: bool,
}

#[derive(Clone)]
pub struct AdminService {
    gw: Gateway,
}

impl AdminService {
    pub fn new(gw: Gateway) -> Self {
        Self { gw }
    }
}

pub(super) fn coded_error(code: &str, message: &str, params: Value) -> anyhow::Error {
    anyhow::anyhow!(
        "{}",
        serde_json::json!({
            "code": code,
            "message": message,
            "params": params,
        })
    )
}
pub(super) fn normalize_name(name: &str, field: &str) -> anyhow::Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        anyhow::bail!("{field} cannot be empty");
    }
    Ok(trimmed.to_string())
}
