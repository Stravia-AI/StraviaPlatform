use std::fmt;

use anyhow::Context;
use serde::{Deserialize, Serialize};
use stravia_worker_contract::{
    DeploymentMode, HardwareSnapshot, ModelCapabilityMetadata, ModelInstallState,
    ModelSourceMetadata, NodePolicy, RedactedSecret, RuntimeSnapshot, WorkerAdminState,
};

use crate::crypto::sha256_hex;

/// Validated non-empty trimmed string helper.
pub fn normalize_non_empty(value: &str, field: &str) -> anyhow::Result<String> {
    let trimmed = value.trim();
    anyhow::ensure!(!trimmed.is_empty(), "{field} must not be empty");
    Ok(trimmed.to_owned())
}

pub fn validate_json_object(value: &serde_json::Value, field: &str) -> anyhow::Result<()> {
    anyhow::ensure!(value.is_object(), "{field} must be a JSON object");
    Ok(())
}

pub fn validate_json_object_or_array(value: &serde_json::Value, field: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        value.is_object() || value.is_array(),
        "{field} must be a JSON object or array"
    );
    Ok(())
}

const FORBIDDEN_DOWNLOAD_SPEC_KEYS: &[&str] = &[
    "hf_token",
    "modelscope_token",
    "gated_credential",
    "authorization",
];

pub fn validate_download_request_spec(spec: &serde_json::Value) -> anyhow::Result<()> {
    validate_json_object(spec, "request_spec_json")?;
    fn contains_forbidden_key(value: &serde_json::Value) -> Option<&'static str> {
        match value {
            serde_json::Value::Object(map) => {
                for (key, nested) in map {
                    let lower = key.to_ascii_lowercase();
                    if let Some(found) = FORBIDDEN_DOWNLOAD_SPEC_KEYS
                        .iter()
                        .copied()
                        .find(|forbidden| *forbidden == lower)
                    {
                        return Some(found);
                    }
                    if let Some(found) = contains_forbidden_key(nested) {
                        return Some(found);
                    }
                }
                None
            }
            serde_json::Value::Array(items) => items.iter().find_map(contains_forbidden_key),
            _ => None,
        }
    }
    if let Some(key) = contains_forbidden_key(spec) {
        anyhow::bail!("request_spec_json must not persist secret field `{key}`");
    }
    Ok(())
}

pub fn deployment_mode_as_str(mode: DeploymentMode) -> &'static str {
    match mode {
        DeploymentMode::ManagedSidecar => "managed_sidecar",
        DeploymentMode::Remote => "remote",
    }
}

pub fn parse_deployment_mode(raw: &str) -> anyhow::Result<DeploymentMode> {
    match raw {
        "managed_sidecar" => Ok(DeploymentMode::ManagedSidecar),
        "remote" => Ok(DeploymentMode::Remote),
        other => anyhow::bail!("unknown worker deployment_mode: {other}"),
    }
}

pub fn admin_state_as_str(state: WorkerAdminState) -> &'static str {
    match state {
        WorkerAdminState::Pending => "pending",
        WorkerAdminState::Active => "active",
        WorkerAdminState::Draining => "draining",
        WorkerAdminState::Disabled => "disabled",
        WorkerAdminState::Revoked => "revoked",
    }
}

pub fn parse_admin_state(raw: &str) -> anyhow::Result<WorkerAdminState> {
    match raw {
        "pending" => Ok(WorkerAdminState::Pending),
        "active" => Ok(WorkerAdminState::Active),
        "draining" => Ok(WorkerAdminState::Draining),
        "disabled" => Ok(WorkerAdminState::Disabled),
        "revoked" => Ok(WorkerAdminState::Revoked),
        other => anyhow::bail!("unknown worker admin_state: {other}"),
    }
}

pub fn install_state_as_str(state: ModelInstallState) -> &'static str {
    match state {
        ModelInstallState::Ready => "ready",
        ModelInstallState::Unavailable => "unavailable",
    }
}

pub fn parse_install_state(raw: &str) -> anyhow::Result<ModelInstallState> {
    match raw {
        "ready" => Ok(ModelInstallState::Ready),
        "unavailable" => Ok(ModelInstallState::Unavailable),
        other => anyhow::bail!("unknown worker model install_state: {other}"),
    }
}

pub fn decode_model_source_metadata(
    value: serde_json::Value,
) -> anyhow::Result<Option<ModelSourceMetadata>> {
    match value {
        serde_json::Value::Object(map) if map.is_empty() => Ok(None),
        other => Ok(Some(
            serde_json::from_value(other).context("invalid worker model source_meta_json")?,
        )),
    }
}

pub fn encode_model_source_metadata(
    source: Option<&ModelSourceMetadata>,
) -> anyhow::Result<serde_json::Value> {
    match source {
        Some(meta) => serde_json::to_value(meta).context("serialize source_meta_json"),
        None => Ok(serde_json::Value::Object(Default::default())),
    }
}

/// Persistent Worker node record (`workers` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerRecord {
    pub id: String,
    pub deployment_mode: DeploymentMode,
    pub name: String,
    pub notes: String,
    pub tags: Vec<String>,
    pub admin_state: WorkerAdminState,
    pub node_policy: NodePolicy,
    pub cost_config_json: Option<serde_json::Value>,
    pub hardware_snapshot: Option<HardwareSnapshot>,
    pub runtime_snapshot: Option<RuntimeSnapshot>,
    pub last_seen_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct CreateWorker {
    pub deployment_mode: DeploymentMode,
    pub name: String,
    pub notes: String,
    pub tags: Vec<String>,
    pub admin_state: WorkerAdminState,
    pub node_policy: NodePolicy,
    pub cost_config_json: Option<serde_json::Value>,
}

#[derive(Debug, Clone)]
pub struct CreateManagedSidecarWorker {
    pub name: String,
    pub notes: String,
    pub tags: Vec<String>,
    pub admin_state: WorkerAdminState,
    pub node_policy: NodePolicy,
}

impl Default for CreateManagedSidecarWorker {
    fn default() -> Self {
        Self {
            name: "Local Sidecar Worker".to_owned(),
            notes: String::new(),
            tags: Vec::new(),
            admin_state: WorkerAdminState::Active,
            node_policy: NodePolicy::default(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct UpdateWorker {
    pub name: Option<String>,
    pub notes: Option<String>,
    pub tags: Option<Vec<String>>,
    pub admin_state: Option<WorkerAdminState>,
    pub node_policy: Option<NodePolicy>,
    // 显式清空优先；否则新策略指定代理即替换、省略则保留写锁内的值。
    pub clear_proxy_override: bool,
    pub cost_config_json: Option<Option<serde_json::Value>>,
}

impl UpdateWorker {
    // 只能在持有当前节点写锁时合并，不能在管理层读出旧凭据再写回。
    pub fn apply_policy(&mut self, current: &mut NodePolicy) {
        if let Some(mut next) = self.node_policy.take() {
            if next.proxy_override.is_none() && !self.clear_proxy_override {
                next.proxy_override = current.proxy_override.take();
            }
            *current = next;
        }
        if self.clear_proxy_override {
            current.proxy_override = None;
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct WorkerListFilter {
    pub admin_states: Option<Vec<WorkerAdminState>>,
    pub deployment_mode: Option<DeploymentMode>,
}

/// Lifecycle state of one long-lived worker credential (`worker_credentials`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerCredentialStatus {
    Active,
    Retiring,
    Revoked,
}

impl WorkerCredentialStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Retiring => "retiring",
            Self::Revoked => "revoked",
        }
    }

    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw {
            "active" => Ok(Self::Active),
            "retiring" => Ok(Self::Retiring),
            "revoked" => Ok(Self::Revoked),
            other => anyhow::bail!("unknown worker credential status: {other}"),
        }
    }
}

/// Persisted credential metadata (`worker_credentials`); secret hashes are redacted in `Debug`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerCredentialRecord {
    pub key_id: String,
    pub worker_id: String,
    #[serde(skip_serializing)]
    pub secret_hash: String,
    pub status: WorkerCredentialStatus,
    pub expires_at: Option<i64>,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
}

impl fmt::Debug for WorkerCredentialRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerCredentialRecord")
            .field("key_id", &self.key_id)
            .field("worker_id", &self.worker_id)
            .field("secret_hash", &"[REDACTED]")
            .field("status", &self.status)
            .field("expires_at", &self.expires_at)
            .field("created_at", &self.created_at)
            .field("last_used_at", &self.last_used_at)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssuedWorkerCredential {
    pub credential: RedactedSecret,
    pub record: WorkerCredentialRecord,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedWorkerCredential {
    pub worker: WorkerRecord,
    pub credential: WorkerCredentialRecord,
}

/// Persisted enrollment token metadata (`worker_enrollment_tokens`; never carries plaintext).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerEnrollmentTokenRecord {
    pub token_hash: String,
    pub worker_id: String,
    pub expires_at: i64,
    pub consumed_at: Option<i64>,
    pub revoked_at: Option<i64>,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssuedEnrollmentToken {
    pub token: RedactedSecret,
    pub record: WorkerEnrollmentTokenRecord,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsumeEnrollmentResult {
    pub worker: WorkerRecord,
    pub credential: IssuedWorkerCredential,
}

/// Operational selection override on `worker_models` (`force_enabled` is strictly forbidden).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum WorkerModelSelectionPolicy {
    #[default]
    Auto,
    ForceDisabled,
}

impl WorkerModelSelectionPolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::ForceDisabled => "force_disabled",
        }
    }

    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw {
            "auto" => Ok(Self::Auto),
            "force_disabled" => Ok(Self::ForceDisabled),
            other => anyhow::bail!("unknown worker model selection_policy: {other}"),
        }
    }
}

/// Persisted worker model snapshot and platform operational overrides (`worker_models`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerModelRecord {
    pub worker_id: String,
    pub engine_id: String,
    pub model_id: String,
    pub install_state: ModelInstallState,
    pub capabilities: ModelCapabilityMetadata,
    pub source: Option<ModelSourceMetadata>,
    pub disk_bytes: u64,
    pub last_reported_at: i64,
    pub selection_policy: WorkerModelSelectionPolicy,
    pub display_name: Option<String>,
    pub defaults_json: serde_json::Value,
    pub cost_config_json: Option<serde_json::Value>,
    pub updated_at: i64,
}

/// Platform-side operational override patch for `worker_models`.
/// Read-only worker facts cannot be modified through this struct.
#[derive(Debug, Clone, Default)]
pub struct UpdateWorkerModelOperations {
    pub selection_policy: Option<WorkerModelSelectionPolicy>,
    pub display_name: Option<Option<String>>,
    pub defaults_json: Option<serde_json::Value>,
    pub cost_config_json: Option<Option<serde_json::Value>>,
}

/// Worker-reported model snapshot entry used by `sync_worker_models`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportedWorkerModel {
    pub engine_id: String,
    pub model_id: String,
    pub install_state: ModelInstallState,
    pub capabilities: ModelCapabilityMetadata,
    pub source: Option<ModelSourceMetadata>,
    pub disk_bytes: u64,
    pub last_reported_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferDirection {
    Download,
    Upload,
}

impl TransferDirection {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Download => "download",
            Self::Upload => "upload",
        }
    }

    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw {
            "download" => Ok(Self::Download),
            "upload" => Ok(Self::Upload),
            other => anyhow::bail!("unknown transfer grant direction: {other}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferGrantStatus {
    Active,
    Consumed,
    Revoked,
}

impl TransferGrantStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Consumed => "consumed",
            Self::Revoked => "revoked",
        }
    }

    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw {
            "active" => Ok(Self::Active),
            "consumed" => Ok(Self::Consumed),
            "revoked" => Ok(Self::Revoked),
            other => anyhow::bail!("unknown transfer grant status: {other}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source_kind", rename_all = "snake_case")]
pub enum DownloadTransferSource {
    Artifact { artifact_id: String },
    EphemeralFile { ephemeral_key: String },
}

#[derive(Debug, Clone)]
pub enum IssueTransferGrant {
    Download {
        worker_id: String,
        task_id: String,
        principal: Option<String>,
        source: DownloadTransferSource,
        ttl_ms: i64,
    },
    Upload {
        worker_id: String,
        task_id: String,
        principal: String,
        max_bytes: u64,
        allowed_mime_prefixes: Vec<String>,
        ttl_ms: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerTransferGrantRecord {
    pub token_hash: String,
    pub direction: TransferDirection,
    pub worker_id: String,
    pub task_id: String,
    pub principal: Option<String>,
    pub source: Option<DownloadTransferSource>,
    pub max_bytes: Option<u64>,
    pub allowed_mime_prefixes: Option<Vec<String>>,
    pub status: TransferGrantStatus,
    pub upload_receipt: Option<String>,
    pub result_artifact_id: Option<String>,
    pub expires_at: i64,
    pub created_at: i64,
    pub consumed_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssuedTransferGrant {
    pub token: RedactedSecret,
    pub record: WorkerTransferGrantRecord,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TransferGrantSweepResult {
    pub deleted_count: u64,
    pub ephemeral_keys: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineSpecSourceKind {
    GithubUpstream,
    StraviaUpdater,
    LocalImport,
}

impl EngineSpecSourceKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GithubUpstream => "github_upstream",
            Self::StraviaUpdater => "stravia_updater",
            Self::LocalImport => "local_import",
        }
    }

    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw {
            "github_upstream" => Ok(Self::GithubUpstream),
            "stravia_updater" => Ok(Self::StraviaUpdater),
            "local_import" => Ok(Self::LocalImport),
            other => anyhow::bail!("unknown engine spec source_kind: {other}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerEngineSpecCacheRecord {
    pub engine_id: String,
    pub engine_tag: String,
    pub specs_json: serde_json::Value,
    pub licenses_json: serde_json::Value,
    pub etag: Option<String>,
    pub source_kind: EngineSpecSourceKind,
    pub fetched_at: i64,
}

#[derive(Debug, Clone)]
pub struct UpsertWorkerEngineSpecCache {
    pub engine_id: String,
    pub engine_tag: String,
    pub specs_json: serde_json::Value,
    pub licenses_json: serde_json::Value,
    pub etag: Option<String>,
    pub source_kind: EngineSpecSourceKind,
    pub fetched_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerModelLicenseAcceptanceRecord {
    pub model_source_key: String,
    pub license_id: String,
    pub accepted_by: String,
    pub accepted_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerDownloadJobStatus {
    Queued,
    Running,
    Paused,
    Completed,
    Failed,
    Cancelled,
}

impl WorkerDownloadJobStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub const fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Running | Self::Paused)
    }

    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw {
            "queued" => Ok(Self::Queued),
            "running" => Ok(Self::Running),
            "paused" => Ok(Self::Paused),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            other => anyhow::bail!("unknown worker download job status: {other}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerDownloadJobStage {
    Preflight,
    ProbingMirrors,
    Downloading,
    Verifying,
    Committing,
}

impl WorkerDownloadJobStage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Preflight => "preflight",
            Self::ProbingMirrors => "probing_mirrors",
            Self::Downloading => "downloading",
            Self::Verifying => "verifying",
            Self::Committing => "committing",
        }
    }

    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw {
            "preflight" => Ok(Self::Preflight),
            "probing_mirrors" => Ok(Self::ProbingMirrors),
            "downloading" => Ok(Self::Downloading),
            "verifying" => Ok(Self::Verifying),
            "committing" => Ok(Self::Committing),
            other => anyhow::bail!("unknown worker download job stage: {other}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerModelDownloadJobRecord {
    pub id: String,
    pub worker_id: String,
    pub engine_id: String,
    pub worker_model_id: String,
    pub status: WorkerDownloadJobStatus,
    pub stage: Option<WorkerDownloadJobStage>,
    pub request_spec_json: serde_json::Value,
    pub total_bytes: u64,
    pub downloaded_bytes: u64,
    pub selected_mirror: Option<String>,
    pub retry_count: u32,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub finished_at: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct CreateWorkerModelDownloadJob {
    pub worker_id: String,
    pub engine_id: String,
    pub worker_model_id: String,
    pub request_spec_json: serde_json::Value,
    pub total_bytes: u64,
    pub selected_mirror: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct UpdateDownloadJobProgress {
    pub stage: Option<WorkerDownloadJobStage>,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub selected_mirror: Option<Option<String>>,
}

#[derive(Debug, Clone)]
pub struct TransitionDownloadJob {
    pub expected_statuses: Vec<WorkerDownloadJobStatus>,
    pub next_status: WorkerDownloadJobStatus,
    pub stage: Option<Option<WorkerDownloadJobStage>>,
    pub downloaded_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    pub selected_mirror: Option<Option<String>>,
    pub increment_retry_count: bool,
    pub error_code: Option<Option<String>>,
    pub error_message: Option<Option<String>>,
}

impl TransitionDownloadJob {
    pub fn validate_transition(
        current: WorkerDownloadJobStatus,
        next: WorkerDownloadJobStatus,
    ) -> anyhow::Result<()> {
        let allowed = match current {
            WorkerDownloadJobStatus::Queued => matches!(
                next,
                WorkerDownloadJobStatus::Queued
                    | WorkerDownloadJobStatus::Running
                    | WorkerDownloadJobStatus::Paused
                    | WorkerDownloadJobStatus::Failed
                    | WorkerDownloadJobStatus::Cancelled
            ),
            WorkerDownloadJobStatus::Running => matches!(
                next,
                WorkerDownloadJobStatus::Running
                    | WorkerDownloadJobStatus::Paused
                    | WorkerDownloadJobStatus::Completed
                    | WorkerDownloadJobStatus::Failed
                    | WorkerDownloadJobStatus::Cancelled
            ),
            WorkerDownloadJobStatus::Paused => matches!(
                next,
                WorkerDownloadJobStatus::Queued
                    | WorkerDownloadJobStatus::Running
                    | WorkerDownloadJobStatus::Paused
                    | WorkerDownloadJobStatus::Failed
                    | WorkerDownloadJobStatus::Cancelled
            ),
            WorkerDownloadJobStatus::Failed => matches!(
                next,
                WorkerDownloadJobStatus::Queued | WorkerDownloadJobStatus::Running
            ),
            WorkerDownloadJobStatus::Completed | WorkerDownloadJobStatus::Cancelled => false,
        };
        anyhow::ensure!(
            allowed,
            "invalid download job status transition from {} to {}",
            current.as_str(),
            next.as_str()
        );
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioTranscriptDerivativeRecord {
    pub source_artifact_id: String,
    pub stt_route_id: String,
    pub params_hash: String,
    pub principal: String,
    pub derivative_artifact_id: String,
    pub audio_duration_ms: Option<u64>,
    pub created_at: i64,
}

#[derive(Debug, Clone)]
pub struct UpsertAudioTranscriptDerivative {
    pub source_artifact_id: String,
    pub stt_route_id: String,
    pub params_hash: String,
    pub principal: String,
    pub derivative_artifact_id: String,
    pub audio_duration_ms: Option<u64>,
    pub created_at: i64,
}

pub fn token_hash_for_raw(raw_token: &str) -> String {
    sha256_hex(raw_token.as_bytes())
}

pub fn validate_issue_transfer_grant(
    input: &IssueTransferGrant,
    now_ms: i64,
) -> anyhow::Result<i64> {
    match input {
        IssueTransferGrant::Download {
            worker_id,
            task_id,
            source,
            ttl_ms,
            ..
        } => {
            normalize_non_empty(worker_id, "worker_id")?;
            normalize_non_empty(task_id, "task_id")?;
            match source {
                DownloadTransferSource::Artifact { artifact_id } => {
                    normalize_non_empty(artifact_id, "artifact_id")?;
                }
                DownloadTransferSource::EphemeralFile { ephemeral_key } => {
                    normalize_non_empty(ephemeral_key, "ephemeral_key")?;
                }
            }
            anyhow::ensure!(*ttl_ms > 0, "transfer grant ttl_ms must be positive");
            now_ms
                .checked_add(*ttl_ms)
                .context("transfer grant expires_at overflow")
        }
        IssueTransferGrant::Upload {
            worker_id,
            task_id,
            principal,
            max_bytes,
            allowed_mime_prefixes,
            ttl_ms,
        } => {
            normalize_non_empty(worker_id, "worker_id")?;
            normalize_non_empty(task_id, "task_id")?;
            normalize_non_empty(principal, "principal")?;
            anyhow::ensure!(
                *max_bytes > 0,
                "upload transfer grant max_bytes must be > 0"
            );
            anyhow::ensure!(
                !allowed_mime_prefixes.is_empty(),
                "upload transfer grant allowed_mime_prefixes must not be empty"
            );
            anyhow::ensure!(*ttl_ms > 0, "transfer grant ttl_ms must be positive");
            now_ms
                .checked_add(*ttl_ms)
                .context("transfer grant expires_at overflow")
        }
    }
}
