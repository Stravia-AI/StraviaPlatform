// 测试网关的异步布局查询深度超过默认的 128。
#![cfg_attr(test, recursion_limit = "256")]

use anyhow::Context;
use chrono::{DateTime, Utc};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use stravia_core::Gateway;
use stravia_core::auth::types::{
    AuthBindingStatus, AuthCompletionInput, AuthCompletionValue, AuthScheme, AuthSession,
    AuthSessionCandidate, AuthSessionInitData, AuthSessionReadyData, AuthSessionStatus,
    AuthSessionStatusData, CredentialBundle, OAuthCallbackMode, OAuthSessionStartOptions,
    UpdateAuthSession,
};
use stravia_core::db::models::*;

pub mod account_preferences;
mod api_keys;
mod auth_data;
mod connect_clients;
mod connect_prompts;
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
pub(crate) use oauth::runtime::OAuthRefreshRuntime;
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
pub mod runtime;
pub mod settings;
pub mod updates;
mod web_access;
pub use web_access::{WebProviderError, WebWriteUnknown};
mod web_search;
pub mod worker_components;
pub mod worker_events;
pub mod worker_models;
pub mod workers;

pub use runtime::{AdminRuntime, GatewayAdminExt, GatewayBuilderAdminExt, PreparedGatewayAdminExt};

pub use api_keys::{CreateManagedApiKey, KeyOwnership, OperationCommitted};
pub use money::{ProviderCostPlanInput, provider_cost_plan_value};
pub use oauth::ProviderOAuthSave;
pub use projects::{ProjectCommitted, ProjectModel};
pub use provider_connection::ProviderAllowanceRefreshFailed;
pub use provider_connection::{
    ProviderConfigurationPreview, ProviderConfigurationPreviewInput, ProviderConnectionCheckInput,
    ProviderNetworkPermission,
};
pub use routes::{
    BatchBindRefreshFailed, BindRouteInput, RouteEdit, RouteSnapshot, RouteTargetStatus,
    TargetGroupThinkingRegenerateInput, TargetGroupThinkingResetInput, UnbindRouteInput,
};
pub use stravia_core::flight_recorder::{
    PlatformErrorDetail, PlatformErrorPage, PlatformErrorQuery, PlatformErrorSummary,
};
pub use stravia_core::interaction_observation::CredentialVisibility;
pub use stravia_core::interaction_observation::{
    BundleRequest, BundleResourceKind, BundleStream, ClearHistoryResult, ClientErrorDetail,
    ClientErrorGroupPage, ClientErrorGroupQuery, ClientErrorGroupSummary, ClientErrorPage,
    ClientErrorQuery, ClientErrorSummary, ConfirmedUsage, CredentialDiscoveryError,
    CredentialDiscoveryField, CredentialDiscoveryHit, CredentialDiscoveryHitDetail,
    CredentialDiscoveryItem, CredentialDiscoveryPage, CredentialDiscoveryQuery,
    CredentialDiscoveryReuse, CredentialDiscoveryReuseQuery, CredentialDiscoveryReuses, DebugState,
    DownloadTicket, ForestPage, ForestQuery, ForestRoot, InteractionDetail, InteractionEventsPage,
    InteractionEventsQuery, InteractionSnapshot, InteractionSummary, KnownInteraction,
    ObservationChange, ObservationContentBatch, ObservationEvent, ObservationQueryError,
    ObservationStream, ObservationUpdate, RejectionDetail, RejectionPage, RejectionQuery,
    RejectionSummary, RootChange, RootChangesBaseline, RootChangesPage, RootChangesQuery,
    RunDetail, TraceManifest, UpstreamAttemptTiming, UpstreamErrorDetail, UpstreamErrorPage,
    UpstreamErrorQuery, UpstreamErrorSummary, UsageCoverage,
};
pub use stravia_core::performance::PerformanceRecordingState;

use auth_data::*;
use model_data::*;

#[cfg(test)]
#[path = "tests/media_generation.rs"]
mod media_generation_tests;
#[cfg(test)]
mod platform_llm_tests;
#[cfg(test)]
mod session_tests;
#[cfg(test)]
#[path = "../../../tests/vendor-acceptance/gateway.rs"]
mod vendor_auxiliary_tests;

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
        runtime::AdminRuntime::ensure_installed(&gw);
        Self { gw }
    }

    pub(crate) fn provider_allowance_state(&self) -> provider_allowance::ProviderAllowanceState {
        runtime::runtime_state_from_gateway(&self.gw, |s| s.provider_allowance_state.clone())
    }

    pub(crate) fn allowance_samples(&self) -> provider_allowance::AllowanceSampleStore {
        runtime::runtime_state_from_gateway(&self.gw, |s| s.allowance_samples.clone())
    }

    pub(crate) fn update_service(&self) -> std::sync::Arc<updates::UpdateService> {
        runtime::runtime_state_from_gateway(&self.gw, |s| std::sync::Arc::clone(&s.update_service))
    }

    pub(crate) fn oauth_refresh(&self) -> std::sync::Arc<OAuthRefreshRuntime> {
        runtime::runtime_state_from_gateway(&self.gw, |s| std::sync::Arc::clone(&s.oauth_refresh))
    }
}

/// 判断完整错误链中是否有数据库或 I/O 故障，供管理服务与 HTTP 适配层区分输入错误。
pub fn is_storage_error(error: &anyhow::Error) -> bool {
    error.is::<api_keys::RevealReadFailed>()
        || error
            .chain()
            .any(|cause| cause.is::<sqlx::Error>() || cause.is::<std::io::Error>())
}

pub(crate) fn coded_error(code: &str, message: &str, params: Value) -> anyhow::Error {
    anyhow::anyhow!(
        "{}",
        serde_json::json!({
            "code": code,
            "message": message,
            "params": params,
        })
    )
}
pub(crate) fn normalize_name(name: &str, field: &str) -> anyhow::Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        anyhow::bail!("{field} cannot be empty");
    }
    Ok(trimmed.to_string())
}
