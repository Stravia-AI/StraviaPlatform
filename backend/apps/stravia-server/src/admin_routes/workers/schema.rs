// 将管理接口契约留在 HTTP 层，避免共享的执行节点线协议依赖 OpenAPI。
use serde::Deserialize;
use std::collections::BTreeMap;
use stravia_admin::workers;
use stravia_worker_contract::{RedactedSecret, WorkerCapability, WorkerModelId};
use utoipa::ToSchema;

#[derive(ToSchema, serde::Serialize)]
pub(super) struct WorkerData<T> {
    pub data: T,
}
#[derive(ToSchema, serde::Serialize)]
pub(super) struct WorkerList<T> {
    pub items: Vec<T>,
    pub total: usize,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct CapabilitySlot {
    pub capability: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub engine_id: Option<String>,
    pub total_slots: u32,
    pub used_slots: u32,
    pub available_slots: u32,
    #[serde(default)]
    pub loaded_models: Vec<String>,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct CreateWorkerRequest {
    pub name: String,
    #[serde(default)]
    #[schema(nullable = false)]
    pub notes: Option<String>,
    #[serde(default)]
    #[schema(nullable = false)]
    pub tags: Option<Vec<String>>,
    #[serde(default)]
    #[schema(nullable = false)]
    pub node_policy: Option<NodePolicy>,
}
impl From<CreateWorkerRequest> for workers::CreateWorkerRequest {
    fn from(input: CreateWorkerRequest) -> Self {
        Self {
            name: input.name,
            notes: input.notes,
            tags: input.tags,
            node_policy: input.node_policy.map(Into::into),
        }
    }
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct CreateWorkerResponse {
    pub worker: WorkerDetailView,
    pub enrollment_token: IssuedEnrollmentTokenView,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub quota_warning: Option<WorkerQuotaWarning>,
}

#[allow(dead_code)]
#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum DeploymentMode {
    ManagedSidecar,
    Remote,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[derive(Default)]
pub(super) struct DrainWorkerRequest {
    #[serde(default)]
    #[schema(nullable = false)]
    pub reason: Option<String>,
}
impl From<DrainWorkerRequest> for workers::DrainWorkerRequest {
    fn from(input: DrainWorkerRequest) -> Self {
        Self {
            reason: input.reason,
        }
    }
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct GpuDeviceSnapshot {
    pub device_id: String,
    pub vendor: String,
    pub name: String,
    pub backend: String,
    pub total_vram_bytes: u64,
    pub free_vram_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub driver_version: Option<String>,
    #[serde(default)]
    pub unified_memory: bool,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct GpuDeviceTelemetry {
    pub device_id: String,
    pub used_vram_bytes: u64,
    pub free_vram_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub utilization_percent: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub temperature_celsius: Option<i16>,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct HardwareSnapshot {
    pub os: String,
    pub arch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub hostname: Option<String>,
    pub cpu_model: String,
    pub cpu_cores: u32,
    pub total_memory_bytes: u64,
    pub available_memory_bytes: u64,
    #[serde(default)]
    pub gpu_devices: Vec<GpuDeviceSnapshot>,
    pub storage: StorageSnapshot,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct InstalledComponentSnapshot {
    pub component_id: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub variant: Option<String>,
    #[serde(default)]
    pub active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub disk_bytes: Option<u64>,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct InstalledComponentSummary {
    pub component_id: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub variant: Option<String>,
    pub active: bool,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct InstalledEngineRuntimeSnapshot {
    pub engine_id: String,
    pub version: String,
    pub variant: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub abi_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub source_sha256: Option<String>,
    #[serde(default)]
    pub supported_backends: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub disk_bytes: Option<u64>,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[derive(Default)]
pub(super) struct IssueEnrollmentTokenRequest {
    #[serde(default)]
    pub revoke_existing: bool,
}
impl From<IssueEnrollmentTokenRequest> for workers::IssueEnrollmentTokenRequest {
    fn from(input: IssueEnrollmentTokenRequest) -> Self {
        Self {
            revoke_existing: input.revoke_existing,
        }
    }
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct IssuedEnrollmentTokenView {
    pub id: String,
    pub token: String,
    pub expires_at: i64,
    pub created_at: i64,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct NodePolicy {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schema(value_type = Vec<String>)]
    pub disabled_capabilities: Vec<WorkerCapability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Vec<String>>, nullable = false)]
    pub allowed_capabilities: Option<Vec<WorkerCapability>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub max_vram_mb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub max_concurrent_sessions: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub max_concurrent_tasks: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub max_download_bytes_per_sec: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub idle_unload_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub keep_warm: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schema(value_type = Vec<String>)]
    pub keep_warm_models: Vec<WorkerModelId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub proxy_override: Option<OutboundProxyPolicy>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extension_policies: BTreeMap<String, serde_json::Value>,
}
impl From<NodePolicy> for stravia_worker_contract::NodePolicy {
    fn from(input: NodePolicy) -> Self {
        Self {
            disabled_capabilities: input.disabled_capabilities,
            allowed_capabilities: input.allowed_capabilities,
            max_vram_mb: input.max_vram_mb,
            max_concurrent_sessions: input.max_concurrent_sessions,
            max_concurrent_tasks: input.max_concurrent_tasks,
            max_download_bytes_per_sec: input.max_download_bytes_per_sec,
            idle_unload_secs: input.idle_unload_secs,
            keep_warm: input.keep_warm,
            keep_warm_models: input.keep_warm_models,
            proxy_override: input.proxy_override.map(Into::into),
            extension_policies: input.extension_policies,
        }
    }
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct OnlineWorkerRef {
    pub id: String,
    pub name: String,
}

#[derive(Deserialize, ToSchema)]
#[serde(tag = "mode", deny_unknown_fields, rename_all = "snake_case")]
pub(super) enum OutboundProxyPolicy {
    None {},
    System {},
    Explicit {
        #[schema(value_type = String)]
        url: RedactedSecret,
        #[serde(default)]
        no_proxy: Vec<String>,
    },
}
impl From<OutboundProxyPolicy> for stravia_worker_contract::OutboundProxyPolicy {
    fn from(input: OutboundProxyPolicy) -> Self {
        match input {
            OutboundProxyPolicy::None {} => Self::None,
            OutboundProxyPolicy::System {} => Self::System,
            OutboundProxyPolicy::Explicit { url, no_proxy } => Self::Explicit { url, no_proxy },
        }
    }
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct ProtocolVersion {
    pub major: u16,
    pub minor: u16,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct RotateWorkerCredentialResponse {
    pub credential: WorkerCredentialView,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct RuntimeSnapshot {
    pub worker_software_version: String,
    pub protocol_version: ProtocolVersion,
    #[serde(default)]
    pub supported_features: Vec<String>,
    #[serde(default)]
    pub installed_components: Vec<InstalledComponentSnapshot>,
    #[serde(default)]
    pub installed_engines: Vec<InstalledEngineRuntimeSnapshot>,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct StorageSnapshot {
    pub runtime_root_total_bytes: u64,
    pub runtime_root_available_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub state_dir_available_bytes: Option<u64>,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct TelemetrySnapshot {
    #[serde(default)]
    pub gpu_devices: Vec<GpuDeviceTelemetry>,
    #[serde(default)]
    pub active_tasks: u32,
    #[serde(default)]
    pub queued_tasks: u32,
    #[serde(default)]
    pub active_downloads: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub runtime_root_available_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub available_memory_bytes: Option<u64>,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct UpdateWorkerRequest {
    /// Clear the stored proxy. By default an omitted proxy_override is preserved; supplying a new one replaces it.
    #[serde(default)]
    pub clear_proxy_override: bool,
    #[serde(default)]
    #[schema(nullable = false)]
    pub name: Option<String>,
    #[serde(default)]
    #[schema(nullable = false)]
    pub notes: Option<String>,
    #[serde(default)]
    #[schema(nullable = false)]
    pub tags: Option<Vec<String>>,
    #[serde(default)]
    #[schema(nullable = false)]
    pub node_policy: Option<NodePolicy>,
}
impl From<UpdateWorkerRequest> for workers::UpdateWorkerRequest {
    fn from(input: UpdateWorkerRequest) -> Self {
        Self {
            clear_proxy_override: input.clear_proxy_override,
            name: input.name,
            notes: input.notes,
            tags: input.tags,
            node_policy: input.node_policy.map(Into::into),
        }
    }
}

#[allow(dead_code)]
#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum WorkerAdminState {
    Pending,
    Active,
    Draining,
    Disabled,
    Revoked,
}

#[allow(dead_code)]
#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum WorkerCredentialStatus {
    Active,
    Retiring,
    Revoked,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct WorkerCredentialView {
    pub key_id: String,
    pub status: WorkerCredentialStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub expires_at: Option<i64>,
    pub created_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub last_used_at: Option<i64>,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct WorkerDetailView {
    pub id: String,
    pub deployment_mode: DeploymentMode,
    pub name: String,
    pub notes: String,
    pub tags: Vec<String>,
    pub admin_state: WorkerAdminState,
    pub connection_state: WorkerRuntimeConnectionState,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub runtime_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub worker_software_version: Option<String>,
    pub node_policy: NodePolicy,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub hardware_snapshot: Option<HardwareSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub runtime_snapshot: Option<RuntimeSnapshot>,
    pub capability_slots: Vec<CapabilitySlot>,
    pub available_capabilities: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub telemetry: Option<TelemetrySnapshot>,
    pub entitlement_summary: WorkerEntitlementSummary,
    pub installed_model_count: usize,
    pub route_count: usize,
    pub active_task_ids: Vec<String>,
    pub active_component_job_ids: Vec<String>,
    pub active_downloads: Vec<WorkerDownloadJobSummary>,
    pub credentials: Vec<WorkerCredentialView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub connected_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub disconnected_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub grace_expires_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub last_seen_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[allow(dead_code)]
#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum WorkerDownloadJobStage {
    Preflight,
    ProbingMirrors,
    Downloading,
    Verifying,
    Committing,
}

#[allow(dead_code)]
#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum WorkerDownloadJobStatus {
    Queued,
    Running,
    Paused,
    Completed,
    Failed,
    Cancelled,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct WorkerDownloadJobSummary {
    pub id: String,
    pub engine_id: String,
    pub worker_model_id: String,
    pub status: WorkerDownloadJobStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub stage: Option<WorkerDownloadJobStage>,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub selected_mirror: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[allow(dead_code)]
#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum WorkerEnrollmentTokenStatus {
    Active,
    Consumed,
    Revoked,
    Expired,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct WorkerEnrollmentTokenView {
    pub id: String,
    pub worker_id: String,
    pub status: WorkerEnrollmentTokenStatus,
    pub created_at: i64,
    pub expires_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub consumed_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub revoked_at: Option<i64>,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct WorkerEntitlementSummary {
    pub generation: u64,
    pub has_official_grant: bool,
    pub node_policy: NodePolicy,
    pub effective_capabilities: Vec<String>,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct WorkerGpuSummary {
    pub primary_name: String,
    pub backend: String,
    pub gpu_count: usize,
    pub total_vram_bytes: u64,
    pub used_vram_bytes: u64,
    pub free_vram_bytes: u64,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct WorkerGpuTelemetryHistoryPoint {
    pub device_id: String,
    pub vram_total_bytes: Option<u64>,
    pub vram_used_bytes_avg: Option<u64>,
    pub vram_used_bytes_max: Option<u64>,
    pub gpu_utilization_percent_avg: Option<f64>,
    pub gpu_utilization_percent_max: Option<f64>,
    pub gpu_temperature_celsius_avg: Option<f64>,
    pub gpu_temperature_celsius_max: Option<f64>,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct WorkerQuotaWarning {
    pub code: String,
    pub message: String,
    pub max_online_workers: usize,
    pub active_online_worker: OnlineWorkerRef,
}

#[allow(dead_code)]
#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum WorkerRuntimeConnectionState {
    Offline,
    Online,
    ReconnectingGrace,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct WorkerStorageSummary {
    pub runtime_root_total_bytes: u64,
    pub runtime_root_available_bytes: u64,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct WorkerSummaryView {
    pub id: String,
    pub deployment_mode: DeploymentMode,
    pub name: String,
    pub notes: String,
    pub tags: Vec<String>,
    pub admin_state: WorkerAdminState,
    pub connection_state: WorkerRuntimeConnectionState,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub runtime_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub worker_software_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub os: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub arch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub hostname: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub gpu_summary: Option<WorkerGpuSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub storage_summary: Option<WorkerStorageSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub telemetry_summary: Option<WorkerTelemetrySummary>,
    pub installed_components: Vec<InstalledComponentSummary>,
    pub installed_model_count: usize,
    pub route_count: usize,
    pub active_task_count: usize,
    pub active_download_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub last_seen_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub connected_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct WorkerTaskItem {
    pub id: String,
    pub kind: WorkerTaskKind,
    pub status: String,
    pub active: bool,
    pub timestamp_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub engine_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub model_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub route_purpose: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub interaction_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub stage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub downloaded_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub duration_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub image_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub input_characters: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub audio_duration_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub error_message: Option<String>,
}

#[allow(dead_code)]
#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum WorkerTaskKind {
    InferenceTask,
    ComponentJob,
    ModelDownload,
    TargetAttempt,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct WorkerTasksPage {
    pub total: usize,
    pub items: Vec<WorkerTaskItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub next_cursor: Option<String>,
    pub has_more: bool,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct WorkerTelemetryGpuDeviceInfo {
    pub device_id: String,
    pub name: String,
    pub backend: String,
    pub vram_total_bytes: u64,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct WorkerTelemetryHistoryPoint {
    pub timestamp_ms: i64,
    pub resolution: WorkerTelemetryPointResolution,
    pub sample_count: u64,

    pub vram_total_bytes: Option<u64>,
    pub vram_used_bytes_avg: Option<u64>,
    pub vram_used_bytes_max: Option<u64>,

    pub gpu_utilization_percent_avg: Option<f64>,
    pub gpu_utilization_percent_max: Option<f64>,

    pub gpu_temperature_celsius_avg: Option<f64>,
    pub gpu_temperature_celsius_max: Option<f64>,

    pub ram_total_bytes: Option<u64>,
    pub ram_used_bytes_avg: Option<u64>,
    pub ram_used_bytes_max: Option<u64>,

    pub cpu_utilization_percent_avg: Option<f64>,
    pub cpu_utilization_percent_max: Option<f64>,

    pub disk_total_bytes: Option<u64>,
    pub disk_available_bytes_min: Option<u64>,

    pub slots_total_max: u32,
    pub slots_used_avg: f64,
    pub slots_used_max: u32,
    pub active_tasks_avg: f64,
    pub active_tasks_max: u32,
    pub queued_tasks_avg: f64,
    pub queued_tasks_max: u32,
    pub active_downloads_max: u32,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpu_devices: Vec<WorkerGpuTelemetryHistoryPoint>,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct WorkerTelemetryHistoryView {
    pub worker_id: String,
    pub window: WorkerTelemetryHistoryWindow,
    pub start_ms: i64,
    pub end_ms: i64,
    pub step_ms: i64,
    pub retention_days: u32,
    pub has_gpu: bool,
    pub gpu_count: usize,
    pub has_cpu_utilization: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub primary_gpu_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpu_devices: Vec<WorkerTelemetryGpuDeviceInfo>,
    pub vram_total_bytes: Option<u64>,
    pub ram_total_bytes: Option<u64>,
    pub disk_total_bytes: Option<u64>,
    pub points: Vec<WorkerTelemetryHistoryPoint>,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) enum WorkerTelemetryHistoryWindow {
    #[serde(rename = "1h")]
    OneHour,
    #[serde(rename = "6h")]
    SixHours,
    #[serde(rename = "24h")]
    TwentyFourHours,
    #[serde(rename = "7d")]
    SevenDays,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) enum WorkerTelemetryPointResolution {
    #[serde(rename = "15s")]
    Raw15s,
    #[serde(rename = "1m")]
    Bucket1m,
    #[serde(rename = "5m")]
    Rollup5m,
    #[serde(rename = "15m")]
    Rollup15m,
    #[serde(rename = "1h")]
    Rollup1h,
}

#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct WorkerTelemetrySummary {
    pub active_tasks: u32,
    pub queued_tasks: u32,
    pub active_downloads: u32,
    pub total_slots: u32,
    pub used_slots: u32,
    pub available_slots: u32,
    pub available_capabilities: Vec<String>,
}

use stravia_admin::worker_components as components;
use stravia_worker_contract as wire;
#[allow(dead_code)]
#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum MirrorPreference {
    Auto,
    PreferCn,
    PreferGlobal,
}
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields, default)]
pub(super) struct DownloadSettingsInput {
    #[schema(value_type=MirrorPreference)]
    mirror_preference: wire::MirrorPreference,
    hf_mirrors: Vec<String>,
    modelscope_repo_mappings: BTreeMap<String, String>,
    #[schema(minimum = 1)]
    max_download_bytes_per_sec: Option<u64>,
    #[schema(minimum = 1, maximum = 16)]
    shard_concurrency: Option<u32>,
}
impl Default for DownloadSettingsInput {
    fn default() -> Self {
        let d = stravia_worker::WorkerDownloadSettings::default();
        Self {
            mirror_preference: d.mirror_preference,
            hf_mirrors: d.hf_mirrors,
            modelscope_repo_mappings: d.modelscope_repo_mappings,
            max_download_bytes_per_sec: d.max_download_bytes_per_sec,
            shard_concurrency: d.shard_concurrency,
        }
    }
}
impl From<DownloadSettingsInput> for stravia_worker::WorkerDownloadSettings {
    fn from(d: DownloadSettingsInput) -> Self {
        Self {
            mirror_preference: d.mirror_preference,
            hf_mirrors: d.hf_mirrors,
            modelscope_repo_mappings: d.modelscope_repo_mappings,
            max_download_bytes_per_sec: d.max_download_bytes_per_sec,
            shard_concurrency: d.shard_concurrency,
        }
    }
}
#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct DownloadSettingsView {
    mirror_preference: MirrorPreference,
    hf_mirrors: Vec<String>,
    modelscope_repo_mappings: BTreeMap<String, String>,
    #[schema(nullable = false)]
    max_download_bytes_per_sec: Option<u64>,
    #[schema(nullable = false)]
    shard_concurrency: Option<u32>,
}
#[derive(Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub(super) enum CredentialHub {
    HuggingFace,
    ModelScope,
}
impl CredentialHub {
    fn kind(&self) -> wire::HubKind {
        match self {
            Self::HuggingFace => wire::HubKind::HuggingFace,
            Self::ModelScope => wire::HubKind::ModelScope,
        }
    }
    pub(super) fn as_str(&self) -> &'static str {
        self.kind().as_str()
    }
}
#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct HubCredentialView {
    hub: CredentialHub,
    configured: bool,
    #[schema(required)]
    updated_at: Option<i64>,
}
#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct HubCredentialsView {
    huggingface: HubCredentialView,
    modelscope: HubCredentialView,
}
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct HubCredentialInput {
    hub: CredentialHub,
    /// Omit to preserve, null to clear, nonempty string to replace.
    #[serde(default, deserialize_with = "present_token")]
    #[schema(value_type=Option<String>, write_only, min_length=1)]
    token: Option<Option<RedactedSecret>>,
}
fn present_token<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Option<RedactedSecret>>, D::Error> {
    Option::deserialize(d).map(Some)
}
impl From<HubCredentialInput> for workers::PutHubCredentialRequest {
    fn from(input: HubCredentialInput) -> Self {
        Self {
            hub: input.hub.kind(),
            token: input.token,
        }
    }
}
#[allow(dead_code)]
#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum ComponentDrainMode {
    Graceful,
    Force,
}
#[allow(dead_code)]
#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum EngineSpecSourceKind {
    GithubUpstream,
    StraviaUpdater,
    LocalImport,
}
#[allow(dead_code)]
#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum PreflightSeverity {
    Ok,
    Warning,
    Error,
}
#[allow(dead_code)]
#[derive(ToSchema)]
#[serde(rename_all = "UPPERCASE")]
pub(super) enum TransferMethod {
    Get,
    Put,
}
#[allow(dead_code)]
#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum TransferAuthMode {
    WorkerBearer,
    PresignedUrl,
}
#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct WorkerComponentVariantOption {
    pub variant: String,
    pub label: String,
    pub supported: bool,
    pub download_available: bool,
    #[schema(nullable = false)]
    pub size_bytes: Option<u64>,
    pub has_companion: bool,
}
#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct WorkerComponentItem {
    pub component_id: String,
    #[schema(nullable = false)]
    pub engine_id: Option<String>,
    pub display_name: String,
    pub installed: bool,
    pub running: bool,
    #[schema(nullable = false)]
    pub installed_version: Option<String>,
    #[schema(nullable = false)]
    pub installed_variant: Option<String>,
    #[schema(nullable = false)]
    pub abi_version: Option<String>,
    #[schema(nullable = false)]
    pub disk_bytes: Option<u64>,
    pub available_variants: Vec<WorkerComponentVariantOption>,
    #[schema(nullable = false)]
    pub latest_version: Option<String>,
    #[schema(nullable = false)]
    pub latest_published_at: Option<String>,
    #[schema(nullable = false)]
    pub latest_release_url: Option<String>,
    pub update_available: bool,
    #[schema(nullable = false)]
    pub active_job_id: Option<String>,
}
#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct WorkerComponentsView {
    pub worker_id: String,
    #[schema(nullable = false)]
    pub os: Option<String>,
    #[schema(nullable = false)]
    pub arch: Option<String>,
    pub source_kind: EngineSpecSourceKind,
    pub upstream_degraded: bool,
    #[schema(nullable = false)]
    pub upstream_error: Option<String>,
    pub components: Vec<WorkerComponentItem>,
}
#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct ComponentJobAccepted {
    pub job_id: String,
    pub worker_id: String,
    pub component_id: String,
    #[schema(nullable = false)]
    pub version: Option<String>,
    #[schema(nullable = false)]
    pub variant: Option<String>,
    pub drain_mode: ComponentDrainMode,
}
#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct PreflightCheck {
    pub code: String,
    pub severity: PreflightSeverity,
    pub message: String,
    #[schema(nullable = false)]
    pub remediation: Option<String>,
}
#[allow(dead_code)]
#[derive(ToSchema)]
pub(super) struct ComponentPreflightResult {
    pub request_id: String,
    pub component_id: String,
    pub passed: bool,
    pub os: String,
    pub arch: String,
    pub available_disk_bytes: u64,
    pub detected_backends: Vec<String>,
    #[schema(nullable = false)]
    pub recommended_variant: Option<String>,
    pub checks: Vec<PreflightCheck>,
}
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ComponentPreflightApiRequest {
    #[serde(default)]
    pub variant: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub required_disk_bytes: Option<u64>,
}
impl From<ComponentPreflightApiRequest> for components::ComponentPreflightApiRequest {
    fn from(input: ComponentPreflightApiRequest) -> Self {
        Self {
            variant: input.variant,
            version: input.version,
            required_disk_bytes: input.required_disk_bytes,
        }
    }
}
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ComponentInstallApiRequest {
    #[serde(default)]
    pub variant: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    #[schema(value_type=Option<ComponentDrainMode>)]
    pub drain_mode: Option<wire::ComponentDrainMode>,
    #[serde(default)]
    pub source: Option<ComponentInstallSource>,
}
impl From<ComponentInstallApiRequest> for components::ComponentInstallApiRequest {
    fn from(input: ComponentInstallApiRequest) -> Self {
        Self {
            variant: input.variant,
            version: input.version,
            drain_mode: input.drain_mode,
            source: input.source.map(Into::into),
        }
    }
}
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct UpstreamCompanionArchive {
    #[serde(default)]
    pub download_urls: Vec<String>,
    pub expected_sha256: String,
}
impl From<UpstreamCompanionArchive> for wire::UpstreamCompanionArchive {
    fn from(input: UpstreamCompanionArchive) -> Self {
        Self {
            download_urls: input.download_urls,
            expected_sha256: input.expected_sha256,
        }
    }
}
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct TransferGrant {
    pub url: String,
    #[schema(value_type=TransferMethod)]
    pub method: wire::TransferMethod,
    #[schema(value_type=TransferAuthMode)]
    pub auth_mode: wire::TransferAuthMode,
    #[serde(default)]
    pub expires_in_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_unix_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_mime_prefixes: Vec<String>,
}
impl From<TransferGrant> for wire::TransferGrant {
    fn from(input: TransferGrant) -> Self {
        Self {
            url: input.url,
            method: input.method,
            auth_mode: input.auth_mode,
            expires_in_ms: input.expires_in_ms,
            expires_at_unix_ms: input.expires_at_unix_ms,
            expected_sha256: input.expected_sha256,
            max_bytes: input.max_bytes,
            allowed_mime_prefixes: input.allowed_mime_prefixes,
        }
    }
}
#[derive(Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum ComponentInstallSource {
    OfficialSignedManifest {
        manifest_url: String,
        signature_url: String,
        #[serde(default)]
        mirror_urls: Vec<String>,
    },
    UpstreamRelease {
        #[serde(default)]
        download_urls: Vec<String>,
        expected_sha256: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        companion: Option<UpstreamCompanionArchive>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_abi_major: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schema(value_type=Option<String>,write_only)]
        accelerator_credential: Option<RedactedSecret>,
    },
    LocalOfflinePath {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature_path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_sha256: Option<String>,
    },
    TransferGrant {
        grant: TransferGrant,
    },
}
impl From<ComponentInstallSource> for wire::ComponentInstallSource {
    fn from(source: ComponentInstallSource) -> Self {
        match source {
            ComponentInstallSource::OfficialSignedManifest {
                manifest_url,
                signature_url,
                mirror_urls,
            } => Self::OfficialSignedManifest {
                manifest_url,
                signature_url,
                mirror_urls,
            },
            ComponentInstallSource::UpstreamRelease {
                download_urls,
                expected_sha256,
                companion,
                expected_abi_major,
                accelerator_credential,
            } => Self::UpstreamRelease {
                download_urls,
                expected_sha256,
                companion: companion.map(Into::into),
                expected_abi_major,
                accelerator_credential,
            },
            ComponentInstallSource::LocalOfflinePath {
                path,
                signature_path,
                expected_sha256,
            } => Self::LocalOfflinePath {
                path,
                signature_path,
                expected_sha256,
            },
            ComponentInstallSource::TransferGrant { grant } => Self::TransferGrant {
                grant: Box::new(grant.into()),
            },
        }
    }
}
