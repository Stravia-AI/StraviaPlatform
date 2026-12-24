//! Persistence seams required by the Worker control plane.

use std::sync::Arc;

use async_trait::async_trait;
use stravia_runtime_contract::ResourceBlocker;
use stravia_worker_contract::{HardwareSnapshot, RuntimeSnapshot};

use crate::seams::WorkerDeleteGuard;
use crate::telemetry::WorkerTelemetryBucketRecord;
use crate::types::{
    ConsumeEnrollmentResult, CreateManagedSidecarWorker, CreateWorker,
    CreateWorkerModelDownloadJob, IssueTransferGrant, IssuedEnrollmentToken, IssuedTransferGrant,
    IssuedWorkerCredential, ReportedWorkerModel, TransferGrantSweepResult, TransitionDownloadJob,
    UpdateDownloadJobProgress, UpdateWorker, UpdateWorkerModelOperations,
    UpsertWorkerEngineSpecCache, VerifiedWorkerCredential, WorkerCredentialRecord,
    WorkerDownloadJobStatus, WorkerEngineSpecCacheRecord, WorkerEnrollmentTokenRecord,
    WorkerListFilter, WorkerModelDownloadJobRecord, WorkerModelLicenseAcceptanceRecord,
    WorkerModelRecord, WorkerRecord, WorkerTransferGrantRecord,
};

#[async_trait]
pub trait SettingsStore: Send + Sync {
    async fn get(&self, key: &str) -> anyhow::Result<Option<String>>;
    async fn set(&self, key: &str, value: &str) -> anyhow::Result<()>;
    /// Atomically replace a matching value (`None` expects absence) and optionally
    /// set or delete a distinct companion key. A mismatch returns false and writes
    /// neither key; storage failures abort the transaction and return an error.
    async fn compare_and_set(
        &self,
        key: &str,
        expected: Option<&str>,
        value: &str,
        companion: Option<(&str, Option<&str>)>,
    ) -> anyhow::Result<bool>;
    /// 管理端组装修订快照时不得拼接本实例缓存和其他实例发布的新修订号。
    async fn get_authoritative(&self, key: &str) -> anyhow::Result<Option<String>> {
        self.get(key).await
    }
    /// 按修订号原子发布多项设置，冲突不落任何字段。
    async fn publish_revision(
        &self,
        key: &str,
        expected: Option<&str>,
        value: &str,
        changes: &[(&str, &str)],
    ) -> anyhow::Result<bool>;
    /// Atomically preserve an existing setting or insert and return the supplied value.
    async fn get_or_insert(&self, key: &str, value: &str) -> anyhow::Result<String>;
    /// Atomically increment an unsigned integer setting and return the new value.
    async fn increment_u64(&self, key: &str) -> anyhow::Result<u64> {
        let current = self
            .get(key)
            .await?
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        let next = current + 1;
        self.set(key, &next.to_string()).await?;
        Ok(next)
    }
}

#[async_trait]
pub trait WorkerStore: Send + Sync {
    async fn create_worker(&self, input: CreateWorker) -> anyhow::Result<WorkerRecord>;
    async fn get_or_create_managed_sidecar(
        &self,
        input: CreateManagedSidecarWorker,
    ) -> anyhow::Result<WorkerRecord>;
    async fn get_worker(&self, worker_id: &str) -> anyhow::Result<Option<WorkerRecord>>;
    async fn list_workers(&self, filter: WorkerListFilter) -> anyhow::Result<Vec<WorkerRecord>>;
    /// 在同一写事务中校验两个远端节点和目标凭据，再停用源节点并启用目标。
    /// 返回源、目标的新快照；任一前置条件不满足时返回 None，两个节点均不改动。
    async fn switch_remote_worker(
        &self,
        current_id: &str,
        target_id: &str,
    ) -> anyhow::Result<Option<(WorkerRecord, WorkerRecord)>>;
    async fn update_worker(
        &self,
        worker_id: &str,
        input: UpdateWorker,
    ) -> anyhow::Result<Option<WorkerRecord>>;
    /// 在节点写事务中替换单个扩展命名空间的完整 JSON 策略，不修改其他策略。
    /// `namespace` 去除首尾空白后不得为空。返回该次写入的节点快照，节点不存在时
    /// 返回 `None`；输入非法、存储或解码失败时返回错误，不提交修改。
    async fn set_extension_policy(
        &self,
        worker_id: &str,
        namespace: &str,
        policy: serde_json::Value,
    ) -> anyhow::Result<Option<WorkerRecord>>;
    async fn update_worker_snapshots(
        &self,
        worker_id: &str,
        hardware_snapshot: Option<&HardwareSnapshot>,
        runtime_snapshot: Option<&RuntimeSnapshot>,
        last_seen_at: Option<i64>,
    ) -> anyhow::Result<bool>;
    async fn find_worker_delete_blockers(
        &self,
        worker_id: &str,
    ) -> anyhow::Result<Vec<ResourceBlocker>>;
    async fn delete_worker(
        &self,
        worker_id: &str,
        guard: &dyn WorkerDeleteGuard,
    ) -> anyhow::Result<bool>;

    async fn issue_enrollment_token(
        &self,
        worker_id: &str,
        ttl_ms: i64,
        now_ms: i64,
    ) -> anyhow::Result<IssuedEnrollmentToken>;
    // 仅供权限投影：一次读取仍有关联节点的令牌标识，不加载节点详情。
    async fn enrollment_targets(&self) -> anyhow::Result<Vec<(String, String)>>;
    async fn list_enrollment_tokens(
        &self,
        worker_id: &str,
    ) -> anyhow::Result<Vec<WorkerEnrollmentTokenRecord>>;
    async fn revoke_enrollment_token(&self, token_hash: &str, now_ms: i64) -> anyhow::Result<bool>;
    async fn revoke_all_enrollment_tokens(
        &self,
        worker_id: &str,
        now_ms: i64,
    ) -> anyhow::Result<u64>;
    async fn consume_enrollment_token(
        &self,
        raw_token: &str,
        now_ms: i64,
    ) -> anyhow::Result<Option<ConsumeEnrollmentResult>>;

    async fn list_worker_credentials(
        &self,
        worker_id: &str,
    ) -> anyhow::Result<Vec<WorkerCredentialRecord>>;
    async fn verify_worker_credential(
        &self,
        raw_credential: &str,
        now_ms: i64,
        touch_last_used: bool,
    ) -> anyhow::Result<Option<VerifiedWorkerCredential>>;
    async fn rotate_worker_credential(
        &self,
        worker_id: &str,
        grace_ms: i64,
        now_ms: i64,
    ) -> anyhow::Result<IssuedWorkerCredential>;
    async fn confirm_worker_credential_rotation(
        &self,
        worker_id: &str,
        active_key_id: &str,
    ) -> anyhow::Result<bool>;
    async fn revoke_all_worker_credentials(&self, worker_id: &str) -> anyhow::Result<u64>;

    async fn sync_worker_models(
        &self,
        worker_id: &str,
        reported: &[ReportedWorkerModel],
        now_ms: i64,
    ) -> anyhow::Result<Vec<WorkerModelRecord>>;
    async fn list_worker_models(
        &self,
        worker_id: Option<&str>,
        engine_id: Option<&str>,
    ) -> anyhow::Result<Vec<WorkerModelRecord>>;
    async fn get_worker_model(
        &self,
        worker_id: &str,
        engine_id: &str,
        model_id: &str,
    ) -> anyhow::Result<Option<WorkerModelRecord>>;
    async fn update_worker_model_operations(
        &self,
        worker_id: &str,
        engine_id: &str,
        model_id: &str,
        patch: UpdateWorkerModelOperations,
        now_ms: i64,
    ) -> anyhow::Result<Option<WorkerModelRecord>>;
    async fn find_worker_model_delete_blockers(
        &self,
        worker_id: &str,
        engine_id: &str,
        model_id: &str,
    ) -> anyhow::Result<Vec<ResourceBlocker>>;

    async fn issue_transfer_grant(
        &self,
        input: IssueTransferGrant,
        now_ms: i64,
    ) -> anyhow::Result<IssuedTransferGrant>;
    async fn get_transfer_grant_by_token(
        &self,
        raw_token: &str,
    ) -> anyhow::Result<Option<WorkerTransferGrantRecord>>;
    async fn get_transfer_grant_by_hash(
        &self,
        token_hash: &str,
    ) -> anyhow::Result<Option<WorkerTransferGrantRecord>>;
    async fn get_transfer_grant_by_upload_receipt(
        &self,
        upload_receipt: &str,
    ) -> anyhow::Result<Option<WorkerTransferGrantRecord>>;
    async fn mark_download_transfer_grant_consumed(
        &self,
        token_hash: &str,
        worker_id: &str,
        now_ms: i64,
    ) -> anyhow::Result<Option<WorkerTransferGrantRecord>>;
    async fn consume_upload_transfer_grant(
        &self,
        token_hash: &str,
        worker_id: &str,
        upload_receipt: &str,
        result_artifact_id: Option<&str>,
        now_ms: i64,
    ) -> anyhow::Result<Option<WorkerTransferGrantRecord>>;
    async fn revoke_transfer_grants_for_task(
        &self,
        worker_id: &str,
        task_id: &str,
    ) -> anyhow::Result<TransferGrantSweepResult>;

    async fn upsert_engine_spec_cache(
        &self,
        input: UpsertWorkerEngineSpecCache,
    ) -> anyhow::Result<WorkerEngineSpecCacheRecord>;
    async fn get_engine_spec_cache(
        &self,
        engine_id: &str,
        engine_tag: &str,
    ) -> anyhow::Result<Option<WorkerEngineSpecCacheRecord>>;
    async fn get_latest_engine_spec_cache(
        &self,
        engine_id: &str,
    ) -> anyhow::Result<Option<WorkerEngineSpecCacheRecord>>;

    async fn record_model_license_acceptance(
        &self,
        model_source_key: &str,
        license_id: &str,
        accepted_by: &str,
        now_ms: i64,
    ) -> anyhow::Result<WorkerModelLicenseAcceptanceRecord>;
    async fn get_model_license_acceptance(
        &self,
        model_source_key: &str,
        license_id: &str,
    ) -> anyhow::Result<Option<WorkerModelLicenseAcceptanceRecord>>;
    async fn list_model_license_acceptances(
        &self,
        model_source_key: Option<&str>,
    ) -> anyhow::Result<Vec<WorkerModelLicenseAcceptanceRecord>>;

    async fn create_download_job(
        &self,
        input: CreateWorkerModelDownloadJob,
        now_ms: i64,
    ) -> anyhow::Result<WorkerModelDownloadJobRecord>;
    async fn get_download_job(
        &self,
        job_id: &str,
    ) -> anyhow::Result<Option<WorkerModelDownloadJobRecord>>;
    async fn list_download_jobs(
        &self,
        worker_id: Option<&str>,
        statuses: Option<&[WorkerDownloadJobStatus]>,
    ) -> anyhow::Result<Vec<WorkerModelDownloadJobRecord>>;
    async fn update_download_job_progress(
        &self,
        job_id: &str,
        progress: UpdateDownloadJobProgress,
        now_ms: i64,
    ) -> anyhow::Result<Option<WorkerModelDownloadJobRecord>>;
    async fn transition_download_job(
        &self,
        job_id: &str,
        transition: TransitionDownloadJob,
        now_ms: i64,
    ) -> anyhow::Result<Option<WorkerModelDownloadJobRecord>>;

    async fn sweep_expired_enrollment_tokens(
        &self,
        now_ms: i64,
        inactive_cutoff_ms: i64,
        limit: u64,
    ) -> anyhow::Result<u64>;
    async fn sweep_expired_transfer_grants(
        &self,
        now_ms: i64,
        inactive_cutoff_ms: i64,
        limit: u64,
    ) -> anyhow::Result<TransferGrantSweepResult>;
    async fn sweep_expired_worker_credentials(
        &self,
        now_ms: i64,
        revoked_cutoff_ms: i64,
        limit: u64,
    ) -> anyhow::Result<u64>;
    async fn sweep_terminal_download_jobs(
        &self,
        finished_before_ms: i64,
        limit: u64,
    ) -> anyhow::Result<u64>;

    async fn upsert_worker_telemetry_bucket(
        &self,
        bucket: &WorkerTelemetryBucketRecord,
    ) -> anyhow::Result<()>;
    async fn list_worker_telemetry_buckets(
        &self,
        worker_id: &str,
        start_ms: i64,
        end_ms: i64,
    ) -> anyhow::Result<Vec<WorkerTelemetryBucketRecord>>;
    async fn sweep_worker_telemetry_buckets(
        &self,
        before_ms: i64,
        limit: u64,
    ) -> anyhow::Result<u64>;
}

/// Minimal storage surface required by Worker control-plane services.
pub trait WorkerStorage: Send + Sync {
    fn settings(&self) -> &dyn SettingsStore;
    fn workers(&self) -> &dyn WorkerStore;
}

pub type DynWorkerStorage = Arc<dyn WorkerStorage>;
