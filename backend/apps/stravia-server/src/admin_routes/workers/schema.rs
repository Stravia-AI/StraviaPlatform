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
