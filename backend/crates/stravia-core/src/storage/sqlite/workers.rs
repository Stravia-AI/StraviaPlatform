use std::collections::HashSet;

use anyhow::Context;
use async_trait::async_trait;
use sqlx::{QueryBuilder, Sqlite, types::Json};
use stravia_worker_contract::{
    HardwareSnapshot, ModelCapabilityMetadata, NodePolicy, RedactedSecret, RuntimeSnapshot,
    WorkerAdminState,
};

use super::*;
use crate::error::{ResourceBlocker, ResourceInUseError};
use crate::storage::traits::{AudioTranscriptDerivativeStore, WorkerStore};
use crate::worker::crypto::{
    generate_enrollment_token, generate_transfer_token, generate_worker_credential, new_uuid_v7,
    parse_worker_credential, sha256_hex, verify_secret_hash,
};
use crate::worker::types::{
    admin_state_as_str, decode_model_source_metadata, deployment_mode_as_str,
    encode_model_source_metadata, install_state_as_str, normalize_non_empty, parse_admin_state,
    parse_deployment_mode, parse_install_state, validate_download_request_spec,
    validate_issue_transfer_grant, validate_json_object, validate_json_object_or_array,
};
use crate::worker::{
    AudioTranscriptDerivativeRecord, ConsumeEnrollmentResult, CreateManagedSidecarWorker,
    CreateWorker, CreateWorkerModelDownloadJob, DownloadTransferSource, EngineSpecSourceKind,
    IssueTransferGrant, IssuedEnrollmentToken, IssuedTransferGrant, IssuedWorkerCredential,
    ReportedWorkerModel, TransferDirection, TransferGrantStatus, TransferGrantSweepResult,
    TransitionDownloadJob, UpdateDownloadJobProgress, UpdateWorker, UpdateWorkerModelOperations,
    UpsertAudioTranscriptDerivative, UpsertWorkerEngineSpecCache, VerifiedWorkerCredential,
    WorkerCredentialRecord, WorkerCredentialStatus, WorkerDeleteGuard, WorkerDownloadJobStage,
    WorkerDownloadJobStatus, WorkerEngineSpecCacheRecord, WorkerEnrollmentTokenRecord,
    WorkerListFilter, WorkerModelDownloadJobRecord, WorkerModelLicenseAcceptanceRecord,
    WorkerModelRecord, WorkerModelSelectionPolicy, WorkerRecord, WorkerTelemetryBucketRecord,
    WorkerTransferGrantRecord, token_hash_for_raw,
};

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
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
    last_seen_at: Option<i64>,
    created_at: i64,
    updated_at: i64,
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
            last_seen_at: self.last_seen_at,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

#[derive(sqlx::FromRow)]
struct WorkerCredentialRow {
    key_id: String,
    worker_id: String,
    secret_hash: String,
    status: String,
    expires_at: Option<i64>,
    created_at: i64,
    last_used_at: Option<i64>,
}

impl WorkerCredentialRow {
    fn try_into_record(self) -> anyhow::Result<WorkerCredentialRecord> {
        Ok(WorkerCredentialRecord {
            key_id: self.key_id,
            worker_id: self.worker_id,
            secret_hash: self.secret_hash,
            status: WorkerCredentialStatus::parse(&self.status)?,
            expires_at: self.expires_at,
            created_at: self.created_at,
            last_used_at: self.last_used_at,
        })
    }
}

#[derive(sqlx::FromRow)]
struct EnrollmentTokenRow {
    token_hash: String,
    worker_id: String,
    expires_at: i64,
    consumed_at: Option<i64>,
    revoked_at: Option<i64>,
    created_at: i64,
}

impl From<EnrollmentTokenRow> for WorkerEnrollmentTokenRecord {
    fn from(row: EnrollmentTokenRow) -> Self {
        Self {
            token_hash: row.token_hash,
            worker_id: row.worker_id,
            expires_at: row.expires_at,
            consumed_at: row.consumed_at,
            revoked_at: row.revoked_at,
            created_at: row.created_at,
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
    last_reported_at: i64,
    selection_policy: String,
    display_name: Option<String>,
    defaults_json: Json<serde_json::Value>,
    cost_config_json: Option<Json<serde_json::Value>>,
    updated_at: i64,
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
            disk_bytes: u64::try_from(self.disk_bytes.max(0)).unwrap_or(0),
            last_reported_at: self.last_reported_at,
            selection_policy: WorkerModelSelectionPolicy::parse(&self.selection_policy)?,
            display_name: self.display_name,
            defaults_json: self.defaults_json.0,
            cost_config_json: self.cost_config_json.map(|j| j.0),
            updated_at: self.updated_at,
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
    expires_at: i64,
    created_at: i64,
    consumed_at: Option<i64>,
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
            (kind, art, eph) => {
                anyhow::bail!("corrupt worker_transfer_grants source ({kind:?}, {art:?}, {eph:?})");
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
            expires_at: self.expires_at,
            created_at: self.created_at,
            consumed_at: self.consumed_at,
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
    fetched_at: i64,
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
            fetched_at: self.fetched_at,
        })
    }
}

#[derive(sqlx::FromRow)]
struct LicenseAcceptanceRow {
    model_source_key: String,
    license_id: String,
    accepted_by: String,
    accepted_at: i64,
}

impl From<LicenseAcceptanceRow> for WorkerModelLicenseAcceptanceRecord {
    fn from(row: LicenseAcceptanceRow) -> Self {
        Self {
            model_source_key: row.model_source_key,
            license_id: row.license_id,
            accepted_by: row.accepted_by,
            accepted_at: row.accepted_at,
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
    created_at: i64,
    updated_at: i64,
    finished_at: Option<i64>,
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
            total_bytes: u64::try_from(self.total_bytes.max(0)).unwrap_or(0),
            downloaded_bytes: u64::try_from(self.downloaded_bytes.max(0)).unwrap_or(0),
            selected_mirror: self.selected_mirror,
            retry_count: u32::try_from(self.retry_count.max(0)).unwrap_or(0),
            error_code: self.error_code,
            error_message: self.error_message,
            created_at: self.created_at,
            updated_at: self.updated_at,
            finished_at: self.finished_at,
        })
    }
}

#[derive(sqlx::FromRow)]
struct AudioTranscriptRow {
    source_artifact_id: String,
    stt_route_id: String,
    params_hash: String,
    principal: String,
    derivative_artifact_id: String,
    audio_duration_ms: Option<i64>,
    created_at: i64,
}

impl From<AudioTranscriptRow> for AudioTranscriptDerivativeRecord {
    fn from(row: AudioTranscriptRow) -> Self {
        Self {
            source_artifact_id: row.source_artifact_id,
            stt_route_id: row.stt_route_id,
            params_hash: row.params_hash,
            principal: row.principal,
            derivative_artifact_id: row.derivative_artifact_id,
            audio_duration_ms: row
                .audio_duration_ms
                .map(|v| u64::try_from(v.max(0)).unwrap_or(0)),
            created_at: row.created_at,
        }
    }
}

macro_rules! worker_columns {
    () => {
        "id, deployment_mode, name, notes, tags, admin_state, node_policy, cost_config_json, \
         hardware_snapshot, runtime_snapshot, last_seen_at, created_at, updated_at"
    };
}

macro_rules! worker_model_columns {
    () => {
        "worker_id, engine_id, model_id, install_state, capabilities_json, source_meta_json, \
         disk_bytes, last_reported_at, selection_policy, display_name, defaults_json, \
         cost_config_json, updated_at"
    };
}

macro_rules! transfer_grant_columns {
    () => {
        "token_hash, direction, worker_id, task_id, principal, source_kind, artifact_id, \
         ephemeral_key, max_bytes, allowed_mime_prefixes_json, status, upload_receipt, \
         result_artifact_id, expires_at, created_at, consumed_at"
    };
}

macro_rules! download_job_columns {
    () => {
        "id, worker_id, engine_id, worker_model_id, status, stage, request_spec_json, \
         total_bytes, downloaded_bytes, selected_mirror, retry_count, error_code, \
         error_message, created_at, updated_at, finished_at"
    };
}

async fn collect_sqlite_worker_blockers(
    conn: &mut sqlx::SqliteConnection<'_>,
    worker_id: &str,
) -> anyhow::Result<Vec<ResourceBlocker>> {
    let rows: Vec<(String, Option<String>, String)> = sqlx::query_as(
        "SELECT m.model_id, b.worker_engine_id, b.model \
         FROM model_backends b \
         JOIN models m ON m.id = b.model_id \
         WHERE b.backend_kind = 'worker' AND b.worker_id = ? \
         ORDER BY m.model_id ASC, b.id ASC",
    )
    .bind(worker_id)
    .fetch_all(conn)
    .await?;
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

#[async_trait]
impl WorkerStore for SqliteStorage {
    async fn create_worker(&self, input: CreateWorker) -> anyhow::Result<WorkerRecord> {
        let name = normalize_non_empty(&input.name, "worker name")?;
        if let Some(cost) = input.cost_config_json.as_ref() {
            validate_json_object(cost, "cost_config_json")?;
        }
        let id = new_uuid_v7();
        let now = now_ms();
        let mut tx = self.pool.begin_write().await?;
        sqlx::query(concat!(
            "INSERT INTO workers (",
            worker_columns!(),
            ") VALUES (?, ?, ?, ?, ?, ?, ?, ?, NULL, NULL, NULL, ?, ?)"
        ))
        .bind(&id)
        .bind(deployment_mode_as_str(input.deployment_mode))
        .bind(&name)
        .bind(&input.notes)
        .bind(Json(&input.tags))
        .bind(admin_state_as_str(input.admin_state))
        .bind(Json(&input.node_policy))
        .bind(input.cost_config_json.as_ref().map(Json))
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        let row = sqlx::query_as::<_, WorkerRow>(concat!(
            "SELECT ",
            worker_columns!(),
            " FROM workers WHERE id = ?"
        ))
        .bind(&id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        row.try_into_record()
    }

    async fn get_or_create_managed_sidecar(
        &self,
        input: CreateManagedSidecarWorker,
    ) -> anyhow::Result<WorkerRecord> {
        let name = normalize_non_empty(&input.name, "worker name")?;
        let mut tx = self.pool.begin_write().await?;
        if let Some(existing) = sqlx::query_as::<_, WorkerRow>(concat!(
            "SELECT ",
            worker_columns!(),
            " FROM workers WHERE deployment_mode = 'managed_sidecar'"
        ))
        .fetch_optional(&mut *tx)
        .await?
        {
            tx.commit().await?;
            return existing.try_into_record();
        }
        let id = new_uuid_v7();
        let now = now_ms();
        sqlx::query(concat!(
            "INSERT INTO workers (",
            worker_columns!(),
            ") VALUES (?, 'managed_sidecar', ?, ?, ?, ?, ?, NULL, NULL, NULL, NULL, ?, ?) \
             ON CONFLICT (deployment_mode) WHERE deployment_mode = 'managed_sidecar' DO NOTHING"
        ))
        .bind(&id)
        .bind(&name)
        .bind(&input.notes)
        .bind(Json(&input.tags))
        .bind(admin_state_as_str(input.admin_state))
        .bind(Json(&input.node_policy))
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        let row = sqlx::query_as::<_, WorkerRow>(concat!(
            "SELECT ",
            worker_columns!(),
            " FROM workers WHERE deployment_mode = 'managed_sidecar'"
        ))
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        row.try_into_record()
    }

    async fn get_worker(&self, worker_id: &str) -> anyhow::Result<Option<WorkerRecord>> {
        let row = sqlx::query_as::<_, WorkerRow>(concat!(
            "SELECT ",
            worker_columns!(),
            " FROM workers WHERE id = ?"
        ))
        .bind(worker_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(WorkerRow::try_into_record).transpose()
    }

    async fn list_workers(&self, filter: WorkerListFilter) -> anyhow::Result<Vec<WorkerRecord>> {
        let mut qb: QueryBuilder<Sqlite> = QueryBuilder::new(concat!(
            "SELECT ",
            worker_columns!(),
            " FROM workers WHERE 1=1"
        ));
        if let Some(mode) = filter.deployment_mode {
            qb.push(" AND deployment_mode = ");
            qb.push_bind(deployment_mode_as_str(mode));
        }
        if let Some(states) = &filter.admin_states {
            if states.is_empty() {
                return Ok(Vec::new());
            }
            qb.push(" AND admin_state IN (");
            let mut sep = qb.separated(", ");
            for state in states {
                sep.push_bind(admin_state_as_str(*state));
            }
            sep.push_unseparated(")");
        }
        qb.push(" ORDER BY created_at ASC, id ASC");
        let rows = qb
            .build_query_as::<WorkerRow>()
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter().map(WorkerRow::try_into_record).collect()
    }

    async fn update_worker(
        &self,
        worker_id: &str,
        input: UpdateWorker,
    ) -> anyhow::Result<Option<WorkerRecord>> {
        if let Some(name) = input.name.as_deref() {
            normalize_non_empty(name, "worker name")?;
        }
        if let Some(Some(cost)) = &input.cost_config_json {
            validate_json_object(cost, "cost_config_json")?;
        }
        let mut tx = self.pool.begin_write().await?;
        let Some(current) = sqlx::query_as::<_, WorkerRow>(concat!(
            "SELECT ",
            worker_columns!(),
            " FROM workers WHERE id = ?"
        ))
        .bind(worker_id)
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(None);
        };
        let mut current = current.try_into_record()?;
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
        if let Some(node_policy) = input.node_policy {
            current.node_policy = node_policy;
        }
        if let Some(cost_config_json) = input.cost_config_json {
            current.cost_config_json = cost_config_json;
        }
        let now = now_ms();
        sqlx::query(
            "UPDATE workers \
             SET name = ?, notes = ?, tags = ?, admin_state = ?, node_policy = ?, \
                 cost_config_json = ?, updated_at = ? \
             WHERE id = ?",
        )
        .bind(&current.name)
        .bind(&current.notes)
        .bind(Json(&current.tags))
        .bind(admin_state_as_str(current.admin_state))
        .bind(Json(&current.node_policy))
        .bind(current.cost_config_json.as_ref().map(Json))
        .bind(now)
        .bind(worker_id)
        .execute(&mut *tx)
        .await?;
        let updated = sqlx::query_as::<_, WorkerRow>(concat!(
            "SELECT ",
            worker_columns!(),
            " FROM workers WHERE id = ?"
        ))
        .bind(worker_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(updated.try_into_record()?))
    }

    async fn update_worker_snapshots(
        &self,
        worker_id: &str,
        hardware_snapshot: Option<&HardwareSnapshot>,
        runtime_snapshot: Option<&RuntimeSnapshot>,
        last_seen_at: Option<i64>,
    ) -> anyhow::Result<bool> {
        let now = now_ms();
        let mut tx = self.pool.begin_write().await?;
        let res = sqlx::query(
            "UPDATE workers \
             SET hardware_snapshot = COALESCE(?, hardware_snapshot), \
                 runtime_snapshot = COALESCE(?, runtime_snapshot), \
                 last_seen_at = COALESCE(?, last_seen_at), \
                 updated_at = ? \
             WHERE id = ?",
        )
        .bind(hardware_snapshot.map(Json))
        .bind(runtime_snapshot.map(Json))
        .bind(last_seen_at)
        .bind(now)
        .bind(worker_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(res.rows_affected() == 1)
    }

    async fn find_worker_delete_blockers(
        &self,
        worker_id: &str,
    ) -> anyhow::Result<Vec<ResourceBlocker>> {
        let mut conn = self.pool.acquire().await?;
        collect_sqlite_worker_blockers(&mut conn, worker_id).await
    }

    async fn delete_worker(
        &self,
        worker_id: &str,
        guard: &dyn WorkerDeleteGuard,
    ) -> anyhow::Result<bool> {
        let guard_blockers = guard.check_delete(worker_id).await?;
        let mut tx = self.pool.begin_write().await?;
        let exists: Option<String> = sqlx::query_scalar("SELECT id FROM workers WHERE id = ?")
            .bind(worker_id)
            .fetch_optional(&mut *tx)
            .await?;
        if exists.is_none() {
            return Ok(false);
        }
        let mut blockers = collect_sqlite_worker_blockers(&mut tx, worker_id).await?;
        blockers.extend(guard_blockers);
        if !blockers.is_empty() {
            return Err(ResourceInUseError::new("worker is still referenced", blockers).into());
        }
        let deleted = sqlx::query("DELETE FROM workers WHERE id = ?")
            .bind(worker_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(deleted.rows_affected() == 1)
    }

    async fn issue_enrollment_token(
        &self,
        worker_id: &str,
        ttl_ms: i64,
        now: i64,
    ) -> anyhow::Result<IssuedEnrollmentToken> {
        anyhow::ensure!(ttl_ms > 0, "enrollment token ttl_ms must be positive");
        let expires_at = now
            .checked_add(ttl_ms)
            .context("enrollment token expires_at overflow")?;
        let raw_token = generate_enrollment_token();
        let token_hash = sha256_hex(raw_token.as_bytes());
        let mut tx = self.pool.begin_write().await?;
        let exists: Option<String> = sqlx::query_scalar("SELECT id FROM workers WHERE id = ?")
            .bind(worker_id)
            .fetch_optional(&mut *tx)
            .await?;
        anyhow::ensure!(exists.is_some(), "worker not found: {worker_id}");
        sqlx::query(
            "INSERT INTO worker_enrollment_tokens \
             (token_hash, worker_id, expires_at, consumed_at, revoked_at, created_at) \
             VALUES (?, ?, ?, NULL, NULL, ?)",
        )
        .bind(&token_hash)
        .bind(worker_id)
        .bind(expires_at)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(IssuedEnrollmentToken {
            token: RedactedSecret::new(raw_token),
            record: WorkerEnrollmentTokenRecord {
                token_hash,
                worker_id: worker_id.to_owned(),
                expires_at,
                consumed_at: None,
                revoked_at: None,
                created_at: now,
            },
        })
    }

    async fn list_enrollment_tokens(
        &self,
        worker_id: &str,
    ) -> anyhow::Result<Vec<WorkerEnrollmentTokenRecord>> {
        let rows = sqlx::query_as::<_, EnrollmentTokenRow>(
            "SELECT token_hash, worker_id, expires_at, consumed_at, revoked_at, created_at \
             FROM worker_enrollment_tokens \
             WHERE worker_id = ? \
             ORDER BY created_at DESC, token_hash ASC",
        )
        .bind(worker_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    async fn revoke_enrollment_token(&self, token_hash: &str, now: i64) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin_write().await?;
        let res = sqlx::query(
            "UPDATE worker_enrollment_tokens \
             SET revoked_at = ? \
             WHERE token_hash = ? AND consumed_at IS NULL AND revoked_at IS NULL",
        )
        .bind(now)
        .bind(token_hash)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(res.rows_affected() == 1)
    }

    async fn revoke_all_enrollment_tokens(&self, worker_id: &str, now: i64) -> anyhow::Result<u64> {
        let mut tx = self.pool.begin_write().await?;
        let res = sqlx::query(
            "UPDATE worker_enrollment_tokens \
             SET revoked_at = ? \
             WHERE worker_id = ? AND consumed_at IS NULL AND revoked_at IS NULL",
        )
        .bind(now)
        .bind(worker_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(res.rows_affected())
    }

    async fn consume_enrollment_token(
        &self,
        raw_token: &str,
        now: i64,
    ) -> anyhow::Result<Option<ConsumeEnrollmentResult>> {
        let token_hash = sha256_hex(raw_token.as_bytes());
        let mut tx = self.pool.begin_write().await?;
        let Some(token) = sqlx::query_as::<_, EnrollmentTokenRow>(
            "SELECT token_hash, worker_id, expires_at, consumed_at, revoked_at, created_at \
             FROM worker_enrollment_tokens \
             WHERE token_hash = ?",
        )
        .bind(&token_hash)
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(None);
        };
        if token.consumed_at.is_some() || token.revoked_at.is_some() || token.expires_at <= now {
            return Ok(None);
        }

        let Some(worker_row) = sqlx::query_as::<_, WorkerRow>(concat!(
            "SELECT ",
            worker_columns!(),
            " FROM workers WHERE id = ?"
        ))
        .bind(&token.worker_id)
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(None);
        };
        let worker = worker_row.try_into_record()?;
        anyhow::ensure!(
            worker.admin_state != WorkerAdminState::Disabled,
            "worker is disabled"
        );

        let updated_token = sqlx::query(
            "UPDATE worker_enrollment_tokens \
             SET consumed_at = ? \
             WHERE token_hash = ? AND consumed_at IS NULL AND revoked_at IS NULL AND expires_at > ?",
        )
        .bind(now)
        .bind(&token_hash)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        if updated_token.rows_affected() != 1 {
            return Ok(None);
        }

        sqlx::query(
            "UPDATE worker_credentials SET status = 'revoked' \
             WHERE worker_id = ? AND status <> 'revoked'",
        )
        .bind(&token.worker_id)
        .execute(&mut *tx)
        .await?;

        let (key_id, raw_cred, secret_hash) = generate_worker_credential();
        sqlx::query(
            "INSERT INTO worker_credentials \
             (key_id, worker_id, secret_hash, status, expires_at, created_at, last_used_at) \
             VALUES (?, ?, ?, 'active', NULL, ?, NULL)",
        )
        .bind(&key_id)
        .bind(&token.worker_id)
        .bind(&secret_hash)
        .bind(now)
        .execute(&mut *tx)
        .await?;

        let next_state = match worker.admin_state {
            WorkerAdminState::Pending | WorkerAdminState::Revoked => WorkerAdminState::Active,
            other => other,
        };
        sqlx::query("UPDATE workers SET admin_state = ?, updated_at = ? WHERE id = ?")
            .bind(admin_state_as_str(next_state))
            .bind(now)
            .bind(&token.worker_id)
            .execute(&mut *tx)
            .await?;

        let updated_worker = sqlx::query_as::<_, WorkerRow>(concat!(
            "SELECT ",
            worker_columns!(),
            " FROM workers WHERE id = ?"
        ))
        .bind(&token.worker_id)
        .fetch_one(&mut *tx)
        .await?
        .try_into_record()?;
        tx.commit().await?;

        Ok(Some(ConsumeEnrollmentResult {
            worker: updated_worker,
            credential: IssuedWorkerCredential {
                credential: RedactedSecret::new(raw_cred),
                record: WorkerCredentialRecord {
                    key_id,
                    worker_id: token.worker_id,
                    secret_hash,
                    status: WorkerCredentialStatus::Active,
                    expires_at: None,
                    created_at: now,
                    last_used_at: None,
                },
            },
        }))
    }

    async fn list_worker_credentials(
        &self,
        worker_id: &str,
    ) -> anyhow::Result<Vec<WorkerCredentialRecord>> {
        let rows = sqlx::query_as::<_, WorkerCredentialRow>(
            "SELECT key_id, worker_id, secret_hash, status, expires_at, created_at, last_used_at \
             FROM worker_credentials \
             WHERE worker_id = ? \
             ORDER BY created_at DESC, key_id ASC",
        )
        .bind(worker_id)
        .fetch_all(&self.pool)
        .await?;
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
        let Some((key_id, secret)) = parse_worker_credential(raw_credential) else {
            return Ok(None);
        };
        let Some(cred_row) = sqlx::query_as::<_, WorkerCredentialRow>(
            "SELECT key_id, worker_id, secret_hash, status, expires_at, created_at, last_used_at \
             FROM worker_credentials \
             WHERE key_id = ?",
        )
        .bind(key_id)
        .fetch_optional(&self.pool)
        .await?
        else {
            return Ok(None);
        };
        let mut cred = cred_row.try_into_record()?;
        let valid_state = match cred.status {
            WorkerCredentialStatus::Active => true,
            WorkerCredentialStatus::Retiring => cred.expires_at.is_some_and(|exp| exp > now),
            WorkerCredentialStatus::Revoked => false,
        };
        if !valid_state || !verify_secret_hash(secret, &cred.secret_hash) {
            return Ok(None);
        }
        let Some(worker_row) = sqlx::query_as::<_, WorkerRow>(concat!(
            "SELECT ",
            worker_columns!(),
            " FROM workers WHERE id = ?"
        ))
        .bind(&cred.worker_id)
        .fetch_optional(&self.pool)
        .await?
        else {
            return Ok(None);
        };
        if touch_last_used {
            let mut tx = self.pool.begin_write().await?;
            sqlx::query("UPDATE worker_credentials SET last_used_at = ? WHERE key_id = ?")
                .bind(now)
                .bind(key_id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            cred.last_used_at = Some(now);
        }
        Ok(Some(VerifiedWorkerCredential {
            worker: worker_row.try_into_record()?,
            credential: cred,
        }))
    }

    async fn rotate_worker_credential(
        &self,
        worker_id: &str,
        grace_ms: i64,
        now: i64,
    ) -> anyhow::Result<IssuedWorkerCredential> {
        anyhow::ensure!(
            grace_ms > 0,
            "credential rotation grace_ms must be positive"
        );
        let retire_expires_at = now
            .checked_add(grace_ms)
            .context("credential rotation expires_at overflow")?;
        let mut tx = self.pool.begin_write().await?;
        let admin_state: Option<String> =
            sqlx::query_scalar("SELECT admin_state FROM workers WHERE id = ?")
                .bind(worker_id)
                .fetch_optional(&mut *tx)
                .await?;
        let state = admin_state
            .as_deref()
            .map(parse_admin_state)
            .transpose()?
            .context("worker not found for credential rotation")?;
        anyhow::ensure!(
            state != WorkerAdminState::Revoked,
            "cannot rotate credentials for revoked worker"
        );

        sqlx::query(
            "UPDATE worker_credentials SET status = 'revoked' \
             WHERE worker_id = ? AND status = 'retiring'",
        )
        .bind(worker_id)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "UPDATE worker_credentials SET status = 'retiring', expires_at = ? \
             WHERE worker_id = ? AND status = 'active'",
        )
        .bind(retire_expires_at)
        .bind(worker_id)
        .execute(&mut *tx)
        .await?;

        let (key_id, raw_cred, secret_hash) = generate_worker_credential();
        sqlx::query(
            "INSERT INTO worker_credentials \
             (key_id, worker_id, secret_hash, status, expires_at, created_at, last_used_at) \
             VALUES (?, ?, ?, 'active', NULL, ?, NULL)",
        )
        .bind(&key_id)
        .bind(worker_id)
        .bind(&secret_hash)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        Ok(IssuedWorkerCredential {
            credential: RedactedSecret::new(raw_cred),
            record: WorkerCredentialRecord {
                key_id,
                worker_id: worker_id.to_owned(),
                secret_hash,
                status: WorkerCredentialStatus::Active,
                expires_at: None,
                created_at: now,
                last_used_at: None,
            },
        })
    }

    async fn confirm_worker_credential_rotation(
        &self,
        worker_id: &str,
        active_key_id: &str,
    ) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin_write().await?;
        let active: Option<String> = sqlx::query_scalar(
            "SELECT key_id FROM worker_credentials \
             WHERE worker_id = ? AND key_id = ? AND status = 'active'",
        )
        .bind(worker_id)
        .bind(active_key_id)
        .fetch_optional(&mut *tx)
        .await?;
        if active.is_none() {
            return Ok(false);
        }
        sqlx::query(
            "UPDATE worker_credentials SET status = 'revoked' \
             WHERE worker_id = ? AND status = 'retiring'",
        )
        .bind(worker_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    async fn revoke_all_worker_credentials(&self, worker_id: &str) -> anyhow::Result<u64> {
        let mut tx = self.pool.begin_write().await?;
        let res = sqlx::query(
            "UPDATE worker_credentials SET status = 'revoked' \
             WHERE worker_id = ? AND status <> 'revoked'",
        )
        .bind(worker_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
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

        let mut tx = self.pool.begin_write().await?;
        let exists: Option<String> = sqlx::query_scalar("SELECT id FROM workers WHERE id = ?")
            .bind(worker_id)
            .fetch_optional(&mut *tx)
            .await?;
        anyhow::ensure!(exists.is_some(), "worker not found: {worker_id}");

        for (engine_id, model_id, item, source_meta, disk_bytes) in &normalized {
            sqlx::query(
                "INSERT INTO worker_models \
                 (worker_id, engine_id, model_id, install_state, capabilities_json, \
                  source_meta_json, disk_bytes, last_reported_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT (worker_id, engine_id, model_id) DO UPDATE SET \
                   install_state = excluded.install_state, \
                   capabilities_json = excluded.capabilities_json, \
                   source_meta_json = excluded.source_meta_json, \
                   disk_bytes = excluded.disk_bytes, \
                   last_reported_at = excluded.last_reported_at, \
                   updated_at = excluded.updated_at",
            )
            .bind(worker_id)
            .bind(engine_id)
            .bind(model_id)
            .bind(install_state_as_str(item.install_state))
            .bind(Json(&item.capabilities))
            .bind(Json(source_meta))
            .bind(*disk_bytes)
            .bind(item.last_reported_at)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }

        let existing_keys: Vec<(String, String)> =
            sqlx::query_as("SELECT engine_id, model_id FROM worker_models WHERE worker_id = ?")
                .bind(worker_id)
                .fetch_all(&mut *tx)
                .await?;
        for (eid, mid) in existing_keys {
            if !reported_keys.contains(&(eid.clone(), mid.clone())) {
                sqlx::query(
                    "UPDATE worker_models \
                     SET install_state = 'unavailable', updated_at = ? \
                     WHERE worker_id = ? AND engine_id = ? AND model_id = ?",
                )
                .bind(now)
                .bind(worker_id)
                .bind(&eid)
                .bind(&mid)
                .execute(&mut *tx)
                .await?;
            }
        }

        let rows = sqlx::query_as::<_, WorkerModelRow>(concat!(
            "SELECT ",
            worker_model_columns!(),
            " FROM worker_models WHERE worker_id = ? ORDER BY engine_id ASC, model_id ASC"
        ))
        .bind(worker_id)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        rows.into_iter()
            .map(WorkerModelRow::try_into_record)
            .collect()
    }

    async fn list_worker_models(
        &self,
        worker_id: Option<&str>,
        engine_id: Option<&str>,
    ) -> anyhow::Result<Vec<WorkerModelRecord>> {
        let mut qb: QueryBuilder<Sqlite> = QueryBuilder::new(concat!(
            "SELECT ",
            worker_model_columns!(),
            " FROM worker_models WHERE 1=1"
        ));
        if let Some(wid) = worker_id {
            qb.push(" AND worker_id = ");
            qb.push_bind(wid);
        }
        if let Some(eid) = engine_id {
            qb.push(" AND engine_id = ");
            qb.push_bind(eid);
        }
        qb.push(" ORDER BY worker_id ASC, engine_id ASC, model_id ASC");
        let rows = qb
            .build_query_as::<WorkerModelRow>()
            .fetch_all(&self.pool)
            .await?;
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
        let row = sqlx::query_as::<_, WorkerModelRow>(concat!(
            "SELECT ",
            worker_model_columns!(),
            " FROM worker_models WHERE worker_id = ? AND engine_id = ? AND model_id = ?"
        ))
        .bind(worker_id)
        .bind(engine_id)
        .bind(model_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(WorkerModelRow::try_into_record).transpose()
    }

    async fn update_worker_model_operations(
        &self,
        worker_id: &str,
        engine_id: &str,
        model_id: &str,
        patch: UpdateWorkerModelOperations,
        now: i64,
    ) -> anyhow::Result<Option<WorkerModelRecord>> {
        let display_name_patch = match patch.display_name {
            Some(Some(raw)) => Some(Some(normalize_non_empty(&raw, "display_name")?)),
            Some(None) => Some(None),
            None => None,
        };
        if let Some(defaults) = &patch.defaults_json {
            validate_json_object(defaults, "defaults_json")?;
        }
        if let Some(Some(cost)) = &patch.cost_config_json {
            validate_json_object(cost, "cost_config_json")?;
        }
        let mut tx = self.pool.begin_write().await?;
        let Some(row) = sqlx::query_as::<_, WorkerModelRow>(concat!(
            "SELECT ",
            worker_model_columns!(),
            " FROM worker_models WHERE worker_id = ? AND engine_id = ? AND model_id = ?"
        ))
        .bind(worker_id)
        .bind(engine_id)
        .bind(model_id)
        .fetch_optional(&mut *tx)
        .await?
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
        sqlx::query(
            "UPDATE worker_models \
             SET selection_policy = ?, display_name = ?, defaults_json = ?, \
                 cost_config_json = ?, updated_at = ? \
             WHERE worker_id = ? AND engine_id = ? AND model_id = ?",
        )
        .bind(current.selection_policy.as_str())
        .bind(&current.display_name)
        .bind(Json(&current.defaults_json))
        .bind(current.cost_config_json.as_ref().map(Json))
        .bind(now)
        .bind(worker_id)
        .bind(engine_id)
        .bind(model_id)
        .execute(&mut *tx)
        .await?;
        let updated = sqlx::query_as::<_, WorkerModelRow>(concat!(
            "SELECT ",
            worker_model_columns!(),
            " FROM worker_models WHERE worker_id = ? AND engine_id = ? AND model_id = ?"
        ))
        .bind(worker_id)
        .bind(engine_id)
        .bind(model_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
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
               AND b.worker_id = ? \
               AND b.worker_engine_id = ? \
               AND b.model = ? \
             ORDER BY m.model_id ASC",
        )
        .bind(worker_id)
        .bind(engine_id)
        .bind(model_id)
        .fetch_all(&self.pool)
        .await?;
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
        let expires_at = validate_issue_transfer_grant(&input, now)?;
        let raw_token = generate_transfer_token();
        let token_hash = sha256_hex(raw_token.as_bytes());
        let (
            direction,
            worker_id,
            task_id,
            principal,
            source_kind,
            artifact_id,
            ephemeral_key,
            max_bytes,
            allowed_mime_prefixes,
            source,
        ) = match input {
            IssueTransferGrant::Download {
                worker_id,
                task_id,
                principal,
                source,
                ..
            } => {
                let worker_id = normalize_non_empty(&worker_id, "worker_id")?;
                let task_id = normalize_non_empty(&task_id, "task_id")?;
                let principal = principal
                    .map(|p| normalize_non_empty(&p, "principal"))
                    .transpose()?;
                let (source_kind, artifact_id, ephemeral_key) = match &source {
                    DownloadTransferSource::Artifact { artifact_id } => (
                        Some("artifact"),
                        Some(normalize_non_empty(artifact_id, "artifact_id")?),
                        None,
                    ),
                    DownloadTransferSource::EphemeralFile { ephemeral_key } => (
                        Some("ephemeral_file"),
                        None,
                        Some(normalize_non_empty(ephemeral_key, "ephemeral_key")?),
                    ),
                };
                (
                    TransferDirection::Download,
                    worker_id,
                    task_id,
                    principal,
                    source_kind,
                    artifact_id,
                    ephemeral_key,
                    None,
                    None,
                    Some(source),
                )
            }
            IssueTransferGrant::Upload {
                worker_id,
                task_id,
                principal,
                max_bytes,
                allowed_mime_prefixes,
                ..
            } => {
                let worker_id = normalize_non_empty(&worker_id, "worker_id")?;
                let task_id = normalize_non_empty(&task_id, "task_id")?;
                let principal = normalize_non_empty(&principal, "principal")?;
                let max_bytes_i64 = i64::try_from(max_bytes).context("max_bytes overflow")?;
                (
                    TransferDirection::Upload,
                    worker_id,
                    task_id,
                    Some(principal),
                    None,
                    None,
                    None,
                    Some(max_bytes_i64),
                    Some(allowed_mime_prefixes),
                    None,
                )
            }
        };

        let mut tx = self.pool.begin_write().await?;
        sqlx::query(
            "INSERT INTO worker_transfer_grants \
             (token_hash, direction, worker_id, task_id, principal, source_kind, artifact_id, \
              ephemeral_key, max_bytes, allowed_mime_prefixes_json, status, upload_receipt, \
              result_artifact_id, expires_at, created_at, consumed_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'active', NULL, NULL, ?, ?, NULL)",
        )
        .bind(&token_hash)
        .bind(direction.as_str())
        .bind(&worker_id)
        .bind(&task_id)
        .bind(&principal)
        .bind(source_kind)
        .bind(&artifact_id)
        .bind(&ephemeral_key)
        .bind(max_bytes)
        .bind(allowed_mime_prefixes.as_ref().map(Json))
        .bind(expires_at)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        Ok(IssuedTransferGrant {
            token: RedactedSecret::new(raw_token),
            record: WorkerTransferGrantRecord {
                token_hash,
                direction,
                worker_id,
                task_id,
                principal,
                source,
                max_bytes: max_bytes.map(|v| v as u64),
                allowed_mime_prefixes,
                status: TransferGrantStatus::Active,
                upload_receipt: None,
                result_artifact_id: None,
                expires_at,
                created_at: now,
                consumed_at: None,
            },
        })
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
        let row = sqlx::query_as::<_, TransferGrantRow>(concat!(
            "SELECT ",
            transfer_grant_columns!(),
            " FROM worker_transfer_grants WHERE token_hash = ?"
        ))
        .bind(token_hash)
        .fetch_optional(&self.pool)
        .await?;
        row.map(TransferGrantRow::try_into_record).transpose()
    }

    async fn get_transfer_grant_by_upload_receipt(
        &self,
        upload_receipt: &str,
    ) -> anyhow::Result<Option<WorkerTransferGrantRecord>> {
        let row = sqlx::query_as::<_, TransferGrantRow>(concat!(
            "SELECT ",
            transfer_grant_columns!(),
            " FROM worker_transfer_grants WHERE upload_receipt = ?"
        ))
        .bind(upload_receipt)
        .fetch_optional(&self.pool)
        .await?;
        row.map(TransferGrantRow::try_into_record).transpose()
    }

    async fn mark_download_transfer_grant_consumed(
        &self,
        token_hash: &str,
        worker_id: &str,
        now: i64,
    ) -> anyhow::Result<Option<WorkerTransferGrantRecord>> {
        let mut tx = self.pool.begin_write().await?;
        let res = sqlx::query(
            "UPDATE worker_transfer_grants \
             SET status = 'consumed', consumed_at = ? \
             WHERE token_hash = ? AND worker_id = ? AND direction = 'download' \
               AND status = 'active' AND expires_at > ?",
        )
        .bind(now)
        .bind(token_hash)
        .bind(worker_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        if res.rows_affected() != 1 {
            return Ok(None);
        }
        let row = sqlx::query_as::<_, TransferGrantRow>(concat!(
            "SELECT ",
            transfer_grant_columns!(),
            " FROM worker_transfer_grants WHERE token_hash = ?"
        ))
        .bind(token_hash)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(row.try_into_record()?))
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
        let mut tx = self.pool.begin_write().await?;
        let res = sqlx::query(
            "UPDATE worker_transfer_grants \
             SET status = 'consumed', upload_receipt = ?, result_artifact_id = ?, consumed_at = ? \
             WHERE token_hash = ? AND worker_id = ? AND direction = 'upload' \
               AND status = 'active' AND expires_at > ?",
        )
        .bind(&upload_receipt)
        .bind(result_artifact_id)
        .bind(now)
        .bind(token_hash)
        .bind(worker_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        if res.rows_affected() != 1 {
            return Ok(None);
        }
        let row = sqlx::query_as::<_, TransferGrantRow>(concat!(
            "SELECT ",
            transfer_grant_columns!(),
            " FROM worker_transfer_grants WHERE token_hash = ?"
        ))
        .bind(token_hash)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(row.try_into_record()?))
    }

    async fn revoke_transfer_grants_for_task(
        &self,
        worker_id: &str,
        task_id: &str,
    ) -> anyhow::Result<TransferGrantSweepResult> {
        let mut tx = self.pool.begin_write().await?;
        let rows: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT token_hash, ephemeral_key \
             FROM worker_transfer_grants \
             WHERE worker_id = ? AND task_id = ? AND status = 'active'",
        )
        .bind(worker_id)
        .bind(task_id)
        .fetch_all(&mut *tx)
        .await?;
        if rows.is_empty() {
            return Ok(TransferGrantSweepResult::default());
        }
        let res = sqlx::query(
            "UPDATE worker_transfer_grants \
             SET status = 'revoked' \
             WHERE worker_id = ? AND task_id = ? AND status = 'active'",
        )
        .bind(worker_id)
        .bind(task_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        let mut seen = HashSet::new();
        let mut ephemeral_keys = Vec::new();
        for (_, key) in rows {
            if let Some(k) = key
                && seen.insert(k.clone())
            {
                ephemeral_keys.push(k);
            }
        }
        Ok(TransferGrantSweepResult {
            deleted_count: res.rows_affected(),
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
        let mut tx = self.pool.begin_write().await?;
        sqlx::query(
            "INSERT INTO worker_engine_spec_caches \
             (engine_id, engine_tag, specs_json, licenses_json, etag, source_kind, fetched_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (engine_id, engine_tag) DO UPDATE SET \
               specs_json = excluded.specs_json, \
               licenses_json = excluded.licenses_json, \
               etag = excluded.etag, \
               source_kind = excluded.source_kind, \
               fetched_at = excluded.fetched_at",
        )
        .bind(&engine_id)
        .bind(&engine_tag)
        .bind(Json(&input.specs_json))
        .bind(Json(&input.licenses_json))
        .bind(&etag)
        .bind(input.source_kind.as_str())
        .bind(input.fetched_at)
        .execute(&mut *tx)
        .await?;
        let row = sqlx::query_as::<_, EngineSpecCacheRow>(
            "SELECT engine_id, engine_tag, specs_json, licenses_json, etag, source_kind, fetched_at \
             FROM worker_engine_spec_caches WHERE engine_id = ? AND engine_tag = ?",
        )
        .bind(&engine_id)
        .bind(&engine_tag)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        row.try_into_record()
    }

    async fn get_engine_spec_cache(
        &self,
        engine_id: &str,
        engine_tag: &str,
    ) -> anyhow::Result<Option<WorkerEngineSpecCacheRecord>> {
        let row = sqlx::query_as::<_, EngineSpecCacheRow>(
            "SELECT engine_id, engine_tag, specs_json, licenses_json, etag, source_kind, fetched_at \
             FROM worker_engine_spec_caches WHERE engine_id = ? AND engine_tag = ?",
        )
        .bind(engine_id)
        .bind(engine_tag)
        .fetch_optional(&self.pool)
        .await?;
        row.map(EngineSpecCacheRow::try_into_record).transpose()
    }

    async fn get_latest_engine_spec_cache(
        &self,
        engine_id: &str,
    ) -> anyhow::Result<Option<WorkerEngineSpecCacheRecord>> {
        let row = sqlx::query_as::<_, EngineSpecCacheRow>(
            "SELECT engine_id, engine_tag, specs_json, licenses_json, etag, source_kind, fetched_at \
             FROM worker_engine_spec_caches WHERE engine_id = ? \
             ORDER BY fetched_at DESC, engine_tag DESC LIMIT 1",
        )
        .bind(engine_id)
        .fetch_optional(&self.pool)
        .await?;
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
        let mut tx = self.pool.begin_write().await?;
        sqlx::query(
            "INSERT INTO worker_model_license_acceptances \
             (model_source_key, license_id, accepted_by, accepted_at) \
             VALUES (?, ?, ?, ?) \
             ON CONFLICT (model_source_key, license_id) DO UPDATE SET \
               accepted_by = excluded.accepted_by, \
               accepted_at = excluded.accepted_at",
        )
        .bind(&model_source_key)
        .bind(&license_id)
        .bind(&accepted_by)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        let row = sqlx::query_as::<_, LicenseAcceptanceRow>(
            "SELECT model_source_key, license_id, accepted_by, accepted_at \
             FROM worker_model_license_acceptances \
             WHERE model_source_key = ? AND license_id = ?",
        )
        .bind(&model_source_key)
        .bind(&license_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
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
             WHERE model_source_key = ? AND license_id = ?",
        )
        .bind(model_source_key)
        .bind(license_id)
        .fetch_optional(&self.pool)
        .await?;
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
                 WHERE model_source_key = ? \
                 ORDER BY model_source_key ASC, license_id ASC",
            )
            .bind(key)
            .fetch_all(&self.pool)
            .await?
        } else {
            sqlx::query_as::<_, LicenseAcceptanceRow>(
                "SELECT model_source_key, license_id, accepted_by, accepted_at \
                 FROM worker_model_license_acceptances \
                 ORDER BY model_source_key ASC, license_id ASC",
            )
            .fetch_all(&self.pool)
            .await?
        };
        Ok(rows.into_iter().map(Into::into).collect())
    }

    async fn create_download_job(
        &self,
        input: CreateWorkerModelDownloadJob,
        now: i64,
    ) -> anyhow::Result<WorkerModelDownloadJobRecord> {
        let worker_id = normalize_non_empty(&input.worker_id, "worker_id")?;
        let engine_id = normalize_non_empty(&input.engine_id, "engine_id")?;
        let worker_model_id = normalize_non_empty(&input.worker_model_id, "worker_model_id")?;
        validate_download_request_spec(&input.request_spec_json)?;
        let selected_mirror = input
            .selected_mirror
            .map(|m| normalize_non_empty(&m, "selected_mirror"))
            .transpose()?;
        let total_bytes = i64::try_from(input.total_bytes).context("total_bytes overflow")?;

        let mut tx = self.pool.begin_write().await?;
        let worker_exists: Option<String> =
            sqlx::query_scalar("SELECT id FROM workers WHERE id = ?")
                .bind(&worker_id)
                .fetch_optional(&mut *tx)
                .await?;
        anyhow::ensure!(worker_exists.is_some(), "worker not found: {worker_id}");

        if let Some((existing_id, existing_status)) = sqlx::query_as::<_, (String, String)>(
            "SELECT id, status FROM worker_model_download_jobs \
             WHERE worker_id = ? AND engine_id = ? AND worker_model_id = ? \
               AND status IN ('queued', 'running', 'paused') \
             LIMIT 1",
        )
        .bind(&worker_id)
        .bind(&engine_id)
        .bind(&worker_model_id)
        .fetch_optional(&mut *tx)
        .await?
        {
            return Err(ResourceInUseError::new(
                "download job already active for model",
                vec![ResourceBlocker {
                    kind: "model_download_job".to_owned(),
                    id: existing_id,
                    label: worker_model_id,
                    detail: Some(existing_status),
                }],
            )
            .into());
        }

        let id = new_uuid_v7();
        sqlx::query(
            "INSERT INTO worker_model_download_jobs \
             (id, worker_id, engine_id, worker_model_id, status, stage, request_spec_json, \
              total_bytes, downloaded_bytes, selected_mirror, retry_count, error_code, \
              error_message, created_at, updated_at, finished_at) \
             VALUES (?, ?, ?, ?, 'queued', 'preflight', ?, ?, 0, ?, 0, NULL, NULL, ?, ?, NULL)",
        )
        .bind(&id)
        .bind(&worker_id)
        .bind(&engine_id)
        .bind(&worker_model_id)
        .bind(Json(&input.request_spec_json))
        .bind(total_bytes)
        .bind(&selected_mirror)
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await?;

        let row = sqlx::query_as::<_, DownloadJobRow>(concat!(
            "SELECT ",
            download_job_columns!(),
            " FROM worker_model_download_jobs WHERE id = ?"
        ))
        .bind(&id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        row.try_into_record()
    }

    async fn get_download_job(
        &self,
        job_id: &str,
    ) -> anyhow::Result<Option<WorkerModelDownloadJobRecord>> {
        let row = sqlx::query_as::<_, DownloadJobRow>(concat!(
            "SELECT ",
            download_job_columns!(),
            " FROM worker_model_download_jobs WHERE id = ?"
        ))
        .bind(job_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(DownloadJobRow::try_into_record).transpose()
    }

    async fn list_download_jobs(
        &self,
        worker_id: Option<&str>,
        statuses: Option<&[WorkerDownloadJobStatus]>,
    ) -> anyhow::Result<Vec<WorkerModelDownloadJobRecord>> {
        let mut qb: QueryBuilder<Sqlite> = QueryBuilder::new(concat!(
            "SELECT ",
            download_job_columns!(),
            " FROM worker_model_download_jobs WHERE 1=1"
        ));
        if let Some(wid) = worker_id {
            qb.push(" AND worker_id = ");
            qb.push_bind(wid);
        }
        if let Some(set) = statuses {
            if set.is_empty() {
                return Ok(Vec::new());
            }
            qb.push(" AND status IN (");
            let mut sep = qb.separated(", ");
            for status in set {
                sep.push_bind(status.as_str());
            }
            sep.push_unseparated(")");
        }
        qb.push(" ORDER BY created_at ASC, id ASC");
        let rows = qb
            .build_query_as::<DownloadJobRow>()
            .fetch_all(&self.pool)
            .await?;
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
        let mirror_patch = match progress.selected_mirror {
            Some(Some(raw)) => Some(Some(normalize_non_empty(&raw, "selected_mirror")?)),
            Some(None) => Some(None),
            None => None,
        };
        let downloaded_bytes =
            i64::try_from(progress.downloaded_bytes).context("downloaded_bytes overflow")?;
        let total_bytes_patch = progress
            .total_bytes
            .map(i64::try_from)
            .transpose()
            .context("total_bytes overflow")?;

        let mut tx = self.pool.begin_write().await?;
        let Some(row) = sqlx::query_as::<_, DownloadJobRow>(concat!(
            "SELECT ",
            download_job_columns!(),
            " FROM worker_model_download_jobs WHERE id = ?"
        ))
        .bind(job_id)
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(None);
        };
        let current = row.try_into_record()?;
        let next_stage = progress.stage.or(current.stage);
        let next_total = total_bytes_patch.unwrap_or(current.total_bytes as i64);
        let next_mirror = mirror_patch.unwrap_or(current.selected_mirror);

        sqlx::query(
            "UPDATE worker_model_download_jobs \
             SET stage = ?, downloaded_bytes = ?, total_bytes = ?, selected_mirror = ?, updated_at = ? \
             WHERE id = ?",
        )
        .bind(next_stage.map(WorkerDownloadJobStage::as_str))
        .bind(downloaded_bytes)
        .bind(next_total)
        .bind(next_mirror)
        .bind(now)
        .bind(job_id)
        .execute(&mut *tx)
        .await?;

        let updated = sqlx::query_as::<_, DownloadJobRow>(concat!(
            "SELECT ",
            download_job_columns!(),
            " FROM worker_model_download_jobs WHERE id = ?"
        ))
        .bind(job_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(updated.try_into_record()?))
    }

    async fn transition_download_job(
        &self,
        job_id: &str,
        transition: TransitionDownloadJob,
        now: i64,
    ) -> anyhow::Result<Option<WorkerModelDownloadJobRecord>> {
        let mirror_patch = match transition.selected_mirror {
            Some(Some(raw)) => Some(Some(normalize_non_empty(&raw, "selected_mirror")?)),
            Some(None) => Some(None),
            None => None,
        };
        let error_code_patch = match transition.error_code {
            Some(Some(raw)) => Some(Some(normalize_non_empty(&raw, "error_code")?)),
            Some(None) => Some(None),
            None => None,
        };
        let downloaded_patch = transition
            .downloaded_bytes
            .map(i64::try_from)
            .transpose()
            .context("downloaded_bytes overflow")?;
        let total_patch = transition
            .total_bytes
            .map(i64::try_from)
            .transpose()
            .context("total_bytes overflow")?;

        let mut tx = self.pool.begin_write().await?;
        let Some(row) = sqlx::query_as::<_, DownloadJobRow>(concat!(
            "SELECT ",
            download_job_columns!(),
            " FROM worker_model_download_jobs WHERE id = ?"
        ))
        .bind(job_id)
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(None);
        };
        let current = row.try_into_record()?;
        anyhow::ensure!(
            transition.expected_statuses.contains(&current.status),
            "unexpected download job status {}; expected one of {:?}",
            current.status.as_str(),
            transition.expected_statuses
        );
        TransitionDownloadJob::validate_transition(current.status, transition.next_status)?;

        let next_stage = transition.stage.unwrap_or(current.stage);
        let next_downloaded = downloaded_patch.unwrap_or(current.downloaded_bytes as i64);
        let next_total = total_patch.unwrap_or(current.total_bytes as i64);
        let next_mirror = mirror_patch.unwrap_or(current.selected_mirror);
        let next_retry = if transition.increment_retry_count {
            i32::try_from(current.retry_count.saturating_add(1)).unwrap_or(i32::MAX)
        } else {
            current.retry_count as i32
        };
        let next_error_code = error_code_patch.unwrap_or(current.error_code);
        let next_error_message = transition.error_message.unwrap_or(current.error_message);
        let next_finished = if transition.next_status.is_terminal() {
            Some(now)
        } else {
            None
        };

        sqlx::query(
            "UPDATE worker_model_download_jobs \
             SET status = ?, stage = ?, downloaded_bytes = ?, total_bytes = ?, \
                 selected_mirror = ?, retry_count = ?, error_code = ?, error_message = ?, \
                 finished_at = ?, updated_at = ? \
             WHERE id = ?",
        )
        .bind(transition.next_status.as_str())
        .bind(next_stage.map(WorkerDownloadJobStage::as_str))
        .bind(next_downloaded)
        .bind(next_total)
        .bind(next_mirror)
        .bind(next_retry)
        .bind(next_error_code)
        .bind(next_error_message)
        .bind(next_finished)
        .bind(now)
        .bind(job_id)
        .execute(&mut *tx)
        .await?;

        let updated = sqlx::query_as::<_, DownloadJobRow>(concat!(
            "SELECT ",
            download_job_columns!(),
            " FROM worker_model_download_jobs WHERE id = ?"
        ))
        .bind(job_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(updated.try_into_record()?))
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
        let mut tx = self.pool.begin_write().await?;
        let res = sqlx::query(
            "DELETE FROM worker_enrollment_tokens \
             WHERE token_hash IN ( \
                 SELECT token_hash FROM worker_enrollment_tokens \
                 WHERE expires_at <= ? \
                    OR (consumed_at IS NOT NULL AND consumed_at <= ?) \
                    OR (revoked_at IS NOT NULL AND revoked_at <= ?) \
                 ORDER BY expires_at ASC, created_at ASC \
                 LIMIT ? \
             )",
        )
        .bind(now)
        .bind(inactive_cutoff_ms)
        .bind(inactive_cutoff_ms)
        .bind(limit_i64)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(res.rows_affected())
    }

    async fn sweep_expired_transfer_grants(
        &self,
        now: i64,
        inactive_cutoff_ms: i64,
        limit: u64,
    ) -> anyhow::Result<TransferGrantSweepResult> {
        if limit == 0 {
            return Ok(TransferGrantSweepResult::default());
        }
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut tx = self.pool.begin_write().await?;
        let victims: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT token_hash, source_kind, ephemeral_key \
             FROM worker_transfer_grants \
             WHERE expires_at <= ? \
                OR (status IN ('consumed', 'revoked') \
                    AND COALESCE(consumed_at, created_at) <= ?) \
             ORDER BY expires_at ASC, created_at ASC \
             LIMIT ?",
        )
        .bind(now)
        .bind(inactive_cutoff_ms)
        .bind(limit_i64)
        .fetch_all(&mut *tx)
        .await?;

        if victims.is_empty() {
            return Ok(TransferGrantSweepResult::default());
        }

        let mut qb: QueryBuilder<Sqlite> =
            QueryBuilder::new("DELETE FROM worker_transfer_grants WHERE token_hash IN (");
        let mut sep = qb.separated(", ");
        for (hash, _, _) in &victims {
            sep.push_bind(hash);
        }
        sep.push_unseparated(")");
        let res = qb.build().execute(&mut *tx).await?;

        let mut candidate_keys = Vec::new();
        let mut seen = HashSet::new();
        for (_, kind, eph) in victims {
            if kind.as_deref() == Some("ephemeral_file")
                && let Some(key) = eph
                && seen.insert(key.clone())
            {
                let still_used: Option<i64> = sqlx::query_scalar(
                    "SELECT 1 FROM worker_transfer_grants WHERE ephemeral_key = ? LIMIT 1",
                )
                .bind(&key)
                .fetch_optional(&mut *tx)
                .await?;
                if still_used.is_none() {
                    candidate_keys.push(key);
                }
            }
        }
        tx.commit().await?;

        Ok(TransferGrantSweepResult {
            deleted_count: res.rows_affected(),
            ephemeral_keys: candidate_keys,
        })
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
        let mut tx = self.pool.begin_write().await?;
        let res = sqlx::query(
            "DELETE FROM worker_credentials \
             WHERE key_id IN ( \
                 SELECT key_id FROM worker_credentials \
                 WHERE (status = 'retiring' AND expires_at <= ?) \
                    OR (status = 'revoked' \
                        AND (expires_at IS NULL OR expires_at <= ?) \
                        AND COALESCE(last_used_at, created_at) <= ?) \
                 ORDER BY COALESCE(expires_at, created_at) ASC, key_id ASC \
                 LIMIT ? \
             )",
        )
        .bind(now)
        .bind(now)
        .bind(revoked_cutoff_ms)
        .bind(limit_i64)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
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
        let mut tx = self.pool.begin_write().await?;
        let res = sqlx::query(
            "DELETE FROM worker_model_download_jobs \
             WHERE id IN ( \
                 SELECT id FROM worker_model_download_jobs \
                 WHERE status IN ('completed', 'failed', 'cancelled') \
                   AND finished_at IS NOT NULL \
                   AND finished_at <= ? \
                 ORDER BY finished_at ASC, id ASC \
                 LIMIT ? \
             )",
        )
        .bind(finished_before_ms)
        .bind(limit_i64)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(res.rows_affected())
    }

    async fn upsert_worker_telemetry_bucket(
        &self,
        bucket: &WorkerTelemetryBucketRecord,
    ) -> anyhow::Result<()> {
        bucket.validate()?;
        let sample_count = i64::try_from(bucket.sample_count).context("sample_count overflow")?;
        let vram_total_bytes = bucket
            .vram_total_bytes
            .map(i64::try_from)
            .transpose()
            .context("vram_total_bytes overflow")?;
        let vram_used_bytes_sum = bucket
            .vram_used_bytes_sum
            .map(i64::try_from)
            .transpose()
            .context("vram_used_bytes_sum overflow")?;
        let vram_used_bytes_max = bucket
            .vram_used_bytes_max
            .map(i64::try_from)
            .transpose()
            .context("vram_used_bytes_max overflow")?;
        let vram_sample_count =
            i64::try_from(bucket.vram_sample_count).context("vram_sample_count overflow")?;
        let gpu_utilization_sample_count = i64::try_from(bucket.gpu_utilization_sample_count)
            .context("gpu_utilization_sample_count overflow")?;
        let gpu_temperature_sample_count = i64::try_from(bucket.gpu_temperature_sample_count)
            .context("gpu_temperature_sample_count overflow")?;
        let ram_total_bytes = bucket
            .ram_total_bytes
            .map(i64::try_from)
            .transpose()
            .context("ram_total_bytes overflow")?;
        let ram_used_bytes_sum = bucket
            .ram_used_bytes_sum
            .map(i64::try_from)
            .transpose()
            .context("ram_used_bytes_sum overflow")?;
        let ram_used_bytes_max = bucket
            .ram_used_bytes_max
            .map(i64::try_from)
            .transpose()
            .context("ram_used_bytes_max overflow")?;
        let ram_sample_count =
            i64::try_from(bucket.ram_sample_count).context("ram_sample_count overflow")?;
        let cpu_utilization_sample_count = i64::try_from(bucket.cpu_utilization_sample_count)
            .context("cpu_utilization_sample_count overflow")?;
        let disk_total_bytes = bucket
            .disk_total_bytes
            .map(i64::try_from)
            .transpose()
            .context("disk_total_bytes overflow")?;
        let disk_available_bytes_min = bucket
            .disk_available_bytes_min
            .map(i64::try_from)
            .transpose()
            .context("disk_available_bytes_min overflow")?;
        let slots_used_sum =
            i64::try_from(bucket.slots_used_sum).context("slots_used_sum overflow")?;
        let active_tasks_sum =
            i64::try_from(bucket.active_tasks_sum).context("active_tasks_sum overflow")?;
        let queued_tasks_sum =
            i64::try_from(bucket.queued_tasks_sum).context("queued_tasks_sum overflow")?;

        let mut tx = self.pool.begin_write().await?;
        sqlx::query(
            "INSERT INTO worker_telemetry_buckets ( \
                 worker_id, bucket_start_ms, sample_count, \
                 vram_total_bytes, vram_used_bytes_sum, vram_used_bytes_max, vram_sample_count, \
                 gpu_utilization_percent_sum, gpu_utilization_percent_max, gpu_utilization_sample_count, \
                 gpu_temperature_celsius_sum, gpu_temperature_celsius_max, gpu_temperature_sample_count, \
                 ram_total_bytes, ram_used_bytes_sum, ram_used_bytes_max, ram_sample_count, \
                 cpu_utilization_percent_sum, cpu_utilization_percent_max, cpu_utilization_sample_count, \
                 disk_total_bytes, disk_available_bytes_min, \
                 slots_total_max, slots_used_sum, slots_used_max, \
                 active_tasks_sum, active_tasks_max, queued_tasks_sum, queued_tasks_max, \
                 active_downloads_max, updated_at \
             ) VALUES ( \
                 ?, ?, ?, \
                 ?, ?, ?, ?, \
                 ?, ?, ?, \
                 ?, ?, ?, \
                 ?, ?, ?, ?, \
                 ?, ?, ?, \
                 ?, ?, \
                 ?, ?, ?, \
                 ?, ?, ?, ?, \
                 ?, ? \
             ) \
             ON CONFLICT (worker_id, bucket_start_ms) DO UPDATE SET \
                 sample_count = worker_telemetry_buckets.sample_count + excluded.sample_count, \
                 vram_total_bytes = COALESCE(excluded.vram_total_bytes, worker_telemetry_buckets.vram_total_bytes), \
                 vram_used_bytes_sum = CASE \
                     WHEN worker_telemetry_buckets.vram_sample_count = 0 THEN excluded.vram_used_bytes_sum \
                     WHEN excluded.vram_sample_count = 0 THEN worker_telemetry_buckets.vram_used_bytes_sum \
                     ELSE worker_telemetry_buckets.vram_used_bytes_sum + excluded.vram_used_bytes_sum \
                 END, \
                 vram_used_bytes_max = CASE \
                     WHEN worker_telemetry_buckets.vram_used_bytes_max IS NULL THEN excluded.vram_used_bytes_max \
                     WHEN excluded.vram_used_bytes_max IS NULL THEN worker_telemetry_buckets.vram_used_bytes_max \
                     WHEN worker_telemetry_buckets.vram_used_bytes_max >= excluded.vram_used_bytes_max THEN worker_telemetry_buckets.vram_used_bytes_max \
                     ELSE excluded.vram_used_bytes_max \
                 END, \
                 vram_sample_count = worker_telemetry_buckets.vram_sample_count + excluded.vram_sample_count, \
                 gpu_utilization_percent_sum = CASE \
                     WHEN worker_telemetry_buckets.gpu_utilization_sample_count = 0 THEN excluded.gpu_utilization_percent_sum \
                     WHEN excluded.gpu_utilization_sample_count = 0 THEN worker_telemetry_buckets.gpu_utilization_percent_sum \
                     ELSE worker_telemetry_buckets.gpu_utilization_percent_sum + excluded.gpu_utilization_percent_sum \
                 END, \
                 gpu_utilization_percent_max = CASE \
                     WHEN worker_telemetry_buckets.gpu_utilization_percent_max IS NULL THEN excluded.gpu_utilization_percent_max \
                     WHEN excluded.gpu_utilization_percent_max IS NULL THEN worker_telemetry_buckets.gpu_utilization_percent_max \
                     WHEN worker_telemetry_buckets.gpu_utilization_percent_max >= excluded.gpu_utilization_percent_max THEN worker_telemetry_buckets.gpu_utilization_percent_max \
                     ELSE excluded.gpu_utilization_percent_max \
                 END, \
                 gpu_utilization_sample_count = worker_telemetry_buckets.gpu_utilization_sample_count + excluded.gpu_utilization_sample_count, \
                 gpu_temperature_celsius_sum = CASE \
                     WHEN worker_telemetry_buckets.gpu_temperature_sample_count = 0 THEN excluded.gpu_temperature_celsius_sum \
                     WHEN excluded.gpu_temperature_sample_count = 0 THEN worker_telemetry_buckets.gpu_temperature_celsius_sum \
                     ELSE worker_telemetry_buckets.gpu_temperature_celsius_sum + excluded.gpu_temperature_celsius_sum \
                 END, \
                 gpu_temperature_celsius_max = CASE \
                     WHEN worker_telemetry_buckets.gpu_temperature_celsius_max IS NULL THEN excluded.gpu_temperature_celsius_max \
                     WHEN excluded.gpu_temperature_celsius_max IS NULL THEN worker_telemetry_buckets.gpu_temperature_celsius_max \
                     WHEN worker_telemetry_buckets.gpu_temperature_celsius_max >= excluded.gpu_temperature_celsius_max THEN worker_telemetry_buckets.gpu_temperature_celsius_max \
                     ELSE excluded.gpu_temperature_celsius_max \
                 END, \
                 gpu_temperature_sample_count = worker_telemetry_buckets.gpu_temperature_sample_count + excluded.gpu_temperature_sample_count, \
                 ram_total_bytes = COALESCE(excluded.ram_total_bytes, worker_telemetry_buckets.ram_total_bytes), \
                 ram_used_bytes_sum = CASE \
                     WHEN worker_telemetry_buckets.ram_sample_count = 0 THEN excluded.ram_used_bytes_sum \
                     WHEN excluded.ram_sample_count = 0 THEN worker_telemetry_buckets.ram_used_bytes_sum \
                     ELSE worker_telemetry_buckets.ram_used_bytes_sum + excluded.ram_used_bytes_sum \
                 END, \
                 ram_used_bytes_max = CASE \
                     WHEN worker_telemetry_buckets.ram_used_bytes_max IS NULL THEN excluded.ram_used_bytes_max \
                     WHEN excluded.ram_used_bytes_max IS NULL THEN worker_telemetry_buckets.ram_used_bytes_max \
                     WHEN worker_telemetry_buckets.ram_used_bytes_max >= excluded.ram_used_bytes_max THEN worker_telemetry_buckets.ram_used_bytes_max \
                     ELSE excluded.ram_used_bytes_max \
                 END, \
                 ram_sample_count = worker_telemetry_buckets.ram_sample_count + excluded.ram_sample_count, \
                 cpu_utilization_percent_sum = CASE \
                     WHEN worker_telemetry_buckets.cpu_utilization_sample_count = 0 THEN excluded.cpu_utilization_percent_sum \
                     WHEN excluded.cpu_utilization_sample_count = 0 THEN worker_telemetry_buckets.cpu_utilization_percent_sum \
                     ELSE worker_telemetry_buckets.cpu_utilization_percent_sum + excluded.cpu_utilization_percent_sum \
                 END, \
                 cpu_utilization_percent_max = CASE \
                     WHEN worker_telemetry_buckets.cpu_utilization_percent_max IS NULL THEN excluded.cpu_utilization_percent_max \
                     WHEN excluded.cpu_utilization_percent_max IS NULL THEN worker_telemetry_buckets.cpu_utilization_percent_max \
                     WHEN worker_telemetry_buckets.cpu_utilization_percent_max >= excluded.cpu_utilization_percent_max THEN worker_telemetry_buckets.cpu_utilization_percent_max \
                     ELSE excluded.cpu_utilization_percent_max \
                 END, \
                 cpu_utilization_sample_count = worker_telemetry_buckets.cpu_utilization_sample_count + excluded.cpu_utilization_sample_count, \
                 disk_total_bytes = COALESCE(excluded.disk_total_bytes, worker_telemetry_buckets.disk_total_bytes), \
                 disk_available_bytes_min = CASE \
                     WHEN worker_telemetry_buckets.disk_available_bytes_min IS NULL THEN excluded.disk_available_bytes_min \
                     WHEN excluded.disk_available_bytes_min IS NULL THEN worker_telemetry_buckets.disk_available_bytes_min \
                     WHEN worker_telemetry_buckets.disk_available_bytes_min <= excluded.disk_available_bytes_min THEN worker_telemetry_buckets.disk_available_bytes_min \
                     ELSE excluded.disk_available_bytes_min \
                 END, \
                 slots_total_max = CASE WHEN worker_telemetry_buckets.slots_total_max >= excluded.slots_total_max THEN worker_telemetry_buckets.slots_total_max ELSE excluded.slots_total_max END, \
                 slots_used_sum = worker_telemetry_buckets.slots_used_sum + excluded.slots_used_sum, \
                 slots_used_max = CASE WHEN worker_telemetry_buckets.slots_used_max >= excluded.slots_used_max THEN worker_telemetry_buckets.slots_used_max ELSE excluded.slots_used_max END, \
                 active_tasks_sum = worker_telemetry_buckets.active_tasks_sum + excluded.active_tasks_sum, \
                 active_tasks_max = CASE WHEN worker_telemetry_buckets.active_tasks_max >= excluded.active_tasks_max THEN worker_telemetry_buckets.active_tasks_max ELSE excluded.active_tasks_max END, \
                 queued_tasks_sum = worker_telemetry_buckets.queued_tasks_sum + excluded.queued_tasks_sum, \
                 queued_tasks_max = CASE WHEN worker_telemetry_buckets.queued_tasks_max >= excluded.queued_tasks_max THEN worker_telemetry_buckets.queued_tasks_max ELSE excluded.queued_tasks_max END, \
                 active_downloads_max = CASE WHEN worker_telemetry_buckets.active_downloads_max >= excluded.active_downloads_max THEN worker_telemetry_buckets.active_downloads_max ELSE excluded.active_downloads_max END, \
                 updated_at = CASE WHEN worker_telemetry_buckets.updated_at >= excluded.updated_at THEN worker_telemetry_buckets.updated_at ELSE excluded.updated_at END",
        )
        .bind(&bucket.worker_id)
        .bind(bucket.bucket_start_ms)
        .bind(sample_count)
        .bind(vram_total_bytes)
        .bind(vram_used_bytes_sum)
        .bind(vram_used_bytes_max)
        .bind(vram_sample_count)
        .bind(bucket.gpu_utilization_percent_sum)
        .bind(bucket.gpu_utilization_percent_max)
        .bind(gpu_utilization_sample_count)
        .bind(bucket.gpu_temperature_celsius_sum)
        .bind(bucket.gpu_temperature_celsius_max)
        .bind(gpu_temperature_sample_count)
        .bind(ram_total_bytes)
        .bind(ram_used_bytes_sum)
        .bind(ram_used_bytes_max)
        .bind(ram_sample_count)
        .bind(bucket.cpu_utilization_percent_sum)
        .bind(bucket.cpu_utilization_percent_max)
        .bind(cpu_utilization_sample_count)
        .bind(disk_total_bytes)
        .bind(disk_available_bytes_min)
        .bind(i64::from(bucket.slots_total_max))
        .bind(slots_used_sum)
        .bind(i64::from(bucket.slots_used_max))
        .bind(active_tasks_sum)
        .bind(i64::from(bucket.active_tasks_max))
        .bind(queued_tasks_sum)
        .bind(i64::from(bucket.queued_tasks_max))
        .bind(i64::from(bucket.active_downloads_max))
        .bind(bucket.updated_at)
        .execute(&mut *tx)
        .await?;

        for gpu in &bucket.gpu_devices {
            let gpu_vram_total = gpu
                .vram_total_bytes
                .map(i64::try_from)
                .transpose()
                .context("gpu vram_total_bytes overflow")?;
            let gpu_vram_sum = gpu
                .vram_used_bytes_sum
                .map(i64::try_from)
                .transpose()
                .context("gpu vram_used_bytes_sum overflow")?;
            let gpu_vram_max = gpu
                .vram_used_bytes_max
                .map(i64::try_from)
                .transpose()
                .context("gpu vram_used_bytes_max overflow")?;
            let gpu_vram_cnt =
                i64::try_from(gpu.vram_sample_count).context("gpu vram_sample_count overflow")?;
            let gpu_util_cnt = i64::try_from(gpu.gpu_utilization_sample_count)
                .context("gpu utilization_sample_count overflow")?;
            let gpu_temp_cnt = i64::try_from(gpu.gpu_temperature_sample_count)
                .context("gpu temperature_sample_count overflow")?;

            sqlx::query(
                "INSERT INTO worker_telemetry_gpu_buckets ( \
                     worker_id, bucket_start_ms, device_id, \
                     vram_total_bytes, vram_used_bytes_sum, vram_used_bytes_max, vram_sample_count, \
                     gpu_utilization_percent_sum, gpu_utilization_percent_max, gpu_utilization_sample_count, \
                     gpu_temperature_celsius_sum, gpu_temperature_celsius_max, gpu_temperature_sample_count, \
                     updated_at \
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT (worker_id, bucket_start_ms, device_id) DO UPDATE SET \
                     vram_total_bytes = COALESCE(excluded.vram_total_bytes, worker_telemetry_gpu_buckets.vram_total_bytes), \
                     vram_used_bytes_sum = CASE \
                         WHEN worker_telemetry_gpu_buckets.vram_sample_count = 0 THEN excluded.vram_used_bytes_sum \
                         WHEN excluded.vram_sample_count = 0 THEN worker_telemetry_gpu_buckets.vram_used_bytes_sum \
                         ELSE worker_telemetry_gpu_buckets.vram_used_bytes_sum + excluded.vram_used_bytes_sum \
                     END, \
                     vram_used_bytes_max = CASE \
                         WHEN worker_telemetry_gpu_buckets.vram_used_bytes_max IS NULL THEN excluded.vram_used_bytes_max \
                         WHEN excluded.vram_used_bytes_max IS NULL THEN worker_telemetry_gpu_buckets.vram_used_bytes_max \
                         WHEN worker_telemetry_gpu_buckets.vram_used_bytes_max >= excluded.vram_used_bytes_max THEN worker_telemetry_gpu_buckets.vram_used_bytes_max \
                         ELSE excluded.vram_used_bytes_max \
                     END, \
                     vram_sample_count = worker_telemetry_gpu_buckets.vram_sample_count + excluded.vram_sample_count, \
                     gpu_utilization_percent_sum = CASE \
                         WHEN worker_telemetry_gpu_buckets.gpu_utilization_sample_count = 0 THEN excluded.gpu_utilization_percent_sum \
                         WHEN excluded.gpu_utilization_sample_count = 0 THEN worker_telemetry_gpu_buckets.gpu_utilization_percent_sum \
                         ELSE worker_telemetry_gpu_buckets.gpu_utilization_percent_sum + excluded.gpu_utilization_percent_sum \
                     END, \
                     gpu_utilization_percent_max = CASE \
                         WHEN worker_telemetry_gpu_buckets.gpu_utilization_percent_max IS NULL THEN excluded.gpu_utilization_percent_max \
                         WHEN excluded.gpu_utilization_percent_max IS NULL THEN worker_telemetry_gpu_buckets.gpu_utilization_percent_max \
                         WHEN worker_telemetry_gpu_buckets.gpu_utilization_percent_max >= excluded.gpu_utilization_percent_max THEN worker_telemetry_gpu_buckets.gpu_utilization_percent_max \
                         ELSE excluded.gpu_utilization_percent_max \
                     END, \
                     gpu_utilization_sample_count = worker_telemetry_gpu_buckets.gpu_utilization_sample_count + excluded.gpu_utilization_sample_count, \
                     gpu_temperature_celsius_sum = CASE \
                         WHEN worker_telemetry_gpu_buckets.gpu_temperature_sample_count = 0 THEN excluded.gpu_temperature_celsius_sum \
                         WHEN excluded.gpu_temperature_sample_count = 0 THEN worker_telemetry_gpu_buckets.gpu_temperature_celsius_sum \
                         ELSE worker_telemetry_gpu_buckets.gpu_temperature_celsius_sum + excluded.gpu_temperature_celsius_sum \
                     END, \
                     gpu_temperature_celsius_max = CASE \
                         WHEN worker_telemetry_gpu_buckets.gpu_temperature_celsius_max IS NULL THEN excluded.gpu_temperature_celsius_max \
                         WHEN excluded.gpu_temperature_celsius_max IS NULL THEN worker_telemetry_gpu_buckets.gpu_temperature_celsius_max \
                         WHEN worker_telemetry_gpu_buckets.gpu_temperature_celsius_max >= excluded.gpu_temperature_celsius_max THEN worker_telemetry_gpu_buckets.gpu_temperature_celsius_max \
                         ELSE excluded.gpu_temperature_celsius_max \
                     END, \
                     gpu_temperature_sample_count = worker_telemetry_gpu_buckets.gpu_temperature_sample_count + excluded.gpu_temperature_sample_count, \
                     updated_at = CASE WHEN worker_telemetry_gpu_buckets.updated_at >= excluded.updated_at THEN worker_telemetry_gpu_buckets.updated_at ELSE excluded.updated_at END",
            )
            .bind(&bucket.worker_id)
            .bind(bucket.bucket_start_ms)
            .bind(&gpu.device_id)
            .bind(gpu_vram_total)
            .bind(gpu_vram_sum)
            .bind(gpu_vram_max)
            .bind(gpu_vram_cnt)
            .bind(gpu.gpu_utilization_percent_sum)
            .bind(gpu.gpu_utilization_percent_max)
            .bind(gpu_util_cnt)
            .bind(gpu.gpu_temperature_celsius_sum)
            .bind(gpu.gpu_temperature_celsius_max)
            .bind(gpu_temp_cnt)
            .bind(bucket.updated_at)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(())
    }

    async fn list_worker_telemetry_buckets(
        &self,
        worker_id: &str,
        start_ms: i64,
        end_ms: i64,
    ) -> anyhow::Result<Vec<WorkerTelemetryBucketRecord>> {
        if end_ms < start_ms {
            return Ok(Vec::new());
        }
        let rows = sqlx::query_as::<_, WorkerTelemetryBucketRow>(
            "SELECT worker_id, bucket_start_ms, sample_count, \
                    vram_total_bytes, vram_used_bytes_sum, vram_used_bytes_max, vram_sample_count, \
                    gpu_utilization_percent_sum, gpu_utilization_percent_max, gpu_utilization_sample_count, \
                    gpu_temperature_celsius_sum, gpu_temperature_celsius_max, gpu_temperature_sample_count, \
                    ram_total_bytes, ram_used_bytes_sum, ram_used_bytes_max, ram_sample_count, \
                    cpu_utilization_percent_sum, cpu_utilization_percent_max, cpu_utilization_sample_count, \
                    disk_total_bytes, disk_available_bytes_min, \
                    slots_total_max, slots_used_sum, slots_used_max, \
                    active_tasks_sum, active_tasks_max, queued_tasks_sum, queued_tasks_max, \
                    active_downloads_max, updated_at \
             FROM worker_telemetry_buckets \
             WHERE worker_id = ? AND bucket_start_ms >= ? AND bucket_start_ms <= ? \
             ORDER BY bucket_start_ms ASC",
        )
        .bind(worker_id)
        .bind(start_ms)
        .bind(end_ms)
        .fetch_all(&self.pool)
        .await?;
        let mut records: Vec<WorkerTelemetryBucketRecord> = rows
            .into_iter()
            .map(WorkerTelemetryBucketRow::try_into_record)
            .collect::<anyhow::Result<Vec<_>>>()?;

        if !records.is_empty() {
            let gpu_rows = sqlx::query_as::<_, WorkerTelemetryGpuBucketRow>(
                "SELECT bucket_start_ms, device_id, \
                        vram_total_bytes, vram_used_bytes_sum, vram_used_bytes_max, vram_sample_count, \
                        gpu_utilization_percent_sum, gpu_utilization_percent_max, gpu_utilization_sample_count, \
                        gpu_temperature_celsius_sum, gpu_temperature_celsius_max, gpu_temperature_sample_count \
                 FROM worker_telemetry_gpu_buckets \
                 WHERE worker_id = ? AND bucket_start_ms >= ? AND bucket_start_ms <= ? \
                 ORDER BY bucket_start_ms ASC, device_id ASC",
            )
            .bind(worker_id)
            .bind(start_ms)
            .bind(end_ms)
            .fetch_all(&self.pool)
            .await?;

            let mut idx_by_ts: std::collections::HashMap<i64, usize> =
                std::collections::HashMap::with_capacity(records.len());
            for (idx, rec) in records.iter().enumerate() {
                idx_by_ts.insert(rec.bucket_start_ms, idx);
            }
            for gpu_row in gpu_rows {
                let ts = gpu_row.bucket_start_ms;
                let gpu_rec = gpu_row.try_into_record()?;
                if let Some(&idx) = idx_by_ts.get(&ts) {
                    records[idx].gpu_devices.push(gpu_rec);
                }
            }
        }

        Ok(records)
    }

    async fn sweep_worker_telemetry_buckets(
        &self,
        before_ms: i64,
        limit: u64,
    ) -> anyhow::Result<u64> {
        if limit == 0 {
            return Ok(0);
        }
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut tx = self.pool.begin_write().await?;
        let res = sqlx::query(
            "DELETE FROM worker_telemetry_buckets \
             WHERE rowid IN ( \
                 SELECT rowid FROM worker_telemetry_buckets \
                 WHERE bucket_start_ms < ? \
                 ORDER BY bucket_start_ms ASC, worker_id ASC \
                 LIMIT ? \
             )",
        )
        .bind(before_ms)
        .bind(limit_i64)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(res.rows_affected())
    }
}

#[derive(sqlx::FromRow)]
struct WorkerTelemetryBucketRow {
    worker_id: String,
    bucket_start_ms: i64,
    sample_count: i64,
    vram_total_bytes: Option<i64>,
    vram_used_bytes_sum: Option<i64>,
    vram_used_bytes_max: Option<i64>,
    vram_sample_count: i64,
    gpu_utilization_percent_sum: Option<f64>,
    gpu_utilization_percent_max: Option<f64>,
    gpu_utilization_sample_count: i64,
    gpu_temperature_celsius_sum: Option<f64>,
    gpu_temperature_celsius_max: Option<f64>,
    gpu_temperature_sample_count: i64,
    ram_total_bytes: Option<i64>,
    ram_used_bytes_sum: Option<i64>,
    ram_used_bytes_max: Option<i64>,
    ram_sample_count: i64,
    cpu_utilization_percent_sum: Option<f64>,
    cpu_utilization_percent_max: Option<f64>,
    cpu_utilization_sample_count: i64,
    disk_total_bytes: Option<i64>,
    disk_available_bytes_min: Option<i64>,
    slots_total_max: i64,
    slots_used_sum: i64,
    slots_used_max: i64,
    active_tasks_sum: i64,
    active_tasks_max: i64,
    queued_tasks_sum: i64,
    queued_tasks_max: i64,
    active_downloads_max: i64,
    updated_at: i64,
}

impl WorkerTelemetryBucketRow {
    fn try_into_record(self) -> anyhow::Result<WorkerTelemetryBucketRecord> {
        Ok(WorkerTelemetryBucketRecord {
            worker_id: self.worker_id,
            bucket_start_ms: self.bucket_start_ms,
            sample_count: u64::try_from(self.sample_count).context("negative sample_count")?,
            vram_total_bytes: self
                .vram_total_bytes
                .map(u64::try_from)
                .transpose()
                .context("negative vram_total_bytes")?,
            vram_used_bytes_sum: self
                .vram_used_bytes_sum
                .map(u64::try_from)
                .transpose()
                .context("negative vram_used_bytes_sum")?,
            vram_used_bytes_max: self
                .vram_used_bytes_max
                .map(u64::try_from)
                .transpose()
                .context("negative vram_used_bytes_max")?,
            vram_sample_count: u64::try_from(self.vram_sample_count)
                .context("negative vram_sample_count")?,
            gpu_utilization_percent_sum: self.gpu_utilization_percent_sum,
            gpu_utilization_percent_max: self.gpu_utilization_percent_max,
            gpu_utilization_sample_count: u64::try_from(self.gpu_utilization_sample_count)
                .context("negative gpu_utilization_sample_count")?,
            gpu_temperature_celsius_sum: self.gpu_temperature_celsius_sum,
            gpu_temperature_celsius_max: self.gpu_temperature_celsius_max,
            gpu_temperature_sample_count: u64::try_from(self.gpu_temperature_sample_count)
                .context("negative gpu_temperature_sample_count")?,
            ram_total_bytes: self
                .ram_total_bytes
                .map(u64::try_from)
                .transpose()
                .context("negative ram_total_bytes")?,
            ram_used_bytes_sum: self
                .ram_used_bytes_sum
                .map(u64::try_from)
                .transpose()
                .context("negative ram_used_bytes_sum")?,
            ram_used_bytes_max: self
                .ram_used_bytes_max
                .map(u64::try_from)
                .transpose()
                .context("negative ram_used_bytes_max")?,
            ram_sample_count: u64::try_from(self.ram_sample_count)
                .context("negative ram_sample_count")?,
            cpu_utilization_percent_sum: self.cpu_utilization_percent_sum,
            cpu_utilization_percent_max: self.cpu_utilization_percent_max,
            cpu_utilization_sample_count: u64::try_from(self.cpu_utilization_sample_count)
                .context("negative cpu_utilization_sample_count")?,
            disk_total_bytes: self
                .disk_total_bytes
                .map(u64::try_from)
                .transpose()
                .context("negative disk_total_bytes")?,
            disk_available_bytes_min: self
                .disk_available_bytes_min
                .map(u64::try_from)
                .transpose()
                .context("negative disk_available_bytes_min")?,
            slots_total_max: u32::try_from(self.slots_total_max)
                .context("invalid slots_total_max")?,
            slots_used_sum: u64::try_from(self.slots_used_sum)
                .context("negative slots_used_sum")?,
            slots_used_max: u32::try_from(self.slots_used_max).context("invalid slots_used_max")?,
            active_tasks_sum: u64::try_from(self.active_tasks_sum)
                .context("negative active_tasks_sum")?,
            active_tasks_max: u32::try_from(self.active_tasks_max)
                .context("invalid active_tasks_max")?,
            queued_tasks_sum: u64::try_from(self.queued_tasks_sum)
                .context("negative queued_tasks_sum")?,
            queued_tasks_max: u32::try_from(self.queued_tasks_max)
                .context("invalid queued_tasks_max")?,
            active_downloads_max: u32::try_from(self.active_downloads_max)
                .context("invalid active_downloads_max")?,
            updated_at: self.updated_at,
            gpu_devices: Vec::new(),
        })
    }
}

#[derive(sqlx::FromRow)]
struct WorkerTelemetryGpuBucketRow {
    bucket_start_ms: i64,
    device_id: String,
    vram_total_bytes: Option<i64>,
    vram_used_bytes_sum: Option<i64>,
    vram_used_bytes_max: Option<i64>,
    vram_sample_count: i64,
    gpu_utilization_percent_sum: Option<f64>,
    gpu_utilization_percent_max: Option<f64>,
    gpu_utilization_sample_count: i64,
    gpu_temperature_celsius_sum: Option<f64>,
    gpu_temperature_celsius_max: Option<f64>,
    gpu_temperature_sample_count: i64,
}

impl WorkerTelemetryGpuBucketRow {
    fn try_into_record(self) -> anyhow::Result<crate::worker::WorkerTelemetryGpuBucketRecord> {
        Ok(crate::worker::WorkerTelemetryGpuBucketRecord {
            device_id: self.device_id,
            vram_total_bytes: self
                .vram_total_bytes
                .map(u64::try_from)
                .transpose()
                .context("negative gpu vram_total_bytes")?,
            vram_used_bytes_sum: self
                .vram_used_bytes_sum
                .map(u64::try_from)
                .transpose()
                .context("negative gpu vram_used_bytes_sum")?,
            vram_used_bytes_max: self
                .vram_used_bytes_max
                .map(u64::try_from)
                .transpose()
                .context("negative gpu vram_used_bytes_max")?,
            vram_sample_count: u64::try_from(self.vram_sample_count)
                .context("negative gpu vram_sample_count")?,
            gpu_utilization_percent_sum: self.gpu_utilization_percent_sum,
            gpu_utilization_percent_max: self.gpu_utilization_percent_max,
            gpu_utilization_sample_count: u64::try_from(self.gpu_utilization_sample_count)
                .context("negative gpu utilization_sample_count")?,
            gpu_temperature_celsius_sum: self.gpu_temperature_celsius_sum,
            gpu_temperature_celsius_max: self.gpu_temperature_celsius_max,
            gpu_temperature_sample_count: u64::try_from(self.gpu_temperature_sample_count)
                .context("negative gpu temperature_sample_count")?,
        })
    }
}

#[async_trait]
impl AudioTranscriptDerivativeStore for SqliteStorage {
    async fn find_derivative(
        &self,
        principal: &str,
        source_artifact_id: &str,
        stt_route_id: &str,
        params_hash: &str,
    ) -> anyhow::Result<Option<AudioTranscriptDerivativeRecord>> {
        let row = sqlx::query_as::<_, AudioTranscriptRow>(
            "SELECT source_artifact_id, stt_route_id, params_hash, principal, \
                    derivative_artifact_id, audio_duration_ms, created_at \
             FROM audio_transcript_derivatives \
             WHERE source_artifact_id = ? AND stt_route_id = ? AND params_hash = ? AND principal = ?",
        )
        .bind(source_artifact_id)
        .bind(stt_route_id)
        .bind(params_hash)
        .bind(principal)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(Into::into))
    }

    async fn find_latest_for_source(
        &self,
        principal: &str,
        source_artifact_id: &str,
    ) -> anyhow::Result<Option<AudioTranscriptDerivativeRecord>> {
        let row = sqlx::query_as::<_, AudioTranscriptRow>(
            "SELECT source_artifact_id, stt_route_id, params_hash, principal, \
                    derivative_artifact_id, audio_duration_ms, created_at \
             FROM audio_transcript_derivatives \
             WHERE source_artifact_id = ? AND principal = ? \
             ORDER BY created_at DESC LIMIT 1",
        )
        .bind(source_artifact_id)
        .bind(principal)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(Into::into))
    }

    async fn insert_ignore(&self, input: UpsertAudioTranscriptDerivative) -> anyhow::Result<bool> {
        let source_artifact_id =
            normalize_non_empty(&input.source_artifact_id, "source_artifact_id")?;
        let stt_route_id = normalize_non_empty(&input.stt_route_id, "stt_route_id")?;
        let params_hash = normalize_non_empty(&input.params_hash, "params_hash")?;
        let principal = normalize_non_empty(&input.principal, "principal")?;
        let derivative_artifact_id =
            normalize_non_empty(&input.derivative_artifact_id, "derivative_artifact_id")?;
        let audio_duration_ms = input
            .audio_duration_ms
            .map(i64::try_from)
            .transpose()
            .context("audio_duration_ms overflow")?;
        let mut tx = self.pool.begin_write().await?;
        let res = sqlx::query(
            "INSERT INTO audio_transcript_derivatives \
             (source_artifact_id, stt_route_id, params_hash, principal, \
              derivative_artifact_id, audio_duration_ms, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (source_artifact_id, stt_route_id, params_hash) DO NOTHING",
        )
        .bind(&source_artifact_id)
        .bind(&stt_route_id)
        .bind(&params_hash)
        .bind(&principal)
        .bind(&derivative_artifact_id)
        .bind(audio_duration_ms)
        .bind(input.created_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(res.rows_affected() == 1)
    }

    async fn delete_by_artifact(&self, artifact_id: &str) -> anyhow::Result<u64> {
        let mut tx = self.pool.begin_write().await?;
        let res = sqlx::query(
            "DELETE FROM audio_transcript_derivatives \
             WHERE source_artifact_id = ? OR derivative_artifact_id = ?",
        )
        .bind(artifact_id)
        .bind(artifact_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(res.rows_affected())
    }

    async fn purge_principal(&self, principal: &str) -> anyhow::Result<u64> {
        let mut tx = self.pool.begin_write().await?;
        let res = sqlx::query("DELETE FROM audio_transcript_derivatives WHERE principal = ?")
            .bind(principal)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(res.rows_affected())
    }
}
