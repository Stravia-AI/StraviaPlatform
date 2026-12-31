use std::collections::{HashMap, HashSet};

use anyhow::Context;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use stravia_worker_contract::{
    AcceleratorBackend, CapabilitySlot, DeploymentMode, HardwareSnapshot, HubKind,
    ModelCapabilityMetadata, ModelInstallState, ModelLicenseClass, ModelSourceMetadata, NodePolicy,
    RuntimeSnapshot, TelemetrySnapshot, WorkerAdminState, WorkerCapability,
};

use super::AdminService;
use stravia_core::error::ResourceInUseError;
use stravia_worker::{
    CreateWorker, TELEMETRY_BUCKET_MS, TELEMETRY_RETENTION_DAYS, UpdateWorker,
    WorkerCredentialRecord, WorkerCredentialStatus, WorkerDispatchError, WorkerDownloadJobStage,
    WorkerDownloadJobStatus, WorkerDownloadSettings, WorkerEnrollmentTokenRecord,
    WorkerHubCredentialSummary, WorkerHubCredentialsSummary, WorkerListFilter,
    WorkerModelSelectionPolicy, WorkerRecord, WorkerRuntimeConnectionState, WorkerRuntimeSnapshot,
    WorkerRuntimeView, WorkerTelemetryGpuDeviceInfo, WorkerTelemetryHistoryView,
    WorkerTelemetryHistoryWindow, build_telemetry_history_points, delete_hub_credential,
    floor_bucket_start_ms, get_hub_credential_summaries, set_hub_credential,
};

/// Default TTL (15 minutes) for one-time `swe_` remote worker enrollment tokens.
pub const ENROLLMENT_TOKEN_TTL_MS: i64 = 15 * 60 * 1000;
const DEFAULT_TASKS_PAGE_LIMIT: usize = 50;
const MAX_TASKS_PAGE_LIMIT: usize = 200;

/// Transport-agnostic typed error for worker administration operations.
#[derive(Debug, thiserror::Error)]
pub enum WorkerAdminError {
    #[error("{message}")]
    NotFound { code: &'static str, message: String },
    #[error("{message}")]
    QuotaExceeded {
        message: String,
        current_online_worker: OnlineWorkerRef,
        max_online_workers: usize,
    },
    #[error("{message}")]
    Conflict { code: &'static str, message: String },
    #[error("{message}")]
    PreconditionRequired {
        code: &'static str,
        message: String,
        params: serde_json::Value,
    },
    #[error("{message}")]
    UpstreamUnavailable { code: &'static str, message: String },
    #[error(
        "The worker disconnected, but cleanup failed. The worker was not deleted. Refresh its status before continuing."
    )]
    DeleteDisconnectFailed(#[source] WorkerDispatchError),
    #[error("Worker disconnected, but deletion was not confirmed. Refresh before continuing.")]
    DeleteAfterDisconnect(#[source] anyhow::Error),
    #[error("{0}")]
    InvalidInput(String),
}

impl WorkerAdminError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotFound { code, .. } => code,
            Self::QuotaExceeded { .. } => "worker_quota_exceeded",
            Self::Conflict { code, .. } => code,
            Self::PreconditionRequired { code, .. } => code,
            Self::UpstreamUnavailable { code, .. } => code,
            Self::DeleteAfterDisconnect(_) => "worker_delete_partial",
            Self::DeleteDisconnectFailed(_) => "worker_delete_disconnect_failed",
            Self::InvalidInput(_) => "invalid_input",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineWorkerRef {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerQuotaWarning {
    pub code: String,
    pub message: String,
    pub max_online_workers: usize,
    pub active_online_worker: OnlineWorkerRef,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerGpuSummary {
    pub primary_name: String,
    pub backend: AcceleratorBackend,
    pub gpu_count: usize,
    pub total_vram_bytes: u64,
    pub used_vram_bytes: u64,
    pub free_vram_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerStorageSummary {
    pub runtime_root_total_bytes: u64,
    pub runtime_root_available_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerTelemetrySummary {
    pub active_tasks: u32,
    pub queued_tasks: u32,
    pub active_downloads: u32,
    pub total_slots: u32,
    pub used_slots: u32,
    pub available_slots: u32,
    pub available_capabilities: Vec<WorkerCapability>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledComponentSummary {
    pub component_id: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    pub active: bool,
}

/// Merged per-worker list row returned by `GET /api/v1/workers` (zero N+1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerSummaryView {
    pub id: String,
    pub deployment_mode: DeploymentMode,
    pub name: String,
    pub notes: String,
    pub tags: Vec<String>,
    pub admin_state: WorkerAdminState,
    pub connection_state: WorkerRuntimeConnectionState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_software_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_summary: Option<WorkerGpuSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_summary: Option<WorkerStorageSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub telemetry_summary: Option<WorkerTelemetrySummary>,
    pub installed_components: Vec<InstalledComponentSummary>,
    pub installed_model_count: usize,
    pub route_count: usize,
    pub active_task_count: usize,
    pub active_download_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connected_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Redacted credential metadata (NEVER carries secret hash or plaintext credential).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerCredentialView {
    pub key_id: String,
    pub status: WorkerCredentialStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    pub created_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<i64>,
}

impl From<WorkerCredentialRecord> for WorkerCredentialView {
    fn from(value: WorkerCredentialRecord) -> Self {
        Self {
            key_id: value.key_id,
            status: value.status,
            expires_at: value.expires_at,
            created_at: value.created_at,
            last_used_at: value.last_used_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerEntitlementSummary {
    pub generation: u64,
    pub has_official_grant: bool,
    pub node_policy: NodePolicy,
    pub effective_capabilities: Vec<WorkerCapability>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerDownloadJobSummary {
    pub id: String,
    pub engine_id: String,
    pub worker_model_id: String,
    pub status: WorkerDownloadJobStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<WorkerDownloadJobStage>,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_mirror: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Full worker detail returned by `GET /api/v1/workers/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerDetailView {
    pub id: String,
    pub deployment_mode: DeploymentMode,
    pub name: String,
    pub notes: String,
    pub tags: Vec<String>,
    pub admin_state: WorkerAdminState,
    pub connection_state: WorkerRuntimeConnectionState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_software_version: Option<String>,
    pub node_policy: NodePolicy,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hardware_snapshot: Option<HardwareSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_snapshot: Option<RuntimeSnapshot>,
    pub capability_slots: Vec<CapabilitySlot>,
    pub available_capabilities: Vec<WorkerCapability>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<TelemetrySnapshot>,
    pub entitlement_summary: WorkerEntitlementSummary,
    pub installed_model_count: usize,
    pub route_count: usize,
    pub active_task_ids: Vec<String>,
    pub active_component_job_ids: Vec<String>,
    pub active_downloads: Vec<WorkerDownloadJobSummary>,
    pub credentials: Vec<WorkerCredentialView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connected_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disconnected_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grace_expires_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CreateWorkerRequest {
    pub name: String,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    #[serde(default)]
    pub node_policy: Option<NodePolicy>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UpdateWorkerRequest {
    #[serde(default)]
    pub clear_proxy_override: bool,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    #[serde(default)]
    pub node_policy: Option<NodePolicy>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct DrainWorkerRequest {
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct IssueEnrollmentTokenRequest {
    #[serde(default)]
    pub revoke_existing: bool,
}

/// One-time response carrying plaintext `swe_<token>` ONLY on creation/issuance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssuedEnrollmentTokenView {
    pub id: String,
    pub token: String,
    pub expires_at: i64,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateWorkerResponse {
    pub worker: WorkerDetailView,
    pub enrollment_token: IssuedEnrollmentTokenView,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota_warning: Option<WorkerQuotaWarning>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerEnrollmentTokenStatus {
    Active,
    Consumed,
    Revoked,
    Expired,
}

/// Redacted enrollment token metadata (NEVER carries plaintext token).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerEnrollmentTokenView {
    pub id: String,
    pub worker_id: String,
    pub status: WorkerEnrollmentTokenStatus,
    pub created_at: i64,
    pub expires_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consumed_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<i64>,
}

impl WorkerEnrollmentTokenView {
    fn from_record(record: WorkerEnrollmentTokenRecord, now_ms: i64) -> Self {
        let status = if record.consumed_at.is_some() {
            WorkerEnrollmentTokenStatus::Consumed
        } else if record.revoked_at.is_some() {
            WorkerEnrollmentTokenStatus::Revoked
        } else if record.expires_at <= now_ms {
            WorkerEnrollmentTokenStatus::Expired
        } else {
            WorkerEnrollmentTokenStatus::Active
        };
        Self {
            id: record.token_hash,
            worker_id: record.worker_id,
            status,
            created_at: record.created_at,
            expires_at: record.expires_at,
            consumed_at: record.consumed_at,
            revoked_at: record.revoked_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RotateWorkerCredentialResponse {
    pub credential: WorkerCredentialView,
}

#[derive(Debug, Clone)]
pub struct PutHubCredentialRequest {
    pub hub: HubKind,
    // None 保留；Some(None) 清空；Some(Some(token)) 替换。
    pub token: Option<Option<stravia_worker_contract::RedactedSecret>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerModelVramState {
    Loaded,
    Idle,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerModelLicenseBadge {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub license_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub license_class: Option<ModelLicenseClass>,
    pub gated: bool,
}

/// Read-only installed model inventory entry returned by `GET /api/v1/workers/{id}/models`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerModelInventoryItem {
    pub worker_id: String,
    pub engine_id: String,
    pub model_id: String,
    pub install_state: ModelInstallState,
    pub vram_state: WorkerModelVramState,
    pub disk_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared_blob_bytes: Option<u64>,
    pub capabilities: ModelCapabilityMetadata,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<ModelSourceMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub license_badge: Option<WorkerModelLicenseBadge>,
    pub selection_policy: WorkerModelSelectionPolicy,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub defaults_json: serde_json::Value,
    pub route_count: usize,
    pub last_reported_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerTaskKind {
    InferenceTask,
    ComponentJob,
    ModelDownload,
    TargetAttempt,
}

/// Unified task/job/attempt item returned by `GET /api/v1/workers/{id}/tasks`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerTaskItem {
    pub id: String,
    pub kind: WorkerTaskKind,
    pub status: String,
    pub active: bool,
    pub timestamp_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route_purpose: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interaction_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub downloaded_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_characters: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_duration_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerTasksPage {
    pub total: usize,
    pub items: Vec<WorkerTaskItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    pub has_more: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TaskPageCursor {
    active: bool,
    timestamp_ms: i64,
    id: String,
}

fn encode_task_cursor(item: &WorkerTaskItem) -> String {
    let cursor = TaskPageCursor {
        active: item.active,
        timestamp_ms: item.timestamp_ms,
        id: item.id.clone(),
    };
    let bytes = serde_json::to_vec(&cursor).expect("TaskPageCursor serializes");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn decode_task_cursor(raw: &str) -> anyhow::Result<TaskPageCursor> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw.trim())
        .map_err(|_| WorkerAdminError::InvalidInput("invalid tasks cursor".to_owned()))?;
    serde_json::from_slice(&bytes)
        .map_err(|_| WorkerAdminError::InvalidInput("invalid tasks cursor".to_owned()).into())
}

fn summarize_gpu(
    hardware: Option<&HardwareSnapshot>,
    telemetry: Option<&TelemetrySnapshot>,
) -> Option<WorkerGpuSummary> {
    let gpus = hardware.map(|h| h.gpu_devices.as_slice())?;
    let primary = gpus.first()?;
    let total_vram_bytes: u64 = gpus.iter().map(|g| g.total_vram_bytes).sum();
    let (used_vram_bytes, free_vram_bytes) = if let Some(t) = telemetry
        && !t.gpu_devices.is_empty()
    {
        let used = t.gpu_devices.iter().map(|g| g.used_vram_bytes).sum();
        let free = t.gpu_devices.iter().map(|g| g.free_vram_bytes).sum();
        (used, free)
    } else {
        let free: u64 = gpus.iter().map(|g| g.free_vram_bytes).sum();
        let used = total_vram_bytes.saturating_sub(free);
        (used, free)
    };
    Some(WorkerGpuSummary {
        primary_name: primary.name.clone(),
        backend: primary.backend.clone(),
        gpu_count: gpus.len(),
        total_vram_bytes,
        used_vram_bytes,
        free_vram_bytes,
    })
}

fn summarize_storage(
    hardware: Option<&HardwareSnapshot>,
    telemetry: Option<&TelemetrySnapshot>,
) -> Option<WorkerStorageSummary> {
    let storage = hardware.map(|h| &h.storage)?;
    let available = telemetry
        .and_then(|t| t.runtime_root_available_bytes)
        .unwrap_or(storage.runtime_root_available_bytes);
    Some(WorkerStorageSummary {
        runtime_root_total_bytes: storage.runtime_root_total_bytes,
        runtime_root_available_bytes: available,
    })
}

fn summarize_telemetry(runtime: Option<&WorkerRuntimeSnapshot>) -> Option<WorkerTelemetrySummary> {
    let runtime = runtime?;
    if !runtime.connection_state.is_online()
        && runtime.telemetry.is_none()
        && runtime.capability_slots.is_empty()
    {
        return None;
    }
    let total_slots: u32 = runtime.capability_slots.iter().map(|s| s.total_slots).sum();
    let used_slots: u32 = runtime.capability_slots.iter().map(|s| s.used_slots).sum();
    let available_slots: u32 = runtime
        .capability_slots
        .iter()
        .map(|s| s.available_slots)
        .sum();
    let (active_tasks, queued_tasks, active_downloads) = if let Some(t) = &runtime.telemetry {
        (t.active_tasks, t.queued_tasks, t.active_downloads)
    } else {
        (
            u32::try_from(runtime.active_task_ids.len()).unwrap_or(u32::MAX),
            0,
            0,
        )
    };
    Some(WorkerTelemetrySummary {
        active_tasks,
        queued_tasks,
        active_downloads,
        total_slots,
        used_slots,
        available_slots,
        available_capabilities: runtime.available_capabilities.clone(),
    })
}

fn summarize_components(runtime: Option<&RuntimeSnapshot>) -> Vec<InstalledComponentSummary> {
    let Some(rt) = runtime else {
        return Vec::new();
    };
    rt.installed_components
        .iter()
        .map(|c| InstalledComponentSummary {
            component_id: c.component_id.as_str().to_owned(),
            version: c.version.clone(),
            variant: c.variant.clone(),
            active: c.active,
        })
        .collect()
}

pub(super) fn map_dispatch_error(err: WorkerDispatchError) -> anyhow::Error {
    match err {
        WorkerDispatchError::NotificationAfterCommit => {
            anyhow::Error::new(err).context(crate::OperationCommitted)
        }
        WorkerDispatchError::WorkerNotFound { worker_id } => WorkerAdminError::NotFound {
            code: "worker_not_found",
            message: format!("worker `{worker_id}` not found"),
        }
        .into(),
        WorkerDispatchError::WorkerOffline { worker_id } => WorkerAdminError::Conflict {
            code: "worker_offline",
            message: format!("worker `{worker_id}` is offline"),
        }
        .into(),
        WorkerDispatchError::WorkerInReconnectGrace { worker_id } => WorkerAdminError::Conflict {
            code: "worker_in_reconnect_grace",
            message: format!("worker `{worker_id}` is currently reconnecting"),
        }
        .into(),
        WorkerDispatchError::WorkerNotActive {
            worker_id,
            admin_state,
        } => WorkerAdminError::Conflict {
            code: "worker_not_active",
            message: format!("worker `{worker_id}` is not active (state={admin_state:?})"),
        }
        .into(),
        WorkerDispatchError::InvalidInput(msg) => WorkerAdminError::InvalidInput(msg).into(),
        other => anyhow::anyhow!(other),
    }
}

// 管理响应与下发到节点的线协议分离；整个 URL 都可能包含凭据（含查询参数）。
fn public_policy(mut policy: NodePolicy) -> NodePolicy {
    if let Some(stravia_worker_contract::OutboundProxyPolicy::Explicit { url, .. }) =
        &mut policy.proxy_override
    {
        *url = stravia_worker_contract::RedactedSecret::new(
            stravia_worker_contract::REDACTED_PLACEHOLDER,
        );
    }
    policy
}

fn require_deleted_after_disconnect(result: anyhow::Result<bool>) -> anyhow::Result<()> {
    match result {
        Ok(true) => Ok(()),
        Ok(false) => Err(WorkerAdminError::DeleteAfterDisconnect(anyhow::anyhow!(
            "no worker deleted"
        ))
        .into()),
        Err(error) => Err(WorkerAdminError::DeleteAfterDisconnect(error).into()),
    }
}

fn is_download_active(status: WorkerDownloadJobStatus) -> bool {
    matches!(
        status,
        WorkerDownloadJobStatus::Queued
            | WorkerDownloadJobStatus::Running
            | WorkerDownloadJobStatus::Paused
    )
}

impl AdminService {
    pub(super) async fn require_worker(&self, worker_id: &str) -> anyhow::Result<WorkerRecord> {
        self.gw
            .storage
            .workers()
            .get_worker(worker_id)
            .await?
            .ok_or_else(|| {
                WorkerAdminError::NotFound {
                    code: "worker_not_found",
                    message: format!("worker `{worker_id}` not found"),
                }
                .into()
            })
    }

    async fn other_online_workers(
        &self,
        exclude_worker_id: Option<&str>,
    ) -> anyhow::Result<Vec<OnlineWorkerRef>> {
        let runtime_states = self.gw.worker_control_plane().list_runtime_states();
        let active_ids: Vec<String> = runtime_states
            .into_iter()
            .filter(|rt| {
                matches!(
                    rt.connection_state,
                    WorkerRuntimeConnectionState::Online
                        | WorkerRuntimeConnectionState::ReconnectingGrace
                ) && exclude_worker_id != Some(rt.worker_id.as_str())
            })
            .map(|rt| rt.worker_id)
            .collect();

        if active_ids.is_empty() {
            return Ok(Vec::new());
        }

        let workers = self
            .gw
            .storage
            .workers()
            .list_workers(WorkerListFilter::default())
            .await?;
        let name_by_id: HashMap<&str, &str> = workers
            .iter()
            .map(|w| (w.id.as_str(), w.name.as_str()))
            .collect();

        let mut refs: Vec<OnlineWorkerRef> = active_ids
            .into_iter()
            .map(|id| OnlineWorkerRef {
                name: name_by_id
                    .get(id.as_str())
                    .copied()
                    .unwrap_or(&id)
                    .to_owned(),
                id,
            })
            .collect();
        refs.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(refs)
    }

    async fn build_worker_detail(&self, worker: WorkerRecord) -> anyhow::Result<WorkerDetailView> {
        let registry = self.gw.worker_control_plane();
        let runtime = registry.worker_runtime_state(&worker.id);
        let models = self
            .gw
            .storage
            .workers()
            .list_worker_models(Some(&worker.id), None)
            .await?;
        let installed_model_count = models
            .iter()
            .filter(|m| m.install_state == ModelInstallState::Ready)
            .count();

        let routes = self.gw.storage.routes().list().await?;
        let route_count = routes
            .iter()
            .filter(|route| {
                route
                    .targets
                    .iter()
                    .any(|t| t.worker_id().map(|id| id.as_str()) == Some(worker.id.as_str()))
            })
            .count();

        let active_downloads: Vec<WorkerDownloadJobSummary> = self
            .gw
            .storage
            .workers()
            .list_download_jobs(
                Some(&worker.id),
                Some(&[
                    WorkerDownloadJobStatus::Queued,
                    WorkerDownloadJobStatus::Running,
                    WorkerDownloadJobStatus::Paused,
                ]),
            )
            .await?
            .into_iter()
            .map(|job| WorkerDownloadJobSummary {
                id: job.id,
                engine_id: job.engine_id,
                worker_model_id: job.worker_model_id,
                status: job.status,
                stage: job.stage,
                downloaded_bytes: job.downloaded_bytes,
                total_bytes: job.total_bytes,
                selected_mirror: job.selected_mirror,
                created_at: job.created_at,
                updated_at: job.updated_at,
            })
            .collect();

        let credentials: Vec<WorkerCredentialView> = self
            .gw
            .storage
            .workers()
            .list_worker_credentials(&worker.id)
            .await?
            .into_iter()
            .map(WorkerCredentialView::from)
            .collect();

        let connection_state = runtime
            .as_ref()
            .map(|r| r.connection_state)
            .unwrap_or(WorkerRuntimeConnectionState::Offline);
        let hardware_snapshot = runtime
            .as_ref()
            .and_then(|r| r.hardware_snapshot.clone())
            .or_else(|| worker.hardware_snapshot.clone());
        let runtime_snapshot = runtime
            .as_ref()
            .and_then(|r| r.runtime_snapshot.clone())
            .or_else(|| worker.runtime_snapshot.clone());
        let worker_software_version = runtime
            .as_ref()
            .and_then(|r| r.worker_software_version.clone())
            .or_else(|| {
                runtime_snapshot
                    .as_ref()
                    .map(|rs| rs.worker_software_version.clone())
            });
        let entitlement_summary =
            if let Some(ent) = runtime.as_ref().and_then(|r| r.entitlement.as_ref()) {
                WorkerEntitlementSummary {
                    generation: ent.generation,
                    has_official_grant: ent.official_grant.is_some(),
                    node_policy: public_policy(ent.node_policy.clone()),
                    effective_capabilities: runtime
                        .as_ref()
                        .map(|r| r.available_capabilities.clone())
                        .unwrap_or_default(),
                }
            } else {
                WorkerEntitlementSummary {
                    generation: 0,
                    has_official_grant: false,
                    node_policy: public_policy(worker.node_policy.clone()),
                    effective_capabilities: runtime
                        .as_ref()
                        .map(|r| r.available_capabilities.clone())
                        .unwrap_or_default(),
                }
            };

        let last_seen_at = runtime
            .as_ref()
            .and_then(|r| r.last_seen_at_ms)
            .or(worker.last_seen_at);

        Ok(WorkerDetailView {
            id: worker.id,
            deployment_mode: worker.deployment_mode,
            name: worker.name,
            notes: worker.notes,
            tags: worker.tags,
            admin_state: worker.admin_state,
            connection_state,
            runtime_id: runtime
                .as_ref()
                .and_then(|r| r.runtime_id.as_ref().map(|id| id.as_str().to_owned())),
            worker_software_version,
            node_policy: public_policy(worker.node_policy),
            hardware_snapshot,
            runtime_snapshot,
            capability_slots: runtime
                .as_ref()
                .map(|r| r.capability_slots.clone())
                .unwrap_or_default(),
            available_capabilities: runtime
                .as_ref()
                .map(|r| r.available_capabilities.clone())
                .unwrap_or_default(),
            telemetry: runtime.as_ref().and_then(|r| r.telemetry.clone()),
            entitlement_summary,
            installed_model_count,
            route_count,
            active_task_ids: runtime
                .as_ref()
                .map(|r| {
                    r.active_task_ids
                        .iter()
                        .map(|id| id.as_str().to_owned())
                        .collect()
                })
                .unwrap_or_default(),
            active_component_job_ids: runtime
                .as_ref()
                .map(|r| {
                    r.active_component_job_ids
                        .iter()
                        .map(|id| id.as_str().to_owned())
                        .collect()
                })
                .unwrap_or_default(),
            active_downloads,
            credentials,
            connected_at: runtime.as_ref().and_then(|r| r.connected_at_ms),
            disconnected_at: runtime.as_ref().and_then(|r| r.disconnected_at_ms),
            grace_expires_at: runtime.as_ref().and_then(|r| r.grace_expires_at_ms),
            last_seen_at,
            created_at: worker.created_at,
            updated_at: worker.updated_at,
        })
    }

    /// Query time-series hardware & capacity load history for a worker.
    ///
    /// - `window`: `"1h"` (default), `"6h"`, `"24h"`, `"7d"`.
    /// - Combines persisted 1-minute DB buckets with the in-memory 15s near-realtime ring buffer
    ///   (for `1h`) or un-flushed active-minute accumulator (for `6h`/`24h`/`7d`) without double counting.
    pub async fn get_worker_telemetry_history(
        &self,
        worker_id: &str,
        window: Option<&str>,
    ) -> anyhow::Result<WorkerTelemetryHistoryView> {
        let parsed = match window {
            None => WorkerTelemetryHistoryWindow::OneHour,
            Some(raw) => {
                WorkerTelemetryHistoryWindow::parse(raw).map_err(WorkerAdminError::InvalidInput)?
            }
        };
        let now_ms = chrono::Utc::now().timestamp_millis();
        self.get_worker_telemetry_history_at(worker_id, parsed, now_ms)
            .await
    }

    pub async fn get_worker_telemetry_history_at(
        &self,
        worker_id: &str,
        window: WorkerTelemetryHistoryWindow,
        now_ms: i64,
    ) -> anyhow::Result<WorkerTelemetryHistoryView> {
        let worker = self.require_worker(worker_id).await?;
        let registry = self.gw.worker_control_plane();
        let runtime = registry.worker_runtime_state(&worker.id);
        let hardware = runtime
            .as_ref()
            .and_then(|r| r.hardware_snapshot.as_ref())
            .or(worker.hardware_snapshot.as_ref());

        let start_ms = now_ms.saturating_sub(window.span_ms());
        let db_start_ms = floor_bucket_start_ms(start_ms, TELEMETRY_BUCKET_MS);
        let db_end_ms = floor_bucket_start_ms(now_ms, TELEMETRY_BUCKET_MS);

        let db_buckets = self
            .gw
            .storage
            .workers()
            .list_worker_telemetry_buckets(&worker.id, db_start_ms, db_end_ms)
            .await?;
        let memory = registry.worker_telemetry_memory_state(&worker.id);
        let mut points =
            build_telemetry_history_points(window, start_ms, now_ms, &db_buckets, &memory);

        let mut gpu_devices: Vec<WorkerTelemetryGpuDeviceInfo> = hardware
            .map(|h| {
                h.gpu_devices
                    .iter()
                    .map(|g| WorkerTelemetryGpuDeviceInfo {
                        device_id: g.device_id.as_str().to_owned(),
                        name: g.name.clone(),
                        backend: g.backend.as_str().to_owned(),
                        vram_total_bytes: g.total_vram_bytes,
                    })
                    .collect()
            })
            .unwrap_or_default();

        // 若历史点中出现硬件快照里未包含的 device_id（例如节点离线或更换显卡），补齐最小元数据。
        for point in &points {
            for dev in &point.gpu_devices {
                if !gpu_devices.iter().any(|g| g.device_id == dev.device_id) {
                    gpu_devices.push(WorkerTelemetryGpuDeviceInfo {
                        device_id: dev.device_id.clone(),
                        name: dev.device_id.clone(),
                        backend: String::new(),
                        vram_total_bytes: dev.vram_total_bytes.unwrap_or(0),
                    });
                }
            }
        }

        let gpu_count = gpu_devices.len();
        if gpu_count <= 1 {
            // 单卡或无卡节点省略每个点内的冗余 gpu_devices 数组，保持接口轻量。
            for point in &mut points {
                point.gpu_devices.clear();
            }
        }
        let primary_gpu_name = hardware
            .and_then(|h| h.gpu_devices.first())
            .map(|g| g.name.clone());
        let vram_total_bytes = hardware
            .filter(|h| !h.gpu_devices.is_empty())
            .map(|h| {
                h.gpu_devices
                    .iter()
                    .map(|g| g.total_vram_bytes)
                    .fold(0u64, u64::saturating_add)
            })
            .or_else(|| points.iter().rev().find_map(|p| p.vram_total_bytes));
        let has_gpu = gpu_count > 0 || vram_total_bytes.is_some_and(|v| v > 0);
        let ram_total_bytes = hardware
            .map(|h| h.total_memory_bytes)
            .filter(|v| *v > 0)
            .or_else(|| points.iter().rev().find_map(|p| p.ram_total_bytes));
        let disk_total_bytes = hardware
            .map(|h| h.storage.runtime_root_total_bytes)
            .filter(|v| *v > 0)
            .or_else(|| points.iter().rev().find_map(|p| p.disk_total_bytes));
        let has_cpu_utilization = points
            .iter()
            .any(|p| p.cpu_utilization_percent_avg.is_some());

        Ok(WorkerTelemetryHistoryView {
            worker_id: worker.id,
            window,
            start_ms,
            end_ms: now_ms,
            step_ms: window.step_ms(),
            retention_days: TELEMETRY_RETENTION_DAYS,
            has_gpu,
            gpu_count,
            has_cpu_utilization,
            primary_gpu_name,
            gpu_devices,
            vram_total_bytes,
            ram_total_bytes,
            disk_total_bytes,
            points,
        })
    }

    /// Single merged list view for all workers (zero N+1 for frontend).
    pub async fn list_workers(&self) -> anyhow::Result<Vec<WorkerSummaryView>> {
        let workers = self
            .gw
            .storage
            .workers()
            .list_workers(WorkerListFilter::default())
            .await?;
        let runtime_states = self.gw.worker_control_plane().list_runtime_states();
        let runtime_by_id: HashMap<String, WorkerRuntimeSnapshot> = runtime_states
            .into_iter()
            .map(|rt| (rt.worker_id.clone(), rt))
            .collect();

        let all_models = self
            .gw
            .storage
            .workers()
            .list_worker_models(None, None)
            .await?;
        let mut ready_model_counts: HashMap<&str, usize> = HashMap::new();
        for model in &all_models {
            if model.install_state == ModelInstallState::Ready {
                *ready_model_counts
                    .entry(model.worker_id.as_str())
                    .or_default() += 1;
            }
        }

        let all_routes = self.gw.storage.routes().list().await?;
        let mut route_counts: HashMap<&str, usize> = HashMap::new();
        for route in &all_routes {
            let mut seen_workers = HashSet::new();
            for target in &route.targets {
                if let Some(wid) = target.worker_id()
                    && seen_workers.insert(wid.as_str())
                {
                    *route_counts.entry(wid.as_str()).or_default() += 1;
                }
            }
        }

        let active_download_jobs = self
            .gw
            .storage
            .workers()
            .list_download_jobs(
                None,
                Some(&[
                    WorkerDownloadJobStatus::Queued,
                    WorkerDownloadJobStatus::Running,
                    WorkerDownloadJobStatus::Paused,
                ]),
            )
            .await?;
        let mut active_download_counts: HashMap<&str, usize> = HashMap::new();
        for job in &active_download_jobs {
            *active_download_counts
                .entry(job.worker_id.as_str())
                .or_default() += 1;
        }

        let summaries = workers
            .into_iter()
            .map(|worker| {
                let rt = runtime_by_id.get(&worker.id);
                let hw = rt
                    .and_then(|r| r.hardware_snapshot.as_ref())
                    .or(worker.hardware_snapshot.as_ref());
                let rt_snap = rt
                    .and_then(|r| r.runtime_snapshot.as_ref())
                    .or(worker.runtime_snapshot.as_ref());
                let telemetry = rt.and_then(|r| r.telemetry.as_ref());
                let connection_state = rt
                    .map(|r| r.connection_state)
                    .unwrap_or(WorkerRuntimeConnectionState::Offline);
                let active_task_count = rt
                    .map(|r| {
                        r.active_task_ids
                            .len()
                            .max(r.telemetry.as_ref().map_or(0, |t| t.active_tasks as usize))
                    })
                    .unwrap_or(0);
                let active_download_count = active_download_counts
                    .get(worker.id.as_str())
                    .copied()
                    .unwrap_or(0)
                    .max(telemetry.map_or(0, |t| t.active_downloads as usize));

                WorkerSummaryView {
                    id: worker.id.clone(),
                    deployment_mode: worker.deployment_mode,
                    name: worker.name,
                    notes: worker.notes,
                    tags: worker.tags,
                    admin_state: worker.admin_state,
                    connection_state,
                    runtime_id: rt
                        .and_then(|r| r.runtime_id.as_ref().map(|id| id.as_str().to_owned())),
                    worker_software_version: rt
                        .and_then(|r| r.worker_software_version.clone())
                        .or_else(|| rt_snap.map(|s| s.worker_software_version.clone())),
                    os: hw.map(|h| h.os.clone()),
                    arch: hw.map(|h| h.arch.clone()),
                    hostname: hw.and_then(|h| h.hostname.clone()),
                    gpu_summary: summarize_gpu(hw, telemetry),
                    storage_summary: summarize_storage(hw, telemetry),
                    telemetry_summary: summarize_telemetry(rt),
                    installed_components: summarize_components(rt_snap),
                    installed_model_count: ready_model_counts
                        .get(worker.id.as_str())
                        .copied()
                        .unwrap_or(0),
                    route_count: route_counts.get(worker.id.as_str()).copied().unwrap_or(0),
                    active_task_count,
                    active_download_count,
                    last_seen_at: rt.and_then(|r| r.last_seen_at_ms).or(worker.last_seen_at),
                    connected_at: rt.and_then(|r| r.connected_at_ms),
                    created_at: worker.created_at,
                    updated_at: worker.updated_at,
                }
            })
            .collect();

        Ok(summaries)
    }

    /// Pre-register a remote worker (`admin_state = 'pending'`) and automatically issue
    /// its first 15m one-time `swe_<token>` enrollment token.
    pub async fn create_worker(
        &self,
        req: CreateWorkerRequest,
    ) -> anyhow::Result<CreateWorkerResponse> {
        let name = req.name.trim();
        if name.is_empty() {
            return Err(
                WorkerAdminError::InvalidInput("worker name must not be empty".to_owned()).into(),
            );
        }

        let worker = self
            .gw
            .storage
            .workers()
            .create_worker(CreateWorker {
                deployment_mode: DeploymentMode::Remote,
                name: name.to_owned(),
                notes: req.notes.unwrap_or_default(),
                tags: req.tags.unwrap_or_default(),
                admin_state: WorkerAdminState::Pending,
                node_policy: req.node_policy.unwrap_or_default(),
                cost_config_json: None,
            })
            .await?;

        let now_ms = chrono::Utc::now().timestamp_millis();
        let issued = self
            .gw
            .storage
            .workers()
            .issue_enrollment_token(&worker.id, ENROLLMENT_TOKEN_TTL_MS, now_ms)
            .await
            .context(crate::OperationCommitted)?;

        self.gw
            .worker_control_plane()
            .notify_worker_state_updated(&worker);

        let quota_warning = if let Some(max_online) =
            self.gw.worker_admission_policy().max_online_workers()
        {
            let other_online = self
                .other_online_workers(Some(&worker.id))
                .await
                .context(crate::OperationCommitted)?;
            if other_online.len() >= max_online {
                other_online.into_iter().next().map(|active_online_worker| {
                    WorkerQuotaWarning {
                        code: "worker_quota_exceeded".to_owned(),
                        message: format!(
                            "Current edition allows at most {max_online} online worker; `{}` is currently online.",
                            active_online_worker.name
                        ),
                        max_online_workers: max_online,
                        active_online_worker,
                    }
                })
            } else {
                None
            }
        } else {
            None
        };

        let detail = self
            .build_worker_detail(worker)
            .await
            .context(crate::OperationCommitted)?;
        Ok(CreateWorkerResponse {
            worker: detail,
            enrollment_token: IssuedEnrollmentTokenView {
                id: issued.record.token_hash,
                token: issued.token.expose_secret().to_owned(),
                expires_at: issued.record.expires_at,
                created_at: issued.record.created_at,
            },
            quota_warning,
        })
    }

    pub async fn get_worker(&self, worker_id: &str) -> anyhow::Result<WorkerDetailView> {
        let worker = self.require_worker(worker_id).await?;
        self.build_worker_detail(worker).await
    }

    pub async fn update_worker(
        &self,
        worker_id: &str,
        req: UpdateWorkerRequest,
    ) -> anyhow::Result<WorkerDetailView> {
        let proxy = req
            .node_policy
            .as_ref()
            .and_then(|p| p.proxy_override.as_ref());
        if req.clear_proxy_override && proxy.is_some() {
            return Err(WorkerAdminError::InvalidInput(
                "Cannot clear and replace a proxy together".into(),
            )
            .into());
        }
        if let Some(stravia_worker_contract::OutboundProxyPolicy::Explicit { url, .. }) = proxy
            && url.expose_secret() == stravia_worker_contract::REDACTED_PLACEHOLDER
        {
            return Err(WorkerAdminError::InvalidInput(
                "Omit the proxy override to keep it".into(),
            )
            .into());
        }
        if let Some(name) = &req.name
            && name.trim().is_empty()
        {
            return Err(
                WorkerAdminError::InvalidInput("worker name must not be empty".to_owned()).into(),
            );
        }
        let policy_changed = req.node_policy.is_some() || req.clear_proxy_override;
        let updated = self
            .gw
            .storage
            .workers()
            .update_worker(
                worker_id,
                UpdateWorker {
                    name: req.name.map(|n| n.trim().to_owned()),
                    notes: req.notes,
                    tags: req.tags,
                    admin_state: None,
                    node_policy: req.node_policy,
                    clear_proxy_override: req.clear_proxy_override,
                    cost_config_json: None,
                },
            )
            .await?
            .ok_or_else(|| WorkerAdminError::NotFound {
                code: "worker_not_found",
                message: format!("worker `{worker_id}` not found"),
            })?;

        let registry = self.gw.worker_control_plane();
        registry.notify_worker_state_updated(&updated);
        if policy_changed {
            match registry.push_entitlement_update(worker_id).await {
                Ok(_)
                | Err(WorkerDispatchError::WorkerOffline { .. })
                | Err(WorkerDispatchError::WorkerInReconnectGrace { .. }) => {}
                Err(err) => return Err(err).context(crate::OperationCommitted),
            }
        }
        self.build_worker_detail(updated)
            .await
            .context(crate::OperationCommitted)
    }

    /// Protected worker delete: aggregates `model_backends` references (enabled or disabled)
    /// AND `Gateway::worker_delete_guard()` blockers before disconnecting or deleting.
    pub async fn delete_worker(&self, worker_id: &str) -> anyhow::Result<()> {
        let worker = self.require_worker(worker_id).await?;
        let guard = self.gw.worker_delete_guard();

        // Pre-check blockers before disconnecting an online worker so a 409 never disrupts live traffic.
        let mut blockers = self
            .gw
            .storage
            .workers()
            .find_worker_delete_blockers(worker_id)
            .await?;
        blockers.extend(guard.check_delete(worker_id).await?);
        if !blockers.is_empty() {
            return Err(ResourceInUseError::new(
                "Cannot delete worker while still referenced by routes or extensions.",
                blockers,
            )
            .into());
        }

        let registry = self.gw.worker_control_plane();
        registry
            .disconnect_worker(
                worker_id,
                Some("worker deleted by administrator".to_owned()),
            )
            .await
            .map_err(WorkerAdminError::DeleteDisconnectFailed)?;

        let deleted = self
            .gw
            .storage
            .workers()
            .delete_worker(worker_id, guard.as_ref())
            .await;
        require_deleted_after_disconnect(deleted)?;

        registry.notify_worker_state_updated(&worker);
        Ok(())
    }

    pub async fn drain_worker(
        &self,
        worker_id: &str,
        reason: Option<String>,
    ) -> anyhow::Result<WorkerDetailView> {
        let _ = self.require_worker(worker_id).await?;
        self.gw
            .worker_control_plane()
            .send_drain_notice(worker_id, true, reason)
            .await
            .map_err(map_dispatch_error)?;
        let updated = self
            .require_worker(worker_id)
            .await
            .context(crate::OperationCommitted)?;
        self.build_worker_detail(updated)
            .await
            .context(crate::OperationCommitted)
    }

    pub async fn activate_worker(&self, worker_id: &str) -> anyhow::Result<WorkerDetailView> {
        let worker = self.require_worker(worker_id).await?;
        if worker.admin_state == WorkerAdminState::Revoked {
            return Err(WorkerAdminError::Conflict {
                code: "worker_revoked",
                message: format!("worker `{worker_id}` has been irreversibly revoked"),
            }
            .into());
        }

        // CE single-online-worker conflict check before activating.
        if let Some(max_online) = self.gw.worker_admission_policy().max_online_workers() {
            let other_online = self.other_online_workers(Some(worker_id)).await?;
            if other_online.len() >= max_online
                && let Some(current_online_worker) = other_online.into_iter().next()
            {
                return Err(WorkerAdminError::QuotaExceeded {
                    message: format!(
                        "Cannot activate worker `{}` while `{}` is online (max online workers: {max_online}).",
                        worker.name, current_online_worker.name
                    ),
                    current_online_worker,
                    max_online_workers: max_online,
                }
                .into());
            }
        }

        let registry = self.gw.worker_control_plane();
        if worker.admin_state == WorkerAdminState::Draining {
            registry
                .send_drain_notice(worker_id, false, None)
                .await
                .map_err(map_dispatch_error)?;
        } else if worker.admin_state != WorkerAdminState::Active {
            let updated = self
                .gw
                .storage
                .workers()
                .update_worker(
                    worker_id,
                    UpdateWorker {
                        admin_state: Some(WorkerAdminState::Active),
                        ..Default::default()
                    },
                )
                .await?
                .ok_or_else(|| WorkerAdminError::NotFound {
                    code: "worker_not_found",
                    message: format!("worker `{worker_id}` not found"),
                })?;
            registry.notify_worker_state_updated(&updated);
        }

        let updated = self
            .require_worker(worker_id)
            .await
            .context(crate::OperationCommitted)?;
        self.build_worker_detail(updated)
            .await
            .context(crate::OperationCommitted)
    }

    // 只向权限投影提供候选 ID，不为发现命令读取凭据、模型、任务或遥测。
    pub async fn worker_ids(
        &self,
        deployment_mode: Option<DeploymentMode>,
    ) -> anyhow::Result<Vec<String>> {
        Ok(self
            .gw
            .storage
            .workers()
            .list_workers(WorkerListFilter {
                deployment_mode,
                ..Default::default()
            })
            .await?
            .into_iter()
            .map(|worker| worker.id)
            .collect())
    }

    pub async fn worker_enrollment_targets(&self) -> anyhow::Result<Vec<(String, String)>> {
        self.gw.storage.workers().enrollment_targets().await
    }

    pub async fn switch_remote_worker(
        &self,
        current_id: &str,
        target_id: &str,
    ) -> anyhow::Result<()> {
        let registry = self.gw.worker_control_plane();
        // 与 Hello 的持久化复核、配额检查和发布互斥，避免旧代次在事务提交后重新上线。
        registry
            .with_admission_lock(|| async {
                let states = registry.list_runtime_states();
                let occupies = |id: &str| {
                    states
                        .iter()
                        .any(|s| s.worker_id == id && s.connection_state.occupies_quota_slot())
                };
                if !occupies(current_id) || occupies(target_id) {
                    return Err(WorkerAdminError::Conflict {
                        code: "worker_switch_stale",
                        message: "Worker connections changed. Reload the workers before switching.".into(),
                    }
                    .into());
                }
                let (current, target) = self.gw.storage.workers()
                    .switch_remote_worker(current_id, target_id).await?
                    .ok_or_else(|| WorkerAdminError::Conflict {
                        code: "worker_switch_not_ready",
                        message: "Select distinct remote workers and an enrolled, activatable target with a valid credential. Manage local workers in Desktop.".into(),
                    })?;
                registry.notify_worker_state_updated(&current);
                registry.notify_worker_state_updated(&target);
                registry
                    .disconnect_worker(current_id, Some("worker switched by administrator".into()))
                    .await
                    .context(crate::OperationCommitted)
            })
            .await
    }

    pub async fn disable_worker(&self, worker_id: &str) -> anyhow::Result<WorkerDetailView> {
        let worker = self.require_worker(worker_id).await?;
        if worker.admin_state == WorkerAdminState::Revoked {
            return Err(WorkerAdminError::Conflict {
                code: "worker_revoked",
                message: format!("worker `{worker_id}` has been irreversibly revoked"),
            }
            .into());
        }

        let updated = self
            .gw
            .storage
            .workers()
            .update_worker(
                worker_id,
                UpdateWorker {
                    admin_state: Some(WorkerAdminState::Disabled),
                    ..Default::default()
                },
            )
            .await?
            .ok_or_else(|| WorkerAdminError::NotFound {
                code: "worker_not_found",
                message: format!("worker `{worker_id}` not found"),
            })?;

        let registry = self.gw.worker_control_plane();
        registry.notify_worker_state_updated(&updated);
        registry
            .disconnect_worker(
                worker_id,
                Some("worker disabled by administrator".to_owned()),
            )
            .await
            .context(crate::OperationCommitted)?;

        self.build_worker_detail(updated)
            .await
            .context(crate::OperationCommitted)
    }

    pub async fn revoke_worker(&self, worker_id: &str) -> anyhow::Result<WorkerDetailView> {
        let _ = self.require_worker(worker_id).await?;
        let now_ms = chrono::Utc::now().timestamp_millis();

        let updated = self
            .gw
            .storage
            .workers()
            .update_worker(
                worker_id,
                UpdateWorker {
                    admin_state: Some(WorkerAdminState::Revoked),
                    ..Default::default()
                },
            )
            .await?
            .ok_or_else(|| WorkerAdminError::NotFound {
                code: "worker_not_found",
                message: format!("worker `{worker_id}` not found"),
            })?;

        self.gw
            .storage
            .workers()
            .revoke_all_worker_credentials(worker_id)
            .await
            .context(crate::OperationCommitted)?;
        self.gw
            .storage
            .workers()
            .revoke_all_enrollment_tokens(worker_id, now_ms)
            .await
            .context(crate::OperationCommitted)?;

        let registry = self.gw.worker_control_plane();
        registry.notify_worker_state_updated(&updated);
        registry
            .disconnect_worker(
                worker_id,
                Some("worker revoked by administrator".to_owned()),
            )
            .await
            .context(crate::OperationCommitted)?;

        self.build_worker_detail(updated)
            .await
            .context(crate::OperationCommitted)
    }

    pub async fn list_enrollment_tokens(
        &self,
        worker_id: &str,
    ) -> anyhow::Result<Vec<WorkerEnrollmentTokenView>> {
        let _ = self.require_worker(worker_id).await?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let tokens = self
            .gw
            .storage
            .workers()
            .list_enrollment_tokens(worker_id)
            .await?;
        Ok(tokens
            .into_iter()
            .map(|record| WorkerEnrollmentTokenView::from_record(record, now_ms))
            .collect())
    }

    pub async fn issue_enrollment_token(
        &self,
        worker_id: &str,
        req: IssueEnrollmentTokenRequest,
    ) -> anyhow::Result<IssuedEnrollmentTokenView> {
        let worker = self.require_worker(worker_id).await?;
        if worker.admin_state == WorkerAdminState::Revoked {
            return Err(WorkerAdminError::Conflict {
                code: "worker_revoked",
                message: format!("cannot issue enrollment token for revoked worker `{worker_id}`"),
            }
            .into());
        }
        if worker.deployment_mode == DeploymentMode::ManagedSidecar {
            return Err(WorkerAdminError::InvalidInput(
                "managed_sidecar worker does not use remote enrollment tokens".to_owned(),
            )
            .into());
        }

        let now_ms = chrono::Utc::now().timestamp_millis();
        if req.revoke_existing {
            self.gw
                .storage
                .workers()
                .revoke_all_enrollment_tokens(worker_id, now_ms)
                .await?;
        }
        let issued = self
            .gw
            .storage
            .workers()
            .issue_enrollment_token(worker_id, ENROLLMENT_TOKEN_TTL_MS, now_ms)
            .await;
        let issued = if req.revoke_existing {
            issued.context(crate::OperationCommitted)?
        } else {
            issued?
        };
        Ok(IssuedEnrollmentTokenView {
            id: issued.record.token_hash,
            token: issued.token.expose_secret().to_owned(),
            expires_at: issued.record.expires_at,
            created_at: issued.record.created_at,
        })
    }

    pub async fn revoke_enrollment_token(
        &self,
        worker_id: &str,
        token_id: &str,
    ) -> anyhow::Result<()> {
        let _ = self.require_worker(worker_id).await?;
        let tokens = self
            .gw
            .storage
            .workers()
            .list_enrollment_tokens(worker_id)
            .await?;
        let exists_for_worker = tokens.iter().any(|t| t.token_hash == token_id);
        if !exists_for_worker {
            return Err(WorkerAdminError::NotFound {
                code: "enrollment_token_not_found",
                message: "Enrollment token not found for this worker".into(),
            }
            .into());
        }
        let now_ms = chrono::Utc::now().timestamp_millis();
        let _ = self
            .gw
            .storage
            .workers()
            .revoke_enrollment_token(token_id, now_ms)
            .await?;
        Ok(())
    }

    pub async fn rotate_worker_credentials(
        &self,
        worker_id: &str,
    ) -> anyhow::Result<RotateWorkerCredentialResponse> {
        let issued = self
            .gw
            .worker_control_plane()
            .rotate_worker_credential(worker_id, None)
            .await
            .map_err(map_dispatch_error)?;
        Ok(RotateWorkerCredentialResponse {
            credential: WorkerCredentialView::from(issued.record),
        })
    }

    pub async fn get_worker_download_settings(&self) -> anyhow::Result<WorkerDownloadSettings> {
        WorkerDownloadSettings::load(self.gw.storage.settings()).await
    }

    pub async fn update_worker_download_settings(
        &self,
        input: WorkerDownloadSettings,
    ) -> anyhow::Result<WorkerDownloadSettings> {
        WorkerDownloadSettings::save(self.gw.storage.settings(), &input)
            .await
            .map_err(|e| {
                if e.is::<stravia_worker::InvalidWorkerSettings>() {
                    WorkerAdminError::InvalidInput("Invalid worker download settings".into()).into()
                } else {
                    e
                }
            })
    }

    pub async fn get_worker_hub_credentials(&self) -> anyhow::Result<WorkerHubCredentialsSummary> {
        get_hub_credential_summaries(self.gw.storage.settings()).await
    }

    pub async fn put_worker_hub_credential(
        &self,
        req: PutHubCredentialRequest,
    ) -> anyhow::Result<WorkerHubCredentialSummary> {
        let settings = self.gw.storage.settings();
        let hub = req.hub;
        match req.token {
            None => stravia_worker::preserve_hub_credential(settings, hub).await,
            Some(None) => {
                delete_hub_credential(settings, hub).await?;
                Ok(WorkerHubCredentialSummary {
                    hub,
                    configured: false,
                    updated_at: None,
                })
            }
            Some(Some(token)) => set_hub_credential(
                settings,
                hub,
                token.expose_secret(),
                chrono::Utc::now().timestamp_millis(),
            )
            .await
            .map_err(|e| {
                if e.is::<stravia_worker::InvalidWorkerSettings>() {
                    WorkerAdminError::InvalidInput("Invalid hub token".into()).into()
                } else {
                    e
                }
            }),
        }
    }

    pub async fn delete_worker_hub_credential(&self, hub_raw: &str) -> anyhow::Result<()> {
        let hub = match hub_raw.trim().to_ascii_lowercase().as_str() {
            "huggingface" => HubKind::HuggingFace,
            "modelscope" => HubKind::ModelScope,
            other => {
                return Err(WorkerAdminError::InvalidInput(format!(
                    "unsupported hub `{other}`; expected `huggingface` or `modelscope`"
                ))
                .into());
            }
        };
        delete_hub_credential(self.gw.storage.settings(), hub).await?;
        Ok(())
    }

    /// Read-only installed model inventory for a worker, enriched with live VRAM residency
    /// (`loaded` vs `idle`), shared blob bytes, license badge, and referenced Route count.
    pub async fn list_worker_models(
        &self,
        worker_id: &str,
    ) -> anyhow::Result<Vec<WorkerModelInventoryItem>> {
        let _ = self.require_worker(worker_id).await?;
        let models = self
            .gw
            .storage
            .workers()
            .list_worker_models(Some(worker_id), None)
            .await?;
        let runtime = self
            .gw
            .worker_control_plane()
            .worker_runtime_state(worker_id);

        let shared_bytes_by_key: HashMap<(String, String), Option<u64>> = runtime
            .as_ref()
            .map(|rt| {
                rt.models
                    .iter()
                    .map(|m| {
                        (
                            (
                                m.engine_id.as_str().to_owned(),
                                m.model_id.as_str().to_owned(),
                            ),
                            m.shared_blob_bytes,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();

        let routes = self.gw.storage.routes().list().await?;
        let mut route_counts: HashMap<(String, String), usize> = HashMap::new();
        for route in &routes {
            let mut seen_models = HashSet::new();
            for target in &route.targets {
                if let Some((wid, eid, mid)) = target.destination.as_worker()
                    && wid.as_str() == worker_id
                    && seen_models.insert((eid.as_str().to_owned(), mid.as_str().to_owned()))
                {
                    *route_counts
                        .entry((eid.as_str().to_owned(), mid.as_str().to_owned()))
                        .or_default() += 1;
                }
            }
        }

        let items = models
            .into_iter()
            .map(|mut record| {
                // 保留原始诊断和管理操作，但不向绑定选择器宣告不符合契约的用途。
                if record.engine_id == stravia_worker_contract::ENGINE_ID_LLAMA_CPP
                    && record.capabilities.text().is_none()
                {
                    record.capabilities.supported_purposes.clear();
                }
                let is_loaded = runtime.as_ref().is_some_and(|rt| {
                    rt.capability_slots.iter().any(|slot| {
                        let engine_matches = slot
                            .engine_id
                            .as_ref()
                            .is_none_or(|eid| eid.as_str() == record.engine_id);
                        engine_matches
                            && slot
                                .loaded_models
                                .iter()
                                .any(|loaded| loaded.as_str() == record.model_id)
                    })
                });
                let vram_state = if is_loaded {
                    WorkerModelVramState::Loaded
                } else {
                    WorkerModelVramState::Idle
                };
                let shared_blob_bytes = shared_bytes_by_key
                    .get(&(record.engine_id.clone(), record.model_id.clone()))
                    .copied()
                    .flatten();
                let license_badge = record.source.as_ref().map(|src| WorkerModelLicenseBadge {
                    license_id: src.license_id.clone(),
                    license_class: src.license_class,
                    gated: src.gated,
                });
                let route_count = route_counts
                    .get(&(record.engine_id.clone(), record.model_id.clone()))
                    .copied()
                    .unwrap_or(0);

                WorkerModelInventoryItem {
                    worker_id: record.worker_id,
                    engine_id: record.engine_id,
                    model_id: record.model_id,
                    install_state: record.install_state,
                    vram_state,
                    disk_bytes: record.disk_bytes,
                    shared_blob_bytes,
                    capabilities: record.capabilities,
                    source: record.source,
                    license_badge,
                    selection_policy: record.selection_policy,
                    display_name: record.display_name,
                    defaults_json: record.defaults_json,
                    route_count,
                    last_reported_at: record.last_reported_at,
                    updated_at: record.updated_at,
                }
            })
            .collect();

        Ok(items)
    }

    /// Cursor-paginated combined view of in-flight inference/audio tasks, active component
    /// jobs, model download jobs, and recent Worker target attempts from observations.
    pub async fn list_worker_tasks(
        &self,
        worker_id: &str,
        cursor: Option<&str>,
        limit: Option<usize>,
    ) -> anyhow::Result<WorkerTasksPage> {
        let _ = self.require_worker(worker_id).await?;
        let page_limit = limit
            .unwrap_or(DEFAULT_TASKS_PAGE_LIMIT)
            .clamp(1, MAX_TASKS_PAGE_LIMIT);
        let decoded_cursor = cursor
            .filter(|c| !c.trim().is_empty())
            .map(decode_task_cursor)
            .transpose()?;

        let now_ms = chrono::Utc::now().timestamp_millis();
        let mut items = Vec::new();

        if let Some(rt) = self
            .gw
            .worker_control_plane()
            .worker_runtime_state(worker_id)
        {
            let ts = rt.last_seen_at_ms.or(rt.connected_at_ms).unwrap_or(now_ms);
            for task_id in &rt.active_task_ids {
                items.push(WorkerTaskItem {
                    id: task_id.as_str().to_owned(),
                    kind: WorkerTaskKind::InferenceTask,
                    status: "running".to_owned(),
                    active: true,
                    timestamp_ms: ts,
                    engine_id: None,
                    model_id: None,
                    route_purpose: None,
                    interaction_id: None,
                    run_id: None,
                    stage: None,
                    downloaded_bytes: None,
                    total_bytes: None,
                    duration_ms: None,
                    image_count: None,
                    input_characters: None,
                    audio_duration_ms: None,
                    error_code: None,
                    error_message: None,
                });
            }
            for job_id in &rt.active_component_job_ids {
                items.push(WorkerTaskItem {
                    id: job_id.as_str().to_owned(),
                    kind: WorkerTaskKind::ComponentJob,
                    status: "running".to_owned(),
                    active: true,
                    timestamp_ms: ts,
                    engine_id: None,
                    model_id: None,
                    route_purpose: None,
                    interaction_id: None,
                    run_id: None,
                    stage: None,
                    downloaded_bytes: None,
                    total_bytes: None,
                    duration_ms: None,
                    image_count: None,
                    input_characters: None,
                    audio_duration_ms: None,
                    error_code: None,
                    error_message: None,
                });
            }
        }

        let download_jobs = self
            .gw
            .storage
            .workers()
            .list_download_jobs(Some(worker_id), None)
            .await?;
        for job in download_jobs {
            let active = is_download_active(job.status);
            items.push(WorkerTaskItem {
                id: job.id,
                kind: WorkerTaskKind::ModelDownload,
                status: job.status.as_str().to_owned(),
                active,
                timestamp_ms: job.updated_at,
                engine_id: Some(job.engine_id),
                model_id: Some(job.worker_model_id),
                route_purpose: None,
                interaction_id: None,
                run_id: None,
                stage: job.stage.map(|s| s.as_str().to_owned()),
                downloaded_bytes: Some(job.downloaded_bytes),
                total_bytes: Some(job.total_bytes),
                duration_ms: job
                    .finished_at
                    .map(|finished| finished.saturating_sub(job.created_at)),
                image_count: None,
                input_characters: None,
                audio_duration_ms: None,
                error_code: job.error_code,
                error_message: job
                    .error_message
                    .map(|_| "Model download failed.".to_owned()),
            });
        }

        let after = decoded_cursor
            .as_ref()
            .map(|c| (c.active, c.timestamp_ms, c.id.as_str()));
        let (attempt_count, attempts) = self
            .gw
            .observation
            .list_worker_target_attempts(worker_id, after, (page_limit + 1) as i64)
            .await?;
        let total = items.len() + attempt_count;
        for attempt in attempts {
            let active = attempt.status == "running";
            items.push(WorkerTaskItem {
                id: attempt.id,
                kind: WorkerTaskKind::TargetAttempt,
                status: attempt.status,
                active,
                timestamp_ms: attempt.started_at,
                engine_id: attempt.engine_id,
                model_id: attempt.upstream_model,
                route_purpose: attempt.route_purpose,
                interaction_id: attempt.interaction_id,
                run_id: Some(attempt.run_id),
                stage: None,
                downloaded_bytes: None,
                total_bytes: None,
                duration_ms: attempt.duration_ms,
                image_count: attempt.image_count,
                input_characters: attempt.input_characters,
                audio_duration_ms: attempt.audio_duration_ms,
                error_code: attempt.error_code,
                error_message: attempt
                    .error_message
                    .map(|_| "Worker request failed.".to_owned()),
            });
        }

        // Deterministic descending order: active items first, then newest timestamp_ms, then id.
        items.sort_by(|a, b| {
            b.active
                .cmp(&a.active)
                .then_with(|| b.timestamp_ms.cmp(&a.timestamp_ms))
                .then_with(|| b.id.cmp(&a.id))
        });

        let filtered: Vec<WorkerTaskItem> = if let Some(c) = &decoded_cursor {
            items
                .into_iter()
                .filter(|item| {
                    (item.active, item.timestamp_ms, item.id.as_str())
                        < (c.active, c.timestamp_ms, c.id.as_str())
                })
                .collect()
        } else {
            items
        };

        let has_more = filtered.len() > page_limit;
        let page_items: Vec<WorkerTaskItem> = filtered.into_iter().take(page_limit).collect();
        let next_cursor = if has_more {
            page_items.last().map(encode_task_cursor)
        } else {
            None
        };

        Ok(WorkerTasksPage {
            total,
            items: page_items,
            next_cursor,
            has_more,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    #[test]
    fn missing_delete_after_disconnect_is_partial() {
        let error = super::require_deleted_after_disconnect(Ok(false)).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<super::WorkerAdminError>(),
            Some(super::WorkerAdminError::DeleteAfterDisconnect(_))
        ));
    }

    use async_trait::async_trait;
    use stravia_worker_contract::{
        AcceleratorBackend, CapabilitySlot, ComponentId, DeviceId, GpuDeviceSnapshot,
        HardwareSnapshot, Hello, InstalledComponentSnapshot, ModelCapabilityMetadata,
        ModelInstallState, ModelLicenseClass, ModelSourceKind, ModelSourceMetadata, NodeSnapshot,
        PlatformToWorkerMessage, ProtocolVersion, RuntimeId, RuntimeSnapshot, StorageSnapshot,
        WorkerCapability, WorkerEngineId, WorkerModelId, WorkerModelSnapshot,
        WorkerToPlatformMessage,
    };

    use super::*;
    use crate::GatewayAdminExt;
    use stravia_core::config::GatewayConfig;
    use stravia_core::db::identity::RouteId;
    use stravia_core::db::models::{
        CreateProvider, CreateTarget, ProviderCredentialInput, ProviderSourceInput, PutRoute,
        RoutePurpose, TargetConfigMode,
    };
    use stravia_core::error::ResourceBlocker;
    use stravia_core::storage::MemoryStorage;
    use stravia_worker::{
        ControlFrame, CreateWorkerModelDownloadJob, WorkerControlStream, WorkerDeleteGuard,
    };

    struct StaticDeleteGuard {
        blockers: Vec<ResourceBlocker>,
    }

    #[async_trait]
    impl WorkerDeleteGuard for StaticDeleteGuard {
        async fn check_delete(&self, _worker_id: &str) -> anyhow::Result<Vec<ResourceBlocker>> {
            Ok(self.blockers.clone())
        }
    }

    async fn test_gateway(
        data_dir: &std::path::Path,
        guard: Option<Arc<dyn WorkerDeleteGuard>>,
    ) -> anyhow::Result<stravia_core::Gateway> {
        let storage = Arc::new(MemoryStorage::new(Vec::new(), Vec::new(), Vec::new()));
        let mut builder = stravia_core::Gateway::builder(GatewayConfig {
            data_dir: data_dir.to_path_buf(),
            ..Default::default()
        })
        .storage(storage);
        if let Some(g) = guard {
            builder = builder.worker_delete_guard(g);
        }
        builder.build().await
    }

    async fn connect_mock_worker(
        gw: &stravia_core::Gateway,
        raw_enrollment_token: &str,
        runtime_id: &str,
        loaded_models: Vec<&str>,
    ) -> anyhow::Result<(
        WorkerControlStream,
        tokio::task::JoinHandle<anyhow::Result<()>>,
    )> {
        let enrolled = gw
            .worker_auth()
            .enroll_worker(raw_enrollment_token, None)
            .await?;
        let auth = gw
            .worker_auth()
            .authenticate_worker_bearer(enrolled.worker_credential.expose_secret())
            .await?;

        let (mut client_stream, server_stream) = WorkerControlStream::duplex(32);

        let registry = gw.worker_control_plane().clone();
        let handle =
            tokio::spawn(async move { registry.serve_connection(auth, server_stream).await });

        let hello = WorkerToPlatformMessage::Hello(Box::new(Hello {
            runtime_id: RuntimeId::new(runtime_id),
            protocol_version: ProtocolVersion::new(1, 0),
            worker_software_version: "0.1.0-test".to_owned(),
            supported_features: vec![],
            snapshot: NodeSnapshot {
                hardware: HardwareSnapshot {
                    os: "linux".to_owned(),
                    arch: "x86_64".to_owned(),
                    hostname: Some("gpu-box-1".to_owned()),
                    cpu_model: "EPYC".to_owned(),
                    cpu_cores: 16,
                    total_memory_bytes: 64 * 1024 * 1024 * 1024,
                    available_memory_bytes: 48 * 1024 * 1024 * 1024,
                    gpu_devices: vec![GpuDeviceSnapshot {
                        device_id: DeviceId::new("gpu-0"),
                        vendor: "NVIDIA".to_owned(),
                        name: "RTX 4090".to_owned(),
                        backend: AcceleratorBackend::Cuda,
                        total_vram_bytes: 24 * 1024 * 1024 * 1024,
                        free_vram_bytes: 20 * 1024 * 1024 * 1024,
                        driver_version: Some("550.0".to_owned()),
                        unified_memory: false,
                    }],
                    storage: StorageSnapshot {
                        runtime_root_total_bytes: 1_000_000_000_000,
                        runtime_root_available_bytes: 800_000_000_000,
                        state_dir_available_bytes: None,
                    },
                },
                runtime: RuntimeSnapshot {
                    worker_software_version: "0.1.0-test".to_owned(),
                    protocol_version: ProtocolVersion::new(1, 0),
                    supported_features: vec![],
                    installed_components: vec![InstalledComponentSnapshot {
                        component_id: ComponentId::new("engine-audio"),
                        version: "1.0.0".to_owned(),
                        variant: Some("cuda".to_owned()),
                        active: true,
                        disk_bytes: Some(50_000_000),
                    }],
                    installed_engines: vec![],
                },
                models: vec![
                    WorkerModelSnapshot {
                        engine_id: WorkerEngineId::new("audio.cpp"),
                        model_id: WorkerModelId::new("kokoro-82m"),
                        install_state: ModelInstallState::Ready,
                        capabilities: ModelCapabilityMetadata::default(),
                        disk_bytes: 320_000_000,
                        shared_blob_bytes: Some(64_000_000),
                        source: Some(ModelSourceMetadata {
                            source_kind: ModelSourceKind::HuggingFace,
                            source_repo: Some("hexgrad/Kokoro-82M".to_owned()),
                            source_revision: Some("main".to_owned()),
                            license_id: Some("Apache-2.0".to_owned()),
                            license_class: Some(ModelLicenseClass::CommercialAllowed),
                            gated: false,
                            manifest_digest: None,
                        }),
                    },
                    WorkerModelSnapshot {
                        engine_id: WorkerEngineId::new("audio.cpp"),
                        model_id: WorkerModelId::new("whisper-small"),
                        install_state: ModelInstallState::Ready,
                        capabilities: ModelCapabilityMetadata::default(),
                        disk_bytes: 500_000_000,
                        shared_blob_bytes: None,
                        source: None,
                    },
                ],
                capability_slots: vec![CapabilitySlot {
                    capability: WorkerCapability::Tts,
                    engine_id: Some(WorkerEngineId::new("audio.cpp")),
                    total_slots: 4,
                    used_slots: 1,
                    available_slots: 3,
                    loaded_models: loaded_models.into_iter().map(WorkerModelId::new).collect(),
                }],
                available_capabilities: vec![WorkerCapability::Tts],
            },
            active_task_ids: vec![],
            completed_unacked_task_ids: vec![],
            active_ext_sessions: vec![],
            active_download_jobs: vec![],
        }));
        let hello_json = serde_json::to_string(&hello)?;
        client_stream
            .sink
            .send(ControlFrame::Text(hello_json))
            .await?;

        // Wait for HelloAck
        let ack = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            client_stream.source.recv(),
        )
        .await??
        .expect("expected HelloAck");
        let ControlFrame::Text(ack_text) = ack else {
            panic!("expected text frame for HelloAck");
        };
        let msg: PlatformToWorkerMessage = serde_json::from_str(&ack_text)?;
        assert!(matches!(msg, PlatformToWorkerMessage::HelloAck(_)));

        Ok((client_stream, handle))
    }

    #[tokio::test]
    async fn worker_lifecycle_merged_list_detail_and_ce_quota_conflict() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let gw = test_gateway(dir.path(), None).await?;
        let admin = gw.admin();

        // 1. Pre-register worker 1
        let created1 = admin
            .create_worker(CreateWorkerRequest {
                name: "gpu-worker-1".to_owned(),
                notes: Some("primary".to_owned()),
                tags: Some(vec!["gpu".to_owned()]),
                node_policy: None,
            })
            .await?;
        assert_eq!(created1.worker.admin_state, WorkerAdminState::Pending);
        assert!(created1.enrollment_token.token.starts_with("swe_"));
        assert!(created1.quota_warning.is_none());

        // 2. Enroll & connect worker 1
        let (mut stream1, _h1) = connect_mock_worker(
            &gw,
            &created1.enrollment_token.token,
            "rt-1",
            vec!["kokoro-82m"],
        )
        .await?;

        // 3. Merged list view has live telemetry, components, models, etc.
        let list = admin.list_workers().await?;
        assert_eq!(list.len(), 1);
        assert_eq!(
            list[0].connection_state,
            WorkerRuntimeConnectionState::Online
        );
        assert_eq!(list[0].installed_model_count, 2);
        assert_eq!(list[0].installed_components.len(), 1);
        assert_eq!(
            list[0]
                .gpu_summary
                .as_ref()
                .map(|g| g.primary_name.as_str()),
            Some("RTX 4090")
        );

        // 4. Update node_policy while online pushes EntitlementUpdate
        let updated = admin
            .update_worker(
                &created1.worker.id,
                UpdateWorkerRequest {
                    name: Some("gpu-worker-1-renamed".to_owned()),
                    node_policy: Some(NodePolicy {
                        max_concurrent_tasks: Some(2),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await?;
        assert_eq!(updated.name, "gpu-worker-1-renamed");
        assert_eq!(updated.node_policy.max_concurrent_tasks, Some(2));
        let ent_frame =
            tokio::time::timeout(std::time::Duration::from_secs(2), stream1.source.recv())
                .await??
                .expect("expected EntitlementUpdate");
        if let ControlFrame::Text(txt) = ent_frame {
            let msg: PlatformToWorkerMessage = serde_json::from_str(&txt)?;
            assert!(matches!(msg, PlatformToWorkerMessage::EntitlementUpdate(_)));
        } else {
            panic!("expected text frame");
        }

        // 5. Pre-register worker 2 while worker 1 is online -> succeeds with quota_warning
        let created2 = admin
            .create_worker(CreateWorkerRequest {
                name: "gpu-worker-2".to_owned(),
                ..Default::default()
            })
            .await?;
        let warn = created2
            .quota_warning
            .as_ref()
            .expect("expected CE quota_warning");
        assert_eq!(warn.code, "worker_quota_exceeded");
        assert_eq!(warn.max_online_workers, 1);
        assert_eq!(warn.active_online_worker.id, created1.worker.id);

        // 6. Activate worker 2 while worker 1 is online -> QuotaExceeded conflict
        let err = admin
            .activate_worker(&created2.worker.id)
            .await
            .expect_err("expected CE quota conflict");
        let admin_err = err
            .downcast_ref::<WorkerAdminError>()
            .expect("expected WorkerAdminError");
        match admin_err {
            WorkerAdminError::QuotaExceeded {
                current_online_worker,
                max_online_workers,
                ..
            } => {
                assert_eq!(current_online_worker.id, created1.worker.id);
                assert_eq!(*max_online_workers, 1);
            }
            other => panic!("unexpected error: {other:?}"),
        }

        // 7. Models inventory reports loaded vs idle and license badge
        let models = admin.list_worker_models(&created1.worker.id).await?;
        assert_eq!(models.len(), 2);
        let kokoro = models.iter().find(|m| m.model_id == "kokoro-82m").unwrap();
        let whisper = models
            .iter()
            .find(|m| m.model_id == "whisper-small")
            .unwrap();
        assert_eq!(kokoro.vram_state, WorkerModelVramState::Loaded);
        assert_eq!(kokoro.shared_blob_bytes, Some(64_000_000));
        assert_eq!(
            kokoro
                .license_badge
                .as_ref()
                .and_then(|b| b.license_id.as_deref()),
            Some("Apache-2.0")
        );
        assert_eq!(whisper.vram_state, WorkerModelVramState::Idle);

        // 8. Rotate credentials online -> returns redacted metadata & sends CredentialRotate
        let rotated = admin.rotate_worker_credentials(&created1.worker.id).await?;
        assert_eq!(rotated.credential.status, WorkerCredentialStatus::Active);
        let rot_frame =
            tokio::time::timeout(std::time::Duration::from_secs(2), stream1.source.recv())
                .await??
                .expect("expected CredentialRotate");
        assert!(matches!(rot_frame, ControlFrame::Text(_)));

        // 9. Drain -> Activate -> Disable -> Revoke
        let drained = admin
            .drain_worker(&created1.worker.id, Some("maintenance".to_owned()))
            .await?;
        assert_eq!(drained.admin_state, WorkerAdminState::Draining);
        let activated = admin.activate_worker(&created1.worker.id).await?;
        assert_eq!(activated.admin_state, WorkerAdminState::Active);
        let disabled = admin.disable_worker(&created1.worker.id).await?;
        assert_eq!(disabled.admin_state, WorkerAdminState::Disabled);
        assert_eq!(
            disabled.connection_state,
            WorkerRuntimeConnectionState::Offline
        );
        let revoked = admin.revoke_worker(&created1.worker.id).await?;
        assert_eq!(revoked.admin_state, WorkerAdminState::Revoked);
        assert!(
            revoked
                .credentials
                .iter()
                .all(|c| c.status == WorkerCredentialStatus::Revoked)
        );

        Ok(())
    }

    #[tokio::test]
    async fn delete_worker_aggregates_disabled_route_targets_and_delete_guard() -> anyhow::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let guard = Arc::new(StaticDeleteGuard {
            blockers: vec![ResourceBlocker {
                kind: "extension_profile".to_owned(),
                id: "prof-1".to_owned(),
                label: "work-profile".to_owned(),
                detail: Some("Bound extension profile".to_owned()),
            }],
        });
        let gw = test_gateway(dir.path(), Some(guard)).await?;
        let admin = gw.admin();

        let created = admin
            .create_worker(CreateWorkerRequest {
                name: "protected-worker".to_owned(),
                ..Default::default()
            })
            .await?;

        let provider = admin
            .create_provider(CreateProvider {
                name: Some("cloud-provider".into()),
                source: ProviderSourceInput::Custom {
                    vendor: "custom".into(),
                    channel: "default".into(),
                    protocol: Some("openai-compatible".into()),
                    base_url: "http://127.0.0.1:9".into(),
                    models_source: None,
                    static_models: None,
                },
                credential: ProviderCredentialInput::None,
                vendor_options: Default::default(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            })
            .await?;
        // Attach a DISABLED worker target on a route (alongside an enabled provider target)
        gw.storage
            .routes()
            .put(PutRoute {
                id: None,
                model_id: RouteId::from("tts-local"),
                display_name: None,
                purpose: Some(RoutePurpose::AudioSpeech),
                default_thinking_level: None,
                billing: None,
                selection_strategy: "priority".to_owned(),
                is_enabled: true,
                targets: Some(vec![
                    CreateTarget {
                        provider_id: provider.id,
                        worker_id: None,
                        worker_engine_id: None,
                        model: "tts-1".to_owned(),
                        enabled: true,
                        priority: Some(2),
                        first_token_timeout_ms: Some(30_000),
                        target_retry_budget: Some(0),
                        target_cooldown_ms: Some(0),
                        max_queue_wait_ms: None,
                        config_mode: Some(TargetConfigMode::Shared),
                        thinking_level_map: vec![],
                    },
                    CreateTarget {
                        provider_id: String::new(),
                        worker_id: Some(created.worker.id.clone()),
                        worker_engine_id: Some("audio.cpp".to_owned()),
                        model: "kokoro-82m".to_owned(),
                        enabled: false, // DISABLED target must still block deletion!
                        priority: Some(1),
                        first_token_timeout_ms: Some(30_000),
                        target_retry_budget: Some(0),
                        target_cooldown_ms: Some(0),
                        max_queue_wait_ms: None,
                        config_mode: Some(TargetConfigMode::Shared),
                        thinking_level_map: vec![],
                    },
                ]),
            })
            .await?;

        let err = admin
            .delete_worker(&created.worker.id)
            .await
            .expect_err("expected ResourceInUseError");
        let in_use = err
            .downcast_ref::<ResourceInUseError>()
            .expect("expected ResourceInUseError");
        assert_eq!(in_use.blockers.len(), 2);
        assert!(in_use.blockers.iter().any(|b| b.kind == "route"));
        assert!(
            in_use
                .blockers
                .iter()
                .any(|b| b.kind == "extension_profile" && b.id == "prof-1")
        );

        Ok(())
    }

    #[tokio::test]
    async fn hub_credentials_and_tasks_pagination_work() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let gw = test_gateway(dir.path(), None).await?;
        let admin = gw.admin();

        // Hub credentials: write-only redaction
        let summary = admin
            .put_worker_hub_credential(PutHubCredentialRequest {
                hub: HubKind::HuggingFace,
                token: Some(Some("hf_super_secret_12345".to_owned().into())),
            })
            .await?;
        assert!(summary.configured);
        let all = admin.get_worker_hub_credentials().await?;
        let serialized = serde_json::to_string(&all)?;
        assert!(!serialized.contains("hf_super_secret_12345"));
        assert!(all.huggingface.configured);
        assert!(!all.modelscope.configured);
        admin.delete_worker_hub_credential("huggingface").await?;
        let after_del = admin.get_worker_hub_credentials().await?;
        assert!(!after_del.huggingface.configured);

        // Tasks cursor pagination over multiple download jobs
        let created = admin
            .create_worker(CreateWorkerRequest {
                name: "dl-worker".to_owned(),
                ..Default::default()
            })
            .await?;
        for idx in 0..3 {
            gw.storage
                .workers()
                .create_download_job(
                    CreateWorkerModelDownloadJob {
                        worker_id: created.worker.id.clone(),
                        engine_id: "audio.cpp".to_owned(),
                        worker_model_id: format!("model-{idx}"),
                        request_spec_json: serde_json::json!({ "repo": format!("org/m-{idx}") }),
                        total_bytes: 1000,
                        selected_mirror: None,
                    },
                    10_000 + idx,
                )
                .await?;
        }

        let page1 = admin
            .list_worker_tasks(&created.worker.id, None, Some(2))
            .await?;
        assert_eq!(page1.items.len(), 2);
        assert!(page1.has_more);
        let cursor = page1.next_cursor.as_deref().expect("expected next_cursor");

        let page2 = admin
            .list_worker_tasks(&created.worker.id, Some(cursor), Some(2))
            .await?;
        assert_eq!(page2.items.len(), 1);
        assert!(!page2.has_more);
        assert!(page2.next_cursor.is_none());
        let job = &page2.items[0];
        gw.storage
            .workers()
            .transition_download_job(
                &job.id,
                stravia_worker::TransitionDownloadJob {
                    expected_statuses: vec![WorkerDownloadJobStatus::Queued],
                    next_status: WorkerDownloadJobStatus::Failed,
                    stage: None,
                    downloaded_bytes: None,
                    total_bytes: None,
                    selected_mirror: None,
                    increment_retry_count: false,
                    error_code: Some(Some("dispatch_failed".into())),
                    error_message: Some(Some("private diagnostic".into())),
                },
                20_000,
            )
            .await?
            .expect("queued job");
        let tasks = admin
            .list_worker_tasks(&created.worker.id, None, Some(3))
            .await?;
        let failed = tasks.items.iter().find(|item| item.id == job.id).unwrap();
        assert_eq!(failed.error_code.as_deref(), Some("dispatch_failed"));
        assert_eq!(
            failed.error_message.as_deref(),
            Some("Model download failed.")
        );

        Ok(())
    }
}
