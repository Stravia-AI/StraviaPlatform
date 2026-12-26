//! PG 18 WorkerStore：边界保留 Worker 的毫秒时间戳，数据库使用 UTC TIMESTAMPTZ。
//! 同时涉及节点及其下属记录时先锁节点，多节点操作按 id 升序加锁。
use std::collections::HashSet;

use anyhow::Context;
use async_trait::async_trait;
use sqlx::types::Json;
use stravia_worker_contract::{
    HardwareSnapshot, ModelCapabilityMetadata, NodePolicy, RedactedSecret, RuntimeSnapshot,
    WorkerAdminState,
};

use super::{Connection, Pg18DomainStore, map_sqlx_error};
use chrono::{DateTime, Utc};
use stravia_runtime_contract::db::DbError;

// 仅读持久列，避免 PG 18 为下载记录求值虚拟列 progress_permille。
macro_rules! download_job_columns {
    () => {
        "id, worker_id, engine_id, worker_model_id, status, stage, request_spec_json, \
         total_bytes, downloaded_bytes, selected_mirror, retry_count, error_code, \
         error_message, created_at, updated_at, finished_at"
    };
}
mod credentials;
mod downloads;
mod telemetry;

use crate::error::{ResourceBlocker, ResourceInUseError};
use crate::storage::sql::worker_telemetry::{
    WorkerTelemetryBucketRow, WorkerTelemetryGpuBucketRow,
};
use crate::storage::traits::WorkerStore;
use stravia_worker::crypto::{
    generate_enrollment_token, generate_transfer_token, generate_worker_credential, new_uuid_v7,
    parse_worker_credential, sha256_hex, verify_secret_hash,
};
use stravia_worker::types::{
    admin_state_as_str, decode_model_source_metadata, deployment_mode_as_str,
    encode_model_source_metadata, install_state_as_str, normalize_non_empty, parse_admin_state,
    parse_deployment_mode, parse_install_state, validate_download_request_spec,
    validate_issue_transfer_grant, validate_json_object, validate_json_object_or_array,
};
use stravia_worker::{
    ConsumeEnrollmentResult, CreateManagedSidecarWorker, CreateWorker,
    CreateWorkerModelDownloadJob, DownloadTransferSource, EngineSpecSourceKind, IssueTransferGrant,
    IssuedEnrollmentToken, IssuedTransferGrant, IssuedWorkerCredential, ReportedWorkerModel,
    TransferDirection, TransferGrantStatus, TransferGrantSweepResult, TransitionDownloadJob,
    UpdateDownloadJobProgress, UpdateWorker, UpdateWorkerModelOperations,
    UpsertWorkerEngineSpecCache, VerifiedWorkerCredential, WorkerCredentialRecord,
    WorkerCredentialStatus, WorkerDeleteGuard, WorkerDownloadJobStage, WorkerDownloadJobStatus,
    WorkerEngineSpecCacheRecord, WorkerEnrollmentTokenRecord, WorkerListFilter,
    WorkerModelDownloadJobRecord, WorkerModelLicenseAcceptanceRecord, WorkerModelRecord,
    WorkerModelSelectionPolicy, WorkerRecord, WorkerTelemetryBucketRecord,
    WorkerTransferGrantRecord, token_hash_for_raw,
};

// PostgreSQL 的时间下界为儒略日 0；上界则由范围较窄的 chrono 限制。
const PG_MIN_MS: i64 = -2_440_588 * 86_400_000;

fn utc(ms: i64) -> anyhow::Result<DateTime<Utc>> {
    anyhow::ensure!(
        ms >= PG_MIN_MS,
        "worker timestamp before PostgreSQL epoch limit"
    );
    DateTime::from_timestamp_millis(ms).context("worker timestamp outside UTC range")
}

// 仅用于查询和清理。低于最小值的上界绑定 NULL，比较不匹配任何行，
// 不影响同一 WHERE 中其他 OR 分支。写入值仍须通过 utc 严格校验。
fn upper_bound(ms: i64) -> Option<DateTime<Utc>> {
    (ms >= PG_MIN_MS)
        .then(|| DateTime::from_timestamp_millis(ms).unwrap_or(DateTime::<Utc>::MAX_UTC))
}

#[derive(sqlx::FromRow)]
struct WorkerRow {
    id: String,
    deployment_mode: String,
    name: String,
    notes: String,
    tags: Json<Vec<String>>,
    admin_state: String,
    node_policy: Json<NodePolicy>,
    cost_config_json: Option<Json<serde_json::Value>>,
    hardware_snapshot: Option<Json<HardwareSnapshot>>,
    runtime_snapshot: Option<Json<RuntimeSnapshot>>,
    last_seen_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl WorkerRow {
    fn try_into_record(self) -> anyhow::Result<WorkerRecord> {
        Ok(WorkerRecord {
            id: self.id,
            deployment_mode: parse_deployment_mode(&self.deployment_mode)?,
            name: self.name,
            notes: self.notes,
            tags: self.tags.0,
            admin_state: parse_admin_state(&self.admin_state)?,
            node_policy: self.node_policy.0,
            cost_config_json: self.cost_config_json.map(|j| j.0),
            hardware_snapshot: self.hardware_snapshot.map(|j| j.0),
            runtime_snapshot: self.runtime_snapshot.map(|j| j.0),
            last_seen_at: self.last_seen_at.map(|t| t.timestamp_millis()),
            created_at: self.created_at.timestamp_millis(),
            updated_at: self.updated_at.timestamp_millis(),
        })
    }
}

#[derive(sqlx::FromRow)]
struct WorkerCredentialRow {
    key_id: String,
    worker_id: String,
    secret_hash: String,
    status: String,
    expires_at: Option<DateTime<Utc>>,
    #[sqlx(rename = "credential_created_at")]
    created_at: DateTime<Utc>,
    last_used_at: Option<DateTime<Utc>>,
}

impl WorkerCredentialRow {
    fn try_into_record(self) -> anyhow::Result<WorkerCredentialRecord> {
        Ok(WorkerCredentialRecord {
            key_id: self.key_id,
            worker_id: self.worker_id,
            secret_hash: self.secret_hash,
            status: WorkerCredentialStatus::parse(&self.status)?,
            expires_at: self.expires_at.map(|t| t.timestamp_millis()),
            created_at: self.created_at.timestamp_millis(),
            last_used_at: self.last_used_at.map(|t| t.timestamp_millis()),
        })
    }
}

#[derive(sqlx::FromRow)]
struct EnrollmentTokenRow {
    token_hash: String,
    worker_id: String,
    expires_at: DateTime<Utc>,
    consumed_at: Option<DateTime<Utc>>,
    revoked_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
}

impl From<EnrollmentTokenRow> for WorkerEnrollmentTokenRecord {
    fn from(row: EnrollmentTokenRow) -> Self {
        Self {
            token_hash: row.token_hash,
            worker_id: row.worker_id,
            expires_at: row.expires_at.timestamp_millis(),
            consumed_at: row.consumed_at.map(|t| t.timestamp_millis()),
            revoked_at: row.revoked_at.map(|t| t.timestamp_millis()),
            created_at: row.created_at.timestamp_millis(),
        }
    }
}

#[derive(sqlx::FromRow)]
struct WorkerModelRow {
    worker_id: String,
    engine_id: String,
    model_id: String,
    install_state: String,
    capabilities_json: Json<ModelCapabilityMetadata>,
    source_meta_json: Json<serde_json::Value>,
    disk_bytes: i64,
    last_reported_at: DateTime<Utc>,
    selection_policy: String,
    display_name: Option<String>,
    defaults_json: Json<serde_json::Value>,
    cost_config_json: Option<Json<serde_json::Value>>,
    updated_at: DateTime<Utc>,
}

impl WorkerModelRow {
    fn try_into_record(self) -> anyhow::Result<WorkerModelRecord> {
        Ok(WorkerModelRecord {
            worker_id: self.worker_id,
            engine_id: self.engine_id,
            model_id: self.model_id,
            install_state: parse_install_state(&self.install_state)?,
            capabilities: self.capabilities_json.0,
            source: decode_model_source_metadata(self.source_meta_json.0)?,
            disk_bytes: u64::try_from(self.disk_bytes)?,
            last_reported_at: self.last_reported_at.timestamp_millis(),
            selection_policy: WorkerModelSelectionPolicy::parse(&self.selection_policy)?,
            display_name: self.display_name,
            defaults_json: self.defaults_json.0,
            cost_config_json: self.cost_config_json.map(|j| j.0),
            updated_at: self.updated_at.timestamp_millis(),
        })
    }
}

#[derive(sqlx::FromRow)]
struct TransferGrantRow {
    token_hash: String,
    direction: String,
    worker_id: String,
    task_id: String,
    principal: Option<String>,
    source_kind: Option<String>,
    artifact_id: Option<String>,
    ephemeral_key: Option<String>,
    max_bytes: Option<i64>,
    allowed_mime_prefixes_json: Option<Json<Vec<String>>>,
    status: String,
    upload_receipt: Option<String>,
    result_artifact_id: Option<String>,
    expires_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
    consumed_at: Option<DateTime<Utc>>,
}

impl TransferGrantRow {
    fn try_into_record(self) -> anyhow::Result<WorkerTransferGrantRecord> {
        let direction = TransferDirection::parse(&self.direction)?;
        let source = match (
            self.source_kind.as_deref(),
            self.artifact_id,
            self.ephemeral_key,
        ) {
            (Some("artifact"), Some(artifact_id), None) => {
                Some(DownloadTransferSource::Artifact { artifact_id })
            }
            (Some("ephemeral_file"), None, Some(ephemeral_key)) => {
                Some(DownloadTransferSource::EphemeralFile { ephemeral_key })
            }
            (None, None, None) => None,
            _ => {
                anyhow::bail!("corrupt worker_transfer_grants source");
            }
        };
        Ok(WorkerTransferGrantRecord {
            token_hash: self.token_hash,
            direction,
            worker_id: self.worker_id,
            task_id: self.task_id,
            principal: self.principal,
            source,
            max_bytes: self
                .max_bytes
                .map(|v| u64::try_from(v).context("negative max_bytes"))
                .transpose()?,
            allowed_mime_prefixes: self.allowed_mime_prefixes_json.map(|j| j.0),
            status: TransferGrantStatus::parse(&self.status)?,
            upload_receipt: self.upload_receipt,
            result_artifact_id: self.result_artifact_id,
            expires_at: self.expires_at.timestamp_millis(),
            created_at: self.created_at.timestamp_millis(),
            consumed_at: self.consumed_at.map(|t| t.timestamp_millis()),
        })
    }
}

#[derive(sqlx::FromRow)]
struct EngineSpecCacheRow {
    engine_id: String,
    engine_tag: String,
    specs_json: Json<serde_json::Value>,
    licenses_json: Json<serde_json::Value>,
    etag: Option<String>,
    source_kind: String,
    fetched_at: DateTime<Utc>,
}

impl EngineSpecCacheRow {
    fn try_into_record(self) -> anyhow::Result<WorkerEngineSpecCacheRecord> {
        Ok(WorkerEngineSpecCacheRecord {
            engine_id: self.engine_id,
            engine_tag: self.engine_tag,
            specs_json: self.specs_json.0,
            licenses_json: self.licenses_json.0,
            etag: self.etag,
            source_kind: EngineSpecSourceKind::parse(&self.source_kind)?,
            fetched_at: self.fetched_at.timestamp_millis(),
        })
    }
}

#[derive(sqlx::FromRow)]
struct LicenseAcceptanceRow {
    model_source_key: String,
    license_id: String,
    accepted_by: String,
    accepted_at: DateTime<Utc>,
}

impl From<LicenseAcceptanceRow> for WorkerModelLicenseAcceptanceRecord {
    fn from(row: LicenseAcceptanceRow) -> Self {
        Self {
            model_source_key: row.model_source_key,
            license_id: row.license_id,
            accepted_by: row.accepted_by,
            accepted_at: row.accepted_at.timestamp_millis(),
        }
    }
}

#[derive(sqlx::FromRow)]
struct DownloadJobRow {
    id: String,
    worker_id: String,
    engine_id: String,
    worker_model_id: String,
    status: String,
    stage: Option<String>,
    request_spec_json: Json<serde_json::Value>,
    total_bytes: i64,
    downloaded_bytes: i64,
    selected_mirror: Option<String>,
    retry_count: i32,
    error_code: Option<String>,
    error_message: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    finished_at: Option<DateTime<Utc>>,
}

impl DownloadJobRow {
    fn try_into_record(self) -> anyhow::Result<WorkerModelDownloadJobRecord> {
        Ok(WorkerModelDownloadJobRecord {
            id: self.id,
            worker_id: self.worker_id,
            engine_id: self.engine_id,
            worker_model_id: self.worker_model_id,
            status: WorkerDownloadJobStatus::parse(&self.status)?,
            stage: self
                .stage
                .as_deref()
                .map(WorkerDownloadJobStage::parse)
                .transpose()?,
            request_spec_json: self.request_spec_json.0,
            total_bytes: u64::try_from(self.total_bytes)?,
            downloaded_bytes: u64::try_from(self.downloaded_bytes)?,
            selected_mirror: self.selected_mirror,
            retry_count: u32::try_from(self.retry_count)?,
            error_code: self.error_code,
            error_message: self.error_message,
            created_at: self.created_at.timestamp_millis(),
            updated_at: self.updated_at.timestamp_millis(),
            finished_at: self.finished_at.map(|t| t.timestamp_millis()),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct WorkerReplicaRoute {
    pub worker_id: String,
    pub replica_id: String,
    pub internal_addr: String,
    pub updated_at: DateTime<Utc>,
}

impl Pg18DomainStore {
    /// 管理端显式比较并交换；与 WorkerStore 的无条件补丁语义分开。
    pub async fn transition_worker_state(
        &self,
        worker_id: &str,
        expected: WorkerAdminState,
        next: WorkerAdminState,
    ) -> anyhow::Result<Option<(WorkerAdminState, WorkerAdminState)>> {
        let change: Option<(String, String)> = sqlx::query_as(
            "UPDATE workers SET admin_state=$3, updated_at=clock_timestamp() \
             WHERE id=$1 AND admin_state=$2 AND admin_state<>$3 \
             RETURNING OLD.admin_state, NEW.admin_state",
        )
        .bind(worker_id)
        .bind(admin_state_as_str(expected))
        .bind(admin_state_as_str(next))
        .fetch_optional(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        change
            .map(|(old, new)| Ok((parse_admin_state(&old)?, parse_admin_state(&new)?)))
            .transpose()
    }

    /// 节点和租约先于路由加锁，地址取自存活租约而非连接方的声明。
    pub async fn register_worker_route(
        &self,
        worker_id: &str,
        replica_id: &str,
    ) -> anyhow::Result<Option<WorkerReplicaRoute>> {
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        lock_worker(&mut tx, worker_id).await?;
        let route = sqlx::query_as("INSERT INTO worker_replica_routes(worker_id,replica_id,internal_addr,updated_at) \
            SELECT $1,replica_id,internal_addr,clock_timestamp() FROM replica_leases \
            WHERE replica_id=$2 AND expires_at>clock_timestamp() AND length(btrim(internal_addr)) > 0 FOR KEY SHARE \
            ON CONFLICT(worker_id) DO UPDATE SET replica_id=EXCLUDED.replica_id, \
            internal_addr=EXCLUDED.internal_addr,updated_at=EXCLUDED.updated_at RETURNING *")
            .bind(worker_id).bind(replica_id).fetch_optional(&mut *tx).await.map_err(map_sqlx_error)?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(route)
    }

    /// 旧副本的迟到心跳不得重新夺回迁移后的路由。
    pub async fn heartbeat_worker_route(
        &self,
        worker_id: &str,
        replica_id: &str,
    ) -> anyhow::Result<bool> {
        let result = sqlx::query(
            "UPDATE worker_replica_routes r SET updated_at=clock_timestamp() \
            FROM replica_leases l WHERE r.worker_id=$1 AND r.replica_id=$2 \
            AND l.replica_id=r.replica_id AND l.expires_at>clock_timestamp()",
        )
        .bind(worker_id)
        .bind(replica_id)
        .execute(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn worker_route(
        &self,
        worker_id: &str,
        fresh_since: DateTime<Utc>,
    ) -> anyhow::Result<Option<WorkerReplicaRoute>> {
        Ok(sqlx::query_as(
            "SELECT r.* FROM worker_replica_routes r JOIN replica_leases l USING(replica_id) \
            WHERE worker_id=$1 AND r.updated_at >= $2 AND l.expires_at>clock_timestamp()",
        )
        .bind(worker_id)
        .bind(fresh_since)
        .fetch_optional(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?)
    }

    /// 租约删除由 FK 级联；这里清除仍存活副本上已断开的连接。
    pub async fn sweep_worker_routes(&self, fresh_since: DateTime<Utc>) -> anyhow::Result<u64> {
        Ok(sqlx::query(
            "WITH stale AS (SELECT worker_id FROM worker_replica_routes \
            WHERE updated_at<$1 ORDER BY worker_id FOR UPDATE SKIP LOCKED) \
            DELETE FROM worker_replica_routes r USING stale WHERE r.worker_id=stale.worker_id",
        )
        .bind(fresh_since)
        .execute(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?
        .rows_affected())
    }
}

async fn lock_worker(conn: &mut Connection, worker_id: &str) -> anyhow::Result<()> {
    sqlx::query("SELECT id FROM workers WHERE id=$1 FOR UPDATE")
        .bind(worker_id)
        .execute(conn)
        .await
        .map_err(map_sqlx_error)?;
    Ok(())
}

async fn collect_pg_worker_blockers(
    conn: &mut Connection,
    worker_id: &str,
) -> anyhow::Result<Vec<ResourceBlocker>> {
    let rows: Vec<(String, Option<String>, String)> = sqlx::query_as(
        "SELECT m.model_id, b.worker_engine_id, b.model \
         FROM model_backends b \
         JOIN models m ON m.id = b.model_id \
         WHERE b.backend_kind = 'worker' AND b.worker_id = $1 \
         ORDER BY m.model_id ASC, b.id ASC",
    )
    .bind(worker_id)
    .fetch_all(conn)
    .await
    .map_err(map_sqlx_error)?;
    let mut seen = std::collections::HashSet::new();
    Ok(rows
        .into_iter()
        .filter(|(route_model_id, _, _)| seen.insert(route_model_id.clone()))
        .map(|(route_model_id, engine_id, model)| ResourceBlocker {
            kind: "route".to_owned(),
            id: route_model_id.clone(),
            label: route_model_id,
            detail: Some(format!(
                "worker_engine={}, model={model}",
                engine_id.as_deref().unwrap_or("")
            )),
        })
        .collect())
}

impl stravia_worker::WorkerStorage for Pg18DomainStore {
    fn settings(&self) -> &dyn super::SettingsStore {
        self
    }

    fn workers(&self) -> &dyn WorkerStore {
        self
    }
}

#[async_trait]
impl WorkerStore for Pg18DomainStore {
    async fn create_worker(&self, mut input: CreateWorker) -> anyhow::Result<WorkerRecord> {
        let name = normalize_non_empty(&input.name, "worker name")?;
        input.cost_config_json = input.cost_config_json.filter(|v| !v.is_null());
        if let Some(cost) = input.cost_config_json.as_ref() {
            validate_json_object(cost, "cost_config_json")?;
        }
        let id = new_uuid_v7();
        let row = sqlx::query_as::<_, WorkerRow>(
            "INSERT INTO workers (id, deployment_mode, name, notes, tags, admin_state, node_policy, cost_config_json) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING *",
        )
        .bind(&id)
        .bind(deployment_mode_as_str(input.deployment_mode))
        .bind(&name)
        .bind(&input.notes)
        .bind(Json(&input.tags))
        .bind(admin_state_as_str(input.admin_state))
        .bind(Json(&input.node_policy))
        .bind(input.cost_config_json.as_ref().map(Json))
        .fetch_one(self.pool.primary())
        .await.map_err(map_sqlx_error)?;
        row.try_into_record()
    }

    async fn get_or_create_managed_sidecar(
        &self,
        input: CreateManagedSidecarWorker,
    ) -> anyhow::Result<WorkerRecord> {
        let name = normalize_non_empty(&input.name, "worker name")?;
        if let Some(existing) = sqlx::query_as::<_, WorkerRow>(
            "SELECT * FROM workers WHERE deployment_mode = 'managed_sidecar'",
        )
        .fetch_optional(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?
        {
            return existing.try_into_record();
        }
        let id = new_uuid_v7();
        sqlx::query(
            "INSERT INTO workers (id, deployment_mode, name, notes, tags, admin_state, node_policy) \
             VALUES ($1, 'managed_sidecar', $2, $3, $4, $5, $6) \
             ON CONFLICT (deployment_mode) WHERE deployment_mode = 'managed_sidecar' DO NOTHING",
        )
        .bind(&id)
        .bind(&name)
        .bind(&input.notes)
        .bind(Json(&input.tags))
        .bind(admin_state_as_str(input.admin_state))
        .bind(Json(&input.node_policy))
        .execute(self.pool.primary())
        .await.map_err(map_sqlx_error)?;
        let row = sqlx::query_as::<_, WorkerRow>(
            "SELECT * FROM workers WHERE deployment_mode = 'managed_sidecar'",
        )
        .fetch_one(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        row.try_into_record()
    }

    async fn get_worker(&self, worker_id: &str) -> anyhow::Result<Option<WorkerRecord>> {
        let row = sqlx::query_as::<_, WorkerRow>("SELECT * FROM workers WHERE id = $1")
            .bind(worker_id)
            .fetch_optional(self.pool.primary())
            .await
            .map_err(map_sqlx_error)?;
        row.map(WorkerRow::try_into_record).transpose()
    }

    async fn list_workers(&self, filter: WorkerListFilter) -> anyhow::Result<Vec<WorkerRecord>> {
        let rows = sqlx::query_as::<_, WorkerRow>(
            "SELECT * FROM workers WHERE ($1::text IS NULL OR deployment_mode=$1) \
             AND ($2::text[] IS NULL OR admin_state=ANY($2)) ORDER BY created_at,id",
        )
        .bind(filter.deployment_mode.map(deployment_mode_as_str))
        .bind(filter.admin_states.map(|states| {
            states
                .into_iter()
                .map(admin_state_as_str)
                .collect::<Vec<_>>()
        }))
        .fetch_all(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        rows.into_iter().map(WorkerRow::try_into_record).collect()
    }

    async fn switch_remote_worker(
        &self,
        current_id: &str,
        target_id: &str,
    ) -> anyhow::Result<Option<(WorkerRecord, WorkerRecord)>> {
        if current_id == target_id {
            return Ok(None);
        }
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        // 反向切换也按同一顺序锁定；再锁凭据，与轮换的锁顺序一致。
        sqlx::query("SELECT id FROM workers WHERE id IN ($1, $2) ORDER BY id FOR NO KEY UPDATE")
            .bind(current_id)
            .bind(target_id)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;
        let credential = sqlx::query(
            "SELECT 1 FROM worker_credentials WHERE worker_id = $1 AND status = 'active' \
             AND (expires_at IS NULL OR expires_at > clock_timestamp()) LIMIT 1 FOR UPDATE",
        )
        .bind(target_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        if credential.is_none() {
            return Ok(None);
        }
        let Some(target) = sqlx::query_as::<_, WorkerRow>(
            "UPDATE workers SET admin_state = 'active', updated_at = clock_timestamp() \
             WHERE id = $1 AND deployment_mode = 'remote' \
             AND admin_state IN ('active', 'draining', 'disabled') RETURNING *",
        )
        .bind(target_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx_error)?
        else {
            return Ok(None);
        };
        let Some(current) = sqlx::query_as::<_, WorkerRow>(
            "UPDATE workers SET admin_state = 'disabled', updated_at = clock_timestamp() \
             WHERE id = $1 AND deployment_mode = 'remote' \
             AND admin_state IN ('active', 'draining') RETURNING *",
        )
        .bind(current_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx_error)?
        else {
            return Ok(None);
        };
        let pair = (current.try_into_record()?, target.try_into_record()?);
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(Some(pair))
    }

    async fn update_worker(
        &self,
        worker_id: &str,
        mut input: UpdateWorker,
    ) -> anyhow::Result<Option<WorkerRecord>> {
        if let Some(name) = input.name.as_deref() {
            normalize_non_empty(name, "worker name")?;
        }
        input.cost_config_json = input
            .cost_config_json
            .map(|cost| cost.filter(|v| !v.is_null()));
        if let Some(Some(cost)) = &input.cost_config_json {
            validate_json_object(cost, "cost_config_json")?;
        }
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        let Some(current) =
            sqlx::query_as::<_, WorkerRow>("SELECT * FROM workers WHERE id = $1 FOR UPDATE")
                .bind(worker_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_sqlx_error)?
        else {
            return Ok(None);
        };
        let mut current = current.try_into_record()?;
        input.apply_policy(&mut current.node_policy);
        if let Some(name) = input.name {
            current.name = normalize_non_empty(&name, "worker name")?;
        }
        if let Some(notes) = input.notes {
            current.notes = notes;
        }
        if let Some(tags) = input.tags {
            current.tags = tags;
        }
        if let Some(admin_state) = input.admin_state {
            current.admin_state = admin_state;
        }
        if let Some(cost_config_json) = input.cost_config_json {
            current.cost_config_json = cost_config_json;
        }
        let updated = sqlx::query_as::<_, WorkerRow>(
            "UPDATE workers \
             SET name = $1, notes = $2, tags = $3, admin_state = $4, node_policy = $5, \
                 cost_config_json = $6, updated_at = clock_timestamp() \
             WHERE id = $7 \
             RETURNING *",
        )
        .bind(&current.name)
        .bind(&current.notes)
        .bind(Json(&current.tags))
        .bind(admin_state_as_str(current.admin_state))
        .bind(Json(&current.node_policy))
        .bind(current.cost_config_json.as_ref().map(Json))
        .bind(worker_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(Some(updated.try_into_record()?))
    }

    async fn set_extension_policy(
        &self,
        worker_id: &str,
        namespace: &str,
        policy: serde_json::Value,
    ) -> anyhow::Result<Option<WorkerRecord>> {
        let namespace = normalize_non_empty(namespace, "worker extension namespace")?;
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        // 在 UPDATE 的行锁下合并当前值；空策略序列化时省略 extension_policies。
        let updated = sqlx::query_as::<_, WorkerRow>(
            "UPDATE workers SET node_policy = jsonb_set(node_policy, '{extension_policies}', \
                COALESCE(node_policy->'extension_policies', '{}'::jsonb) \
                || jsonb_build_object($1::text, $2::jsonb)), updated_at = clock_timestamp() \
             WHERE id = $3 RETURNING *",
        )
        .bind(namespace)
        .bind(Json(policy))
        .bind(worker_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx_error)?
        .map(WorkerRow::try_into_record)
        .transpose()?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(updated)
    }

    async fn update_worker_snapshots(
        &self,
        worker_id: &str,
        hardware_snapshot: Option<&HardwareSnapshot>,
        runtime_snapshot: Option<&RuntimeSnapshot>,
        last_seen_at: Option<i64>,
    ) -> anyhow::Result<bool> {
        let res = sqlx::query(
            "UPDATE workers \
             SET hardware_snapshot = COALESCE($1, hardware_snapshot), \
                 runtime_snapshot = COALESCE($2, runtime_snapshot), \
                 last_seen_at = COALESCE($3, last_seen_at), \
                 updated_at = clock_timestamp() \
             WHERE id = $4",
        )
        .bind(hardware_snapshot.map(Json))
        .bind(runtime_snapshot.map(Json))
        .bind(last_seen_at.map(utc).transpose()?)
        .bind(worker_id)
        .execute(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        Ok(res.rows_affected() == 1)
    }

    async fn find_worker_delete_blockers(
        &self,
        worker_id: &str,
    ) -> anyhow::Result<Vec<ResourceBlocker>> {
        let mut conn = self
            .pool
            .primary()
            .acquire()
            .await
            .map_err(map_sqlx_error)?;
        collect_pg_worker_blockers(&mut conn, worker_id).await
    }

    async fn delete_worker(
        &self,
        worker_id: &str,
        guard: &dyn WorkerDeleteGuard,
    ) -> anyhow::Result<bool> {
        let guard_blockers = guard.check_delete(worker_id).await?;
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        let exists: Option<String> =
            sqlx::query_scalar("SELECT id FROM workers WHERE id = $1 FOR UPDATE")
                .bind(worker_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_sqlx_error)?;
        if exists.is_none() {
            return Ok(false);
        }
        let mut blockers = collect_pg_worker_blockers(&mut tx, worker_id).await?;
        blockers.extend(guard_blockers);
        if !blockers.is_empty() {
            return Err(ResourceInUseError::new("worker is still referenced", blockers).into());
        }
        let deleted = match sqlx::query("DELETE FROM workers WHERE id = $1")
            .bind(worker_id)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx_error)
        {
            Ok(result) => result,
            Err(DbError::ForeignKeyViolation { message, .. }) => {
                tx.rollback().await.map_err(map_sqlx_error)?;
                let mut blockers = self.find_worker_delete_blockers(worker_id).await?;
                if blockers.is_empty() {
                    blockers.push(ResourceBlocker {
                        kind: "route".into(),
                        id: worker_id.into(),
                        label: "worker_reference".into(),
                        detail: Some(message),
                    });
                }
                return Err(ResourceInUseError::new("worker is still referenced", blockers).into());
            }
            Err(err) => return Err(err.into()),
        };
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(deleted.rows_affected() == 1)
    }

    async fn issue_enrollment_token(
        &self,
        worker_id: &str,
        ttl_ms: i64,
        now: i64,
    ) -> anyhow::Result<IssuedEnrollmentToken> {
        credentials::issue_enrollment_token(self, worker_id, ttl_ms, now).await
    }

    async fn enrollment_targets(&self) -> anyhow::Result<Vec<(String, String)>> {
        Ok(sqlx::query_as("SELECT t.worker_id, t.token_hash FROM worker_enrollment_tokens t JOIN workers w ON w.id = t.worker_id")
            .fetch_all(self.pool.primary()).await.map_err(map_sqlx_error)?)
    }

    async fn list_enrollment_tokens(
        &self,
        worker_id: &str,
    ) -> anyhow::Result<Vec<WorkerEnrollmentTokenRecord>> {
        let rows = sqlx::query_as::<_, EnrollmentTokenRow>(
            "SELECT token_hash, worker_id, expires_at, consumed_at, revoked_at, created_at \
             FROM worker_enrollment_tokens \
             WHERE worker_id = $1 \
             ORDER BY created_at DESC, token_hash ASC",
        )
        .bind(worker_id)
        .fetch_all(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    async fn revoke_enrollment_token(&self, token_hash: &str, now: i64) -> anyhow::Result<bool> {
        let res = sqlx::query(
            "UPDATE worker_enrollment_tokens \
             SET revoked_at = $1 \
             WHERE token_hash = $2 AND consumed_at IS NULL AND revoked_at IS NULL",
        )
        .bind(utc(now)?)
        .bind(token_hash)
        .execute(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        Ok(res.rows_affected() == 1)
    }

    async fn revoke_all_enrollment_tokens(&self, worker_id: &str, now: i64) -> anyhow::Result<u64> {
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        lock_worker(&mut tx, worker_id).await?;
        let res = sqlx::query(
            "UPDATE worker_enrollment_tokens \
             SET revoked_at = $1 \
             WHERE worker_id = $2 AND consumed_at IS NULL AND revoked_at IS NULL",
        )
        .bind(utc(now)?)
        .bind(worker_id)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(res.rows_affected())
    }

    async fn consume_enrollment_token(
        &self,
        raw_token: &str,
        now: i64,
    ) -> anyhow::Result<Option<ConsumeEnrollmentResult>> {
        credentials::consume_enrollment_token(self, raw_token, now).await
    }

    async fn list_worker_credentials(
        &self,
        worker_id: &str,
    ) -> anyhow::Result<Vec<WorkerCredentialRecord>> {
        let rows = sqlx::query_as::<_, WorkerCredentialRow>(
            "SELECT key_id, worker_id, secret_hash, status, expires_at, created_at AS credential_created_at, last_used_at \
             FROM worker_credentials \
             WHERE worker_id = $1 \
             ORDER BY created_at DESC, key_id ASC",
        )
        .bind(worker_id)
        .fetch_all(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        rows.into_iter()
            .map(WorkerCredentialRow::try_into_record)
            .collect()
    }

    async fn verify_worker_credential(
        &self,
        raw_credential: &str,
        now: i64,
        touch_last_used: bool,
    ) -> anyhow::Result<Option<VerifiedWorkerCredential>> {
        credentials::verify_worker_credential(self, raw_credential, now, touch_last_used).await
    }

    async fn rotate_worker_credential(
        &self,
        worker_id: &str,
        grace_ms: i64,
        now: i64,
    ) -> anyhow::Result<IssuedWorkerCredential> {
        credentials::rotate_worker_credential(self, worker_id, grace_ms, now).await
    }

    async fn confirm_worker_credential_rotation(
        &self,
        worker_id: &str,
        active_key_id: &str,
    ) -> anyhow::Result<bool> {
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        lock_worker(&mut tx, worker_id).await?;
        let active: Option<String> = sqlx::query_scalar(
            "SELECT key_id FROM worker_credentials \
             WHERE worker_id = $1 AND key_id = $2 AND status = 'active' FOR UPDATE",
        )
        .bind(worker_id)
        .bind(active_key_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        if active.is_none() {
            return Ok(false);
        }
        sqlx::query(
            "UPDATE worker_credentials SET status = 'revoked' \
             WHERE worker_id = $1 AND status = 'retiring'",
        )
        .bind(worker_id)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(true)
    }

    async fn revoke_all_worker_credentials(&self, worker_id: &str) -> anyhow::Result<u64> {
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        lock_worker(&mut tx, worker_id).await?;
        let res = sqlx::query(
            "UPDATE worker_credentials SET status = 'revoked' \
             WHERE worker_id = $1 AND status <> 'revoked'",
        )
        .bind(worker_id)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(res.rows_affected())
    }

    async fn sync_worker_models(
        &self,
        worker_id: &str,
        reported: &[ReportedWorkerModel],
        now: i64,
    ) -> anyhow::Result<Vec<WorkerModelRecord>> {
        let mut reported_keys = HashSet::with_capacity(reported.len());
        let mut normalized = Vec::with_capacity(reported.len());
        for item in reported {
            let engine_id = normalize_non_empty(&item.engine_id, "engine_id")?;
            let model_id = normalize_non_empty(&item.model_id, "model_id")?;
            anyhow::ensure!(
                reported_keys.insert((engine_id.clone(), model_id.clone())),
                "duplicate reported worker model for ({engine_id}, {model_id})"
            );
            let source_meta = encode_model_source_metadata(item.source.as_ref())?;
            let disk_bytes = i64::try_from(item.disk_bytes).context("disk_bytes overflow")?;
            normalized.push((engine_id, model_id, item, source_meta, disk_bytes));
        }

        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        let exists: Option<String> =
            sqlx::query_scalar("SELECT id FROM workers WHERE id = $1 FOR UPDATE")
                .bind(worker_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_sqlx_error)?;
        anyhow::ensure!(exists.is_some(), "worker not found: {worker_id}");

        for (engine_id, model_id, item, source_meta, disk_bytes) in &normalized {
            sqlx::query(
                "INSERT INTO worker_models \
                 (worker_id, engine_id, model_id, install_state, capabilities_json, \
                  source_meta_json, disk_bytes, last_reported_at, updated_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
                 ON CONFLICT (worker_id, engine_id, model_id) DO UPDATE SET \
                   install_state = EXCLUDED.install_state, \
                   capabilities_json = EXCLUDED.capabilities_json, \
                   source_meta_json = EXCLUDED.source_meta_json, \
                   disk_bytes = EXCLUDED.disk_bytes, \
                   last_reported_at = EXCLUDED.last_reported_at, \
                   updated_at = EXCLUDED.updated_at",
            )
            .bind(worker_id)
            .bind(engine_id)
            .bind(model_id)
            .bind(install_state_as_str(item.install_state))
            .bind(Json(&item.capabilities))
            .bind(Json(source_meta))
            .bind(*disk_bytes)
            .bind(utc(item.last_reported_at)?)
            .bind(utc(now)?)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;
        }

        let existing_keys: Vec<(String, String)> = sqlx::query_as(
            "SELECT engine_id, model_id FROM worker_models WHERE worker_id = $1 ORDER BY engine_id, model_id FOR UPDATE",
        )
        .bind(worker_id)
        .fetch_all(&mut *tx)
        .await.map_err(map_sqlx_error)?;
        for (eid, mid) in existing_keys {
            if !reported_keys.contains(&(eid.clone(), mid.clone())) {
                sqlx::query(
                    "UPDATE worker_models \
                     SET install_state = 'unavailable', updated_at = $1 \
                     WHERE worker_id = $2 AND engine_id = $3 AND model_id = $4",
                )
                .bind(utc(now)?)
                .bind(worker_id)
                .bind(&eid)
                .bind(&mid)
                .execute(&mut *tx)
                .await
                .map_err(map_sqlx_error)?;
            }
        }

        let rows = sqlx::query_as::<_, WorkerModelRow>(
            "SELECT * FROM worker_models WHERE worker_id = $1 ORDER BY engine_id ASC, model_id ASC",
        )
        .bind(worker_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        tx.commit().await.map_err(map_sqlx_error)?;
        rows.into_iter()
            .map(WorkerModelRow::try_into_record)
            .collect()
    }

    async fn list_worker_models(
        &self,
        worker_id: Option<&str>,
        engine_id: Option<&str>,
    ) -> anyhow::Result<Vec<WorkerModelRecord>> {
        let rows = sqlx::query_as::<_, WorkerModelRow>("SELECT * FROM worker_models WHERE ($1::text IS NULL OR worker_id=$1) AND ($2::text IS NULL OR engine_id=$2) ORDER BY worker_id,engine_id,model_id")
            .bind(worker_id).bind(engine_id)
            .fetch_all(self.pool.primary())
            .await.map_err(map_sqlx_error)?;
        rows.into_iter()
            .map(WorkerModelRow::try_into_record)
            .collect()
    }

    async fn get_worker_model(
        &self,
        worker_id: &str,
        engine_id: &str,
        model_id: &str,
    ) -> anyhow::Result<Option<WorkerModelRecord>> {
        let row = sqlx::query_as::<_, WorkerModelRow>(
            "SELECT * FROM worker_models WHERE worker_id = $1 AND engine_id = $2 AND model_id = $3",
        )
        .bind(worker_id)
        .bind(engine_id)
        .bind(model_id)
        .fetch_optional(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        row.map(WorkerModelRow::try_into_record).transpose()
    }

    async fn update_worker_model_operations(
        &self,
        worker_id: &str,
        engine_id: &str,
        model_id: &str,
        mut patch: UpdateWorkerModelOperations,
        now: i64,
    ) -> anyhow::Result<Option<WorkerModelRecord>> {
        let display_name_patch = match patch.display_name {
            Some(Some(raw)) => Some(Some(normalize_non_empty(&raw, "display_name")?)),
            Some(None) => Some(None),
            None => None,
        };
        if let Some(defaults) = &mut patch.defaults_json {
            if defaults.is_null() {
                *defaults = serde_json::json!({});
            }
            validate_json_object(defaults, "defaults_json")?;
        }
        patch.cost_config_json = patch
            .cost_config_json
            .map(|cost| cost.filter(|v| !v.is_null()));
        if let Some(Some(cost)) = &patch.cost_config_json {
            validate_json_object(cost, "cost_config_json")?;
        }
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        let Some(row) = sqlx::query_as::<_, WorkerModelRow>(
            "SELECT * FROM worker_models \
             WHERE worker_id = $1 AND engine_id = $2 AND model_id = $3 FOR UPDATE",
        )
        .bind(worker_id)
        .bind(engine_id)
        .bind(model_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx_error)?
        else {
            return Ok(None);
        };
        let mut current = row.try_into_record()?;
        if let Some(policy) = patch.selection_policy {
            current.selection_policy = policy;
        }
        if let Some(display_name) = display_name_patch {
            current.display_name = display_name;
        }
        if let Some(defaults) = patch.defaults_json {
            current.defaults_json = defaults;
        }
        if let Some(cost) = patch.cost_config_json {
            current.cost_config_json = cost;
        }
        let updated = sqlx::query_as::<_, WorkerModelRow>(
            "UPDATE worker_models \
             SET selection_policy = $1, display_name = $2, defaults_json = $3, \
                 cost_config_json = $4, updated_at = $5 \
             WHERE worker_id = $6 AND engine_id = $7 AND model_id = $8 \
             RETURNING *",
        )
        .bind(current.selection_policy.as_str())
        .bind(&current.display_name)
        .bind(Json(&current.defaults_json))
        .bind(current.cost_config_json.as_ref().map(Json))
        .bind(utc(now)?)
        .bind(worker_id)
        .bind(engine_id)
        .bind(model_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(Some(updated.try_into_record()?))
    }

    async fn find_worker_model_delete_blockers(
        &self,
        worker_id: &str,
        engine_id: &str,
        model_id: &str,
    ) -> anyhow::Result<Vec<ResourceBlocker>> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT DISTINCT m.model_id \
             FROM model_backends b \
             JOIN models m ON m.id = b.model_id \
             WHERE b.backend_kind = 'worker' \
               AND b.worker_id = $1 \
               AND b.worker_engine_id = $2 \
               AND b.model = $3 \
             ORDER BY m.model_id ASC",
        )
        .bind(worker_id)
        .bind(engine_id)
        .bind(model_id)
        .fetch_all(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        Ok(rows
            .into_iter()
            .map(|(route_model_id,)| ResourceBlocker {
                kind: "route".to_owned(),
                id: route_model_id.clone(),
                label: route_model_id,
                detail: Some(format!("worker={worker_id}, engine={engine_id}")),
            })
            .collect())
    }

    async fn issue_transfer_grant(
        &self,
        input: IssueTransferGrant,
        now: i64,
    ) -> anyhow::Result<IssuedTransferGrant> {
        credentials::issue_transfer_grant(self, input, now).await
    }

    async fn get_transfer_grant_by_token(
        &self,
        raw_token: &str,
    ) -> anyhow::Result<Option<WorkerTransferGrantRecord>> {
        self.get_transfer_grant_by_hash(&token_hash_for_raw(raw_token))
            .await
    }

    async fn get_transfer_grant_by_hash(
        &self,
        token_hash: &str,
    ) -> anyhow::Result<Option<WorkerTransferGrantRecord>> {
        let row = sqlx::query_as::<_, TransferGrantRow>(
            "SELECT * FROM worker_transfer_grants WHERE token_hash = $1",
        )
        .bind(token_hash)
        .fetch_optional(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        row.map(TransferGrantRow::try_into_record).transpose()
    }

    async fn get_transfer_grant_by_upload_receipt(
        &self,
        upload_receipt: &str,
    ) -> anyhow::Result<Option<WorkerTransferGrantRecord>> {
        let row = sqlx::query_as::<_, TransferGrantRow>(
            "SELECT * FROM worker_transfer_grants WHERE upload_receipt = $1",
        )
        .bind(upload_receipt)
        .fetch_optional(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        row.map(TransferGrantRow::try_into_record).transpose()
    }

    async fn mark_download_transfer_grant_consumed(
        &self,
        token_hash: &str,
        worker_id: &str,
        now: i64,
    ) -> anyhow::Result<Option<WorkerTransferGrantRecord>> {
        let row = sqlx::query_as::<_, TransferGrantRow>(
            "UPDATE worker_transfer_grants \
             SET status = 'consumed', consumed_at = $1 \
             WHERE token_hash = $2 AND worker_id = $3 AND direction = 'download' \
               AND status = 'active' AND expires_at > $4 \
             RETURNING *",
        )
        .bind(utc(now)?)
        .bind(token_hash)
        .bind(worker_id)
        .bind(utc(now)?)
        .fetch_optional(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        row.map(TransferGrantRow::try_into_record).transpose()
    }

    async fn consume_upload_transfer_grant(
        &self,
        token_hash: &str,
        worker_id: &str,
        upload_receipt: &str,
        result_artifact_id: Option<&str>,
        now: i64,
    ) -> anyhow::Result<Option<WorkerTransferGrantRecord>> {
        let upload_receipt = normalize_non_empty(upload_receipt, "upload_receipt")?;
        let row = sqlx::query_as::<_, TransferGrantRow>("UPDATE worker_transfer_grants \
             SET status = 'consumed', upload_receipt = $1, result_artifact_id = $2, consumed_at = $3 \
             WHERE token_hash = $4 AND worker_id = $5 AND direction = 'upload' \
               AND status = 'active' AND expires_at > $6 \
             RETURNING *")
        .bind(&upload_receipt)
        .bind(result_artifact_id)
        .bind(utc(now)?)
        .bind(token_hash)
        .bind(worker_id)
        .bind(utc(now)?)
        .fetch_optional(self.pool.primary())
        .await.map_err(map_sqlx_error)?;
        row.map(TransferGrantRow::try_into_record).transpose()
    }

    async fn revoke_transfer_grants_for_task(
        &self,
        worker_id: &str,
        task_id: &str,
    ) -> anyhow::Result<TransferGrantSweepResult> {
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        lock_worker(&mut tx, worker_id).await?;
        let rows: Vec<(Option<String>,)> = sqlx::query_as(
            "UPDATE worker_transfer_grants \
             SET status = 'revoked' \
             WHERE worker_id = $1 AND task_id = $2 AND status = 'active' \
             RETURNING ephemeral_key",
        )
        .bind(worker_id)
        .bind(task_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        let deleted_count = rows.len() as u64;
        let mut seen = HashSet::new();
        let mut ephemeral_keys = Vec::new();
        for (key,) in rows {
            if let Some(k) = key
                && seen.insert(k.clone())
            {
                ephemeral_keys.push(k);
            }
        }
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(TransferGrantSweepResult {
            deleted_count,
            ephemeral_keys,
        })
    }

    async fn upsert_engine_spec_cache(
        &self,
        input: UpsertWorkerEngineSpecCache,
    ) -> anyhow::Result<WorkerEngineSpecCacheRecord> {
        let engine_id = normalize_non_empty(&input.engine_id, "engine_id")?;
        let engine_tag = normalize_non_empty(&input.engine_tag, "engine_tag")?;
        validate_json_object_or_array(&input.specs_json, "specs_json")?;
        validate_json_object_or_array(&input.licenses_json, "licenses_json")?;
        let etag = input
            .etag
            .map(|e| normalize_non_empty(&e, "etag"))
            .transpose()?;
        let row = sqlx::query_as::<_, EngineSpecCacheRow>(
            "INSERT INTO worker_engine_spec_caches \
             (engine_id, engine_tag, specs_json, licenses_json, etag, source_kind, fetched_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) \
             ON CONFLICT (engine_id, engine_tag) DO UPDATE SET \
               specs_json = EXCLUDED.specs_json, \
               licenses_json = EXCLUDED.licenses_json, \
               etag = EXCLUDED.etag, \
               source_kind = EXCLUDED.source_kind, \
               fetched_at = EXCLUDED.fetched_at \
             RETURNING engine_id, engine_tag, specs_json, licenses_json, etag, source_kind, fetched_at",
        )
        .bind(&engine_id)
        .bind(&engine_tag)
        .bind(Json(&input.specs_json))
        .bind(Json(&input.licenses_json))
        .bind(&etag)
        .bind(input.source_kind.as_str())
        .bind(utc(input.fetched_at)?)
        .fetch_one(self.pool.primary())
        .await.map_err(map_sqlx_error)?;
        row.try_into_record()
    }

    async fn get_engine_spec_cache(
        &self,
        engine_id: &str,
        engine_tag: &str,
    ) -> anyhow::Result<Option<WorkerEngineSpecCacheRecord>> {
        let row = sqlx::query_as::<_, EngineSpecCacheRow>(
            "SELECT engine_id, engine_tag, specs_json, licenses_json, etag, source_kind, fetched_at \
             FROM worker_engine_spec_caches WHERE engine_id = $1 AND engine_tag = $2",
        )
        .bind(engine_id)
        .bind(engine_tag)
        .fetch_optional(self.pool.primary())
        .await.map_err(map_sqlx_error)?;
        row.map(EngineSpecCacheRow::try_into_record).transpose()
    }

    async fn get_latest_engine_spec_cache(
        &self,
        engine_id: &str,
    ) -> anyhow::Result<Option<WorkerEngineSpecCacheRecord>> {
        let row = sqlx::query_as::<_, EngineSpecCacheRow>(
            "SELECT engine_id, engine_tag, specs_json, licenses_json, etag, source_kind, fetched_at \
             FROM worker_engine_spec_caches WHERE engine_id = $1 \
             ORDER BY fetched_at DESC, engine_tag DESC LIMIT 1",
        )
        .bind(engine_id)
        .fetch_optional(self.pool.primary())
        .await.map_err(map_sqlx_error)?;
        row.map(EngineSpecCacheRow::try_into_record).transpose()
    }

    async fn record_model_license_acceptance(
        &self,
        model_source_key: &str,
        license_id: &str,
        accepted_by: &str,
        now: i64,
    ) -> anyhow::Result<WorkerModelLicenseAcceptanceRecord> {
        let model_source_key = normalize_non_empty(model_source_key, "model_source_key")?;
        let license_id = normalize_non_empty(license_id, "license_id")?;
        let accepted_by = normalize_non_empty(accepted_by, "accepted_by")?;
        let row = sqlx::query_as::<_, LicenseAcceptanceRow>(
            "INSERT INTO worker_model_license_acceptances \
             (model_source_key, license_id, accepted_by, accepted_at) \
             VALUES ($1, $2, $3, $4) \
             ON CONFLICT (model_source_key, license_id) DO UPDATE SET \
               accepted_by = EXCLUDED.accepted_by, \
               accepted_at = EXCLUDED.accepted_at \
             RETURNING model_source_key, license_id, accepted_by, accepted_at",
        )
        .bind(&model_source_key)
        .bind(&license_id)
        .bind(&accepted_by)
        .bind(utc(now)?)
        .fetch_one(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        Ok(row.into())
    }

    async fn get_model_license_acceptance(
        &self,
        model_source_key: &str,
        license_id: &str,
    ) -> anyhow::Result<Option<WorkerModelLicenseAcceptanceRecord>> {
        let row = sqlx::query_as::<_, LicenseAcceptanceRow>(
            "SELECT model_source_key, license_id, accepted_by, accepted_at \
             FROM worker_model_license_acceptances \
             WHERE model_source_key = $1 AND license_id = $2",
        )
        .bind(model_source_key)
        .bind(license_id)
        .fetch_optional(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        Ok(row.map(Into::into))
    }

    async fn list_model_license_acceptances(
        &self,
        model_source_key: Option<&str>,
    ) -> anyhow::Result<Vec<WorkerModelLicenseAcceptanceRecord>> {
        let rows = if let Some(key) = model_source_key {
            sqlx::query_as::<_, LicenseAcceptanceRow>(
                "SELECT model_source_key, license_id, accepted_by, accepted_at \
                 FROM worker_model_license_acceptances \
                 WHERE model_source_key = $1 \
                 ORDER BY model_source_key ASC, license_id ASC",
            )
            .bind(key)
            .fetch_all(self.pool.primary())
            .await
            .map_err(map_sqlx_error)?
        } else {
            sqlx::query_as::<_, LicenseAcceptanceRow>(
                "SELECT model_source_key, license_id, accepted_by, accepted_at \
                 FROM worker_model_license_acceptances \
                 ORDER BY model_source_key ASC, license_id ASC",
            )
            .fetch_all(self.pool.primary())
            .await
            .map_err(map_sqlx_error)?
        };
        Ok(rows.into_iter().map(Into::into).collect())
    }

    async fn create_download_job(
        &self,
        input: CreateWorkerModelDownloadJob,
        now: i64,
    ) -> anyhow::Result<WorkerModelDownloadJobRecord> {
        downloads::create_download_job(self, input, now).await
    }

    async fn get_download_job(
        &self,
        job_id: &str,
    ) -> anyhow::Result<Option<WorkerModelDownloadJobRecord>> {
        let row = sqlx::query_as::<_, DownloadJobRow>(concat!(
            "SELECT ",
            download_job_columns!(),
            " FROM worker_model_download_jobs WHERE id = $1"
        ))
        .bind(job_id)
        .fetch_optional(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        row.map(DownloadJobRow::try_into_record).transpose()
    }

    async fn list_download_jobs(
        &self,
        worker_id: Option<&str>,
        statuses: Option<&[WorkerDownloadJobStatus]>,
    ) -> anyhow::Result<Vec<WorkerModelDownloadJobRecord>> {
        let rows = sqlx::query_as::<_, DownloadJobRow>(concat!("SELECT ", download_job_columns!(), " FROM worker_model_download_jobs WHERE ($1::text IS NULL OR worker_id=$1) AND ($2::text[] IS NULL OR status=ANY($2)) ORDER BY created_at,id"))
            .bind(worker_id).bind(statuses.map(|states| states.iter().copied().map(WorkerDownloadJobStatus::as_str).collect::<Vec<_>>()))
            .fetch_all(self.pool.primary())
            .await.map_err(map_sqlx_error)?;
        rows.into_iter()
            .map(DownloadJobRow::try_into_record)
            .collect()
    }

    async fn update_download_job_progress(
        &self,
        job_id: &str,
        progress: UpdateDownloadJobProgress,
        now: i64,
    ) -> anyhow::Result<Option<WorkerModelDownloadJobRecord>> {
        downloads::update_download_job_progress(self, job_id, progress, now).await
    }

    async fn transition_download_job(
        &self,
        job_id: &str,
        transition: TransitionDownloadJob,
        now: i64,
    ) -> anyhow::Result<Option<WorkerModelDownloadJobRecord>> {
        downloads::transition_download_job(self, job_id, transition, now).await
    }

    async fn sweep_expired_enrollment_tokens(
        &self,
        now: i64,
        inactive_cutoff_ms: i64,
        limit: u64,
    ) -> anyhow::Result<u64> {
        if limit == 0 {
            return Ok(0);
        }
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let res = sqlx::query(
            "WITH victims AS ( \
                 SELECT token_hash FROM worker_enrollment_tokens \
                 WHERE expires_at <= $1 \
                    OR (consumed_at IS NOT NULL AND consumed_at <= $2) \
                    OR (revoked_at IS NOT NULL AND revoked_at <= $2) \
                 ORDER BY expires_at ASC, created_at ASC, token_hash \
                 LIMIT $3 \
                 FOR UPDATE SKIP LOCKED \
             ) \
             DELETE FROM worker_enrollment_tokens t \
             USING victims v \
             WHERE t.token_hash = v.token_hash",
        )
        .bind(upper_bound(now))
        .bind(upper_bound(inactive_cutoff_ms))
        .bind(limit_i64)
        .execute(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        Ok(res.rows_affected())
    }

    async fn sweep_expired_transfer_grants(
        &self,
        now: i64,
        inactive_cutoff_ms: i64,
        limit: u64,
    ) -> anyhow::Result<TransferGrantSweepResult> {
        credentials::sweep_expired_transfer_grants(self, now, inactive_cutoff_ms, limit).await
    }

    async fn sweep_expired_worker_credentials(
        &self,
        now: i64,
        revoked_cutoff_ms: i64,
        limit: u64,
    ) -> anyhow::Result<u64> {
        if limit == 0 {
            return Ok(0);
        }
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let res = sqlx::query(
            "WITH victims AS ( \
                 SELECT key_id FROM worker_credentials \
                 WHERE (status = 'retiring' AND expires_at <= $1) \
                    OR (status = 'revoked' \
                        AND (expires_at IS NULL OR expires_at <= $1) \
                        AND COALESCE(last_used_at, created_at) <= $2) \
                 ORDER BY COALESCE(expires_at, created_at) ASC, key_id ASC \
                 LIMIT $3 \
                 FOR UPDATE SKIP LOCKED \
             ) \
             DELETE FROM worker_credentials c \
             USING victims v \
             WHERE c.key_id = v.key_id",
        )
        .bind(upper_bound(now))
        .bind(upper_bound(revoked_cutoff_ms))
        .bind(limit_i64)
        .execute(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        Ok(res.rows_affected())
    }

    async fn sweep_terminal_download_jobs(
        &self,
        finished_before_ms: i64,
        limit: u64,
    ) -> anyhow::Result<u64> {
        if limit == 0 {
            return Ok(0);
        }
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let res = sqlx::query(
            "WITH victims AS ( \
                 SELECT id FROM worker_model_download_jobs \
                 WHERE status IN ('completed', 'failed', 'cancelled') \
                   AND finished_at IS NOT NULL \
                   AND finished_at <= $1 \
                 ORDER BY finished_at ASC, id ASC \
                 LIMIT $2 \
                 FOR UPDATE SKIP LOCKED \
             ) \
             DELETE FROM worker_model_download_jobs j \
             USING victims v \
             WHERE j.id = v.id",
        )
        .bind(upper_bound(finished_before_ms))
        .bind(limit_i64)
        .execute(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        Ok(res.rows_affected())
    }

    async fn upsert_worker_telemetry_bucket(
        &self,
        bucket: &WorkerTelemetryBucketRecord,
    ) -> anyhow::Result<()> {
        telemetry::upsert_worker_telemetry_bucket(self, bucket).await
    }

    async fn list_worker_telemetry_buckets(
        &self,
        worker_id: &str,
        start_ms: i64,
        end_ms: i64,
    ) -> anyhow::Result<Vec<WorkerTelemetryBucketRecord>> {
        telemetry::list_worker_telemetry_buckets(self, worker_id, start_ms, end_ms).await
    }

    async fn sweep_worker_telemetry_buckets(
        &self,
        before_ms: i64,
        limit: u64,
    ) -> anyhow::Result<u64> {
        telemetry::sweep_worker_telemetry_buckets(self, before_ms, limit).await
    }
}
