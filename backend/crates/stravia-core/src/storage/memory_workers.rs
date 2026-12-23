use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::Context;
use async_trait::async_trait;
use stravia_worker_contract::{
    DeploymentMode, HardwareSnapshot, ModelInstallState, RuntimeSnapshot, WorkerAdminState,
};

use crate::error::{ResourceBlocker, ResourceInUseError};
use crate::storage::MemoryStorage;
use crate::storage::traits::{AudioTranscriptDerivativeStore, WorkerStore};
use stravia_worker::crypto::{
    generate_enrollment_token, generate_transfer_token, generate_worker_credential, new_uuid_v7,
    parse_worker_credential, sha256_hex, verify_secret_hash,
};
use stravia_worker::types::{
    normalize_non_empty, validate_download_request_spec, validate_issue_transfer_grant,
    validate_json_object, validate_json_object_or_array,
};
use stravia_worker::{
    AudioTranscriptDerivativeRecord, ConsumeEnrollmentResult, CreateManagedSidecarWorker,
    CreateWorker, CreateWorkerModelDownloadJob, DownloadTransferSource, IssueTransferGrant,
    IssuedEnrollmentToken, IssuedTransferGrant, IssuedWorkerCredential, ReportedWorkerModel,
    TransferDirection, TransferGrantStatus, TransferGrantSweepResult, TransitionDownloadJob,
    UpdateDownloadJobProgress, UpdateWorker, UpdateWorkerModelOperations,
    UpsertAudioTranscriptDerivative, UpsertWorkerEngineSpecCache, VerifiedWorkerCredential,
    WorkerCredentialRecord, WorkerCredentialStatus, WorkerDeleteGuard, WorkerDownloadJobStatus,
    WorkerEngineSpecCacheRecord, WorkerEnrollmentTokenRecord, WorkerListFilter,
    WorkerModelDownloadJobRecord, WorkerModelLicenseAcceptanceRecord, WorkerModelRecord,
    WorkerModelSelectionPolicy, WorkerRecord, WorkerTelemetryBucketRecord,
    WorkerTransferGrantRecord, token_hash_for_raw,
};

#[derive(Debug, Clone)]
pub(crate) struct MemoryWorkerRouteBinding {
    pub(crate) route_model_id: String,
    pub(crate) worker_id: String,
    pub(crate) worker_engine_id: String,
    pub(crate) worker_model_id: String,
}

#[derive(Default)]
pub(crate) struct MemoryWorkerState {
    pub(crate) workers: BTreeMap<String, WorkerRecord>,
    pub(crate) credentials: HashMap<String, WorkerCredentialRecord>,
    pub(crate) enrollment_tokens: HashMap<String, WorkerEnrollmentTokenRecord>,
    pub(crate) models: BTreeMap<(String, String, String), WorkerModelRecord>,
    pub(crate) text_route_spaces: HashMap<String, String>,
    pub(crate) transfer_grants: HashMap<String, WorkerTransferGrantRecord>,
    pub(crate) engine_spec_caches: BTreeMap<(String, String), WorkerEngineSpecCacheRecord>,
    pub(crate) license_acceptances: BTreeMap<(String, String), WorkerModelLicenseAcceptanceRecord>,
    pub(crate) download_jobs: BTreeMap<String, WorkerModelDownloadJobRecord>,
    pub(crate) telemetry_buckets: BTreeMap<(String, i64), WorkerTelemetryBucketRecord>,
    pub(crate) audio_transcripts:
        BTreeMap<(String, String, String), AudioTranscriptDerivativeRecord>,
    pub(crate) route_bindings: Vec<MemoryWorkerRouteBinding>,
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl MemoryWorkerState {
    fn ensure_download_slot(
        &self,
        worker_id: &str,
        engine_id: &str,
        model: &str,
    ) -> anyhow::Result<()> {
        if let Some(job) = self.download_jobs.values().find(|job| {
            job.worker_id == worker_id
                && job.engine_id == engine_id
                && job.worker_model_id == model
                && job.status.is_active()
        }) {
            return Err(super::active_download_conflict(
                model,
                job.id.clone(),
                job.status.as_str().to_owned(),
            )
            .into());
        }
        Ok(())
    }

    pub(super) fn freeze_text_space(
        &mut self,
        route_key: &str,
        purpose: Option<crate::db::models::RoutePurpose>,
        targets: &[crate::db::models::TargetConfig],
    ) -> anyhow::Result<()> {
        let Some(purpose) = purpose.filter(|p| p.is_text_retrieval()) else {
            return Ok(());
        };
        let frozen = self.text_route_spaces.get(route_key).map(String::as_str);
        let models = targets.iter().map(|target| {
            let (worker, engine, model) = target.destination.as_worker()?;
            let record =
                self.models
                    .get(&(worker.to_string(), engine.to_string(), model.to_string()))?;
            Some((record.engine_id.as_str(), &record.capabilities))
        });
        if let Some(space) = super::checked_text_space(purpose, frozen, models)? {
            self.text_route_spaces.insert(route_key.to_owned(), space);
        }
        Ok(())
    }

    fn worker_blockers(&self, worker_id: &str) -> Vec<ResourceBlocker> {
        let mut seen = std::collections::HashSet::new();
        self.route_bindings
            .iter()
            .filter(|binding| binding.worker_id == worker_id)
            .filter(|binding| seen.insert(binding.route_model_id.clone()))
            .map(|binding| ResourceBlocker {
                kind: "route".to_owned(),
                id: binding.route_model_id.clone(),
                label: binding.route_model_id.clone(),
                detail: Some(format!(
                    "worker_engine={}, model={}",
                    binding.worker_engine_id, binding.worker_model_id
                )),
            })
            .collect()
    }

    fn model_blockers(
        &self,
        worker_id: &str,
        engine_id: &str,
        model_id: &str,
    ) -> Vec<ResourceBlocker> {
        let mut seen = std::collections::HashSet::new();
        self.route_bindings
            .iter()
            .filter(|binding| {
                binding.worker_id == worker_id
                    && binding.worker_engine_id == engine_id
                    && binding.worker_model_id == model_id
            })
            .filter(|binding| seen.insert(binding.route_model_id.clone()))
            .map(|binding| ResourceBlocker {
                kind: "route".to_owned(),
                id: binding.route_model_id.clone(),
                label: binding.route_model_id.clone(),
                detail: Some(format!("worker={worker_id}, engine={engine_id}")),
            })
            .collect()
    }
}

#[async_trait]
impl WorkerStore for MemoryStorage {
    async fn create_worker(&self, input: CreateWorker) -> anyhow::Result<WorkerRecord> {
        let name = normalize_non_empty(&input.name, "worker name")?;
        if let Some(cost) = input.cost_config_json.as_ref() {
            validate_json_object(cost, "cost_config_json")?;
        }
        let now = now_ms();
        let mut state = self.worker_state.write().await;
        if input.deployment_mode == DeploymentMode::ManagedSidecar
            && state
                .workers
                .values()
                .any(|w| w.deployment_mode == DeploymentMode::ManagedSidecar)
        {
            anyhow::bail!("managed_sidecar worker already exists");
        }
        let id = new_uuid_v7();
        let record = WorkerRecord {
            id: id.clone(),
            deployment_mode: input.deployment_mode,
            name,
            notes: input.notes,
            tags: input.tags,
            admin_state: input.admin_state,
            node_policy: input.node_policy,
            cost_config_json: input.cost_config_json,
            hardware_snapshot: None,
            runtime_snapshot: None,
            last_seen_at: None,
            created_at: now,
            updated_at: now,
        };
        state.workers.insert(id, record.clone());
        Ok(record)
    }

    async fn get_or_create_managed_sidecar(
        &self,
        input: CreateManagedSidecarWorker,
    ) -> anyhow::Result<WorkerRecord> {
        let name = normalize_non_empty(&input.name, "worker name")?;
        let mut state = self.worker_state.write().await;
        if let Some(existing) = state
            .workers
            .values()
            .find(|w| w.deployment_mode == DeploymentMode::ManagedSidecar)
            .cloned()
        {
            return Ok(existing);
        }
        let now = now_ms();
        let id = new_uuid_v7();
        let record = WorkerRecord {
            id: id.clone(),
            deployment_mode: DeploymentMode::ManagedSidecar,
            name,
            notes: input.notes,
            tags: input.tags,
            admin_state: input.admin_state,
            node_policy: input.node_policy,
            cost_config_json: None,
            hardware_snapshot: None,
            runtime_snapshot: None,
            last_seen_at: None,
            created_at: now,
            updated_at: now,
        };
        state.workers.insert(id, record.clone());
        Ok(record)
    }

    async fn get_worker(&self, worker_id: &str) -> anyhow::Result<Option<WorkerRecord>> {
        let state = self.worker_state.read().await;
        Ok(state.workers.get(worker_id).cloned())
    }

    async fn list_workers(&self, filter: WorkerListFilter) -> anyhow::Result<Vec<WorkerRecord>> {
        let state = self.worker_state.read().await;
        let mut rows: Vec<WorkerRecord> = state
            .workers
            .values()
            .filter(|worker| {
                filter
                    .deployment_mode
                    .is_none_or(|mode| worker.deployment_mode == mode)
                    && filter
                        .admin_states
                        .as_ref()
                        .is_none_or(|states| states.contains(&worker.admin_state))
            })
            .cloned()
            .collect();
        rows.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        Ok(rows)
    }

    async fn switch_remote_worker(
        &self,
        current_id: &str,
        target_id: &str,
    ) -> anyhow::Result<Option<(WorkerRecord, WorkerRecord)>> {
        use WorkerAdminState::{Active, Disabled, Draining};
        let mut state = self.worker_state.write().await;
        let now = now_ms();
        if current_id == target_id
            || !state.workers.get(current_id).is_some_and(|w| {
                w.deployment_mode == DeploymentMode::Remote
                    && matches!(w.admin_state, Active | Draining)
            })
            || !state.workers.get(target_id).is_some_and(|w| {
                w.deployment_mode == DeploymentMode::Remote
                    && matches!(w.admin_state, Active | Draining | Disabled)
            })
            || !state.credentials.values().any(|c| {
                c.worker_id == target_id
                    && c.status == WorkerCredentialStatus::Active
                    && c.expires_at.is_none_or(|expires| expires > now)
            })
        {
            return Ok(None);
        }
        let mut change = |id: &str, next| {
            let worker = state.workers.get_mut(id).expect("checked under write lock");
            worker.admin_state = next;
            worker.updated_at = now;
            worker.clone()
        };
        Ok(Some((
            change(current_id, Disabled),
            change(target_id, Active),
        )))
    }

    async fn update_worker(
        &self,
        worker_id: &str,
        mut input: UpdateWorker,
    ) -> anyhow::Result<Option<WorkerRecord>> {
        if let Some(name) = input.name.as_deref() {
            normalize_non_empty(name, "worker name")?;
        }
        if let Some(Some(cost)) = input.cost_config_json.as_ref() {
            validate_json_object(cost, "cost_config_json")?;
        }
        let mut state = self.worker_state.write().await;
        let Some(worker) = state.workers.get_mut(worker_id) else {
            return Ok(None);
        };
        input.apply_policy(&mut worker.node_policy);
        if let Some(name) = input.name {
            worker.name = normalize_non_empty(&name, "worker name")?;
        }
        if let Some(notes) = input.notes {
            worker.notes = notes;
        }
        if let Some(tags) = input.tags {
            worker.tags = tags;
        }
        if let Some(admin_state) = input.admin_state {
            worker.admin_state = admin_state;
        }
        if let Some(cost_config_json) = input.cost_config_json {
            worker.cost_config_json = cost_config_json;
        }
        worker.updated_at = now_ms();
        Ok(Some(worker.clone()))
    }

    async fn set_extension_policy(
        &self,
        worker_id: &str,
        namespace: &str,
        policy: serde_json::Value,
    ) -> anyhow::Result<Option<WorkerRecord>> {
        let namespace = normalize_non_empty(namespace, "worker extension namespace")?;
        let mut state = self.worker_state.write().await;
        let Some(worker) = state.workers.get_mut(worker_id) else {
            return Ok(None);
        };
        worker
            .node_policy
            .extension_policies
            .insert(namespace, policy);
        worker.updated_at = now_ms();
        Ok(Some(worker.clone()))
    }

    async fn update_worker_snapshots(
        &self,
        worker_id: &str,
        hardware_snapshot: Option<&HardwareSnapshot>,
        runtime_snapshot: Option<&RuntimeSnapshot>,
        last_seen_at: Option<i64>,
    ) -> anyhow::Result<bool> {
        let mut state = self.worker_state.write().await;
        let Some(worker) = state.workers.get_mut(worker_id) else {
            return Ok(false);
        };
        if let Some(hw) = hardware_snapshot {
            worker.hardware_snapshot = Some(hw.clone());
        }
        if let Some(rt) = runtime_snapshot {
            worker.runtime_snapshot = Some(rt.clone());
        }
        if let Some(ts) = last_seen_at {
            worker.last_seen_at = Some(ts);
        }
        worker.updated_at = now_ms();
        Ok(true)
    }

    async fn find_worker_delete_blockers(
        &self,
        worker_id: &str,
    ) -> anyhow::Result<Vec<ResourceBlocker>> {
        let models = self.models.read().await;
        let state = self.worker_state.read().await;
        let mut blockers = state.worker_blockers(worker_id);
        let mut seen: std::collections::HashSet<String> =
            blockers.iter().map(|b| b.id.clone()).collect();
        for route in models.iter() {
            for target in &route.targets {
                if let Some((wid, eid, mid)) = target.destination.as_worker()
                    && wid.as_str() == worker_id
                {
                    let route_id = route.model_id.to_string();
                    if seen.insert(route_id.clone()) {
                        blockers.push(ResourceBlocker {
                            kind: "route".to_owned(),
                            id: route_id.clone(),
                            label: route_id,
                            detail: Some(format!("worker_engine={eid}, model={mid}")),
                        });
                    }
                }
            }
        }
        Ok(blockers)
    }

    async fn delete_worker(
        &self,
        worker_id: &str,
        guard: &dyn WorkerDeleteGuard,
    ) -> anyhow::Result<bool> {
        let guard_blockers = guard.check_delete(worker_id).await?;
        let models = self.models.read().await;
        let mut state = self.worker_state.write().await;
        if !state.workers.contains_key(worker_id) {
            return Ok(false);
        }
        let mut blockers = state.worker_blockers(worker_id);
        let mut seen: std::collections::HashSet<String> =
            blockers.iter().map(|b| b.id.clone()).collect();
        for route in models.iter() {
            for target in &route.targets {
                if let Some((wid, eid, mid)) = target.destination.as_worker()
                    && wid.as_str() == worker_id
                {
                    let route_id = route.model_id.to_string();
                    if seen.insert(route_id.clone()) {
                        blockers.push(ResourceBlocker {
                            kind: "route".to_owned(),
                            id: route_id.clone(),
                            label: route_id,
                            detail: Some(format!("worker_engine={eid}, model={mid}")),
                        });
                    }
                }
            }
        }
        drop(models);
        blockers.extend(guard_blockers);
        if !blockers.is_empty() {
            return Err(ResourceInUseError::new("worker is still referenced", blockers).into());
        }
        state.workers.remove(worker_id);
        state.credentials.retain(|_, c| c.worker_id != worker_id);
        state
            .enrollment_tokens
            .retain(|_, t| t.worker_id != worker_id);
        state.models.retain(|(wid, _, _), _| wid != worker_id);
        state
            .transfer_grants
            .retain(|_, g| g.worker_id != worker_id);
        state.download_jobs.retain(|_, j| j.worker_id != worker_id);
        state
            .telemetry_buckets
            .retain(|(wid, _), _| wid != worker_id);
        Ok(true)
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
        let mut state = self.worker_state.write().await;
        anyhow::ensure!(
            state.workers.contains_key(worker_id),
            "worker not found: {worker_id}"
        );
        let raw_token = generate_enrollment_token();
        let token_hash = sha256_hex(raw_token.as_bytes());
        let record = WorkerEnrollmentTokenRecord {
            token_hash: token_hash.clone(),
            worker_id: worker_id.to_owned(),
            expires_at,
            consumed_at: None,
            revoked_at: None,
            created_at: now,
        };
        state.enrollment_tokens.insert(token_hash, record.clone());
        Ok(IssuedEnrollmentToken {
            token: stravia_worker_contract::RedactedSecret::new(raw_token),
            record,
        })
    }

    async fn enrollment_targets(&self) -> anyhow::Result<Vec<(String, String)>> {
        let state = self.worker_state.read().await;
        Ok(state
            .enrollment_tokens
            .values()
            .filter(|t| state.workers.contains_key(&t.worker_id))
            .map(|t| (t.worker_id.clone(), t.token_hash.clone()))
            .collect())
    }

    async fn list_enrollment_tokens(
        &self,
        worker_id: &str,
    ) -> anyhow::Result<Vec<WorkerEnrollmentTokenRecord>> {
        let state = self.worker_state.read().await;
        let mut rows: Vec<WorkerEnrollmentTokenRecord> = state
            .enrollment_tokens
            .values()
            .filter(|t| t.worker_id == worker_id)
            .cloned()
            .collect();
        rows.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then(a.token_hash.cmp(&b.token_hash))
        });
        Ok(rows)
    }

    async fn revoke_enrollment_token(&self, token_hash: &str, now: i64) -> anyhow::Result<bool> {
        let mut state = self.worker_state.write().await;
        let Some(token) = state.enrollment_tokens.get_mut(token_hash) else {
            return Ok(false);
        };
        if token.consumed_at.is_some() || token.revoked_at.is_some() {
            return Ok(false);
        }
        token.revoked_at = Some(now);
        Ok(true)
    }

    async fn revoke_all_enrollment_tokens(&self, worker_id: &str, now: i64) -> anyhow::Result<u64> {
        let mut state = self.worker_state.write().await;
        let mut count = 0u64;
        for token in state.enrollment_tokens.values_mut() {
            if token.worker_id == worker_id
                && token.consumed_at.is_none()
                && token.revoked_at.is_none()
            {
                token.revoked_at = Some(now);
                count += 1;
            }
        }
        Ok(count)
    }

    async fn consume_enrollment_token(
        &self,
        raw_token: &str,
        now: i64,
    ) -> anyhow::Result<Option<ConsumeEnrollmentResult>> {
        let token_hash = sha256_hex(raw_token.as_bytes());
        let mut state = self.worker_state.write().await;
        let Some(token) = state.enrollment_tokens.get(&token_hash) else {
            return Ok(None);
        };
        if token.consumed_at.is_some() || token.revoked_at.is_some() || token.expires_at <= now {
            return Ok(None);
        }
        let worker_id = token.worker_id.clone();
        let Some(current_worker) = state.workers.get(&worker_id) else {
            return Ok(None);
        };
        anyhow::ensure!(
            current_worker.admin_state != WorkerAdminState::Disabled,
            "worker is disabled"
        );

        let (key_id, raw_cred, secret_hash) = generate_worker_credential();
        let cred_record = WorkerCredentialRecord {
            key_id: key_id.clone(),
            worker_id: worker_id.clone(),
            secret_hash,
            status: WorkerCredentialStatus::Active,
            expires_at: None,
            created_at: now,
            last_used_at: None,
        };

        for existing in state.credentials.values_mut() {
            if existing.worker_id == worker_id && existing.status != WorkerCredentialStatus::Revoked
            {
                existing.status = WorkerCredentialStatus::Revoked;
            }
        }
        state.credentials.insert(key_id, cred_record.clone());

        let worker = state.workers.get_mut(&worker_id).expect("checked above");
        if matches!(
            worker.admin_state,
            WorkerAdminState::Pending | WorkerAdminState::Revoked
        ) {
            worker.admin_state = WorkerAdminState::Active;
        }
        worker.updated_at = now;
        let worker_snapshot = worker.clone();

        let token_mut = state
            .enrollment_tokens
            .get_mut(&token_hash)
            .expect("checked above");
        token_mut.consumed_at = Some(now);

        Ok(Some(ConsumeEnrollmentResult {
            worker: worker_snapshot,
            credential: IssuedWorkerCredential {
                credential: stravia_worker_contract::RedactedSecret::new(raw_cred),
                record: cred_record,
            },
        }))
    }

    async fn list_worker_credentials(
        &self,
        worker_id: &str,
    ) -> anyhow::Result<Vec<WorkerCredentialRecord>> {
        let state = self.worker_state.read().await;
        let mut rows: Vec<WorkerCredentialRecord> = state
            .credentials
            .values()
            .filter(|c| c.worker_id == worker_id)
            .cloned()
            .collect();
        rows.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then(a.key_id.cmp(&b.key_id))
        });
        Ok(rows)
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
        let mut state = self.worker_state.write().await;
        let Some(cred) = state.credentials.get(key_id).cloned() else {
            return Ok(None);
        };
        let valid_state = match cred.status {
            WorkerCredentialStatus::Active => true,
            WorkerCredentialStatus::Retiring => cred.expires_at.is_some_and(|exp| exp > now),
            WorkerCredentialStatus::Revoked => false,
        };
        if !valid_state || !verify_secret_hash(secret, &cred.secret_hash) {
            return Ok(None);
        }
        let Some(worker) = state.workers.get(&cred.worker_id).cloned() else {
            return Ok(None);
        };
        let cred = if touch_last_used {
            let entry = state.credentials.get_mut(key_id).expect("checked above");
            entry.last_used_at = Some(now);
            entry.clone()
        } else {
            cred
        };
        Ok(Some(VerifiedWorkerCredential {
            worker,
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
        let mut state = self.worker_state.write().await;
        let worker = state
            .workers
            .get(worker_id)
            .context("worker not found for credential rotation")?;
        anyhow::ensure!(
            worker.admin_state != WorkerAdminState::Revoked,
            "cannot rotate credentials for revoked worker"
        );

        for existing in state.credentials.values_mut() {
            if existing.worker_id == worker_id {
                match existing.status {
                    WorkerCredentialStatus::Retiring => {
                        existing.status = WorkerCredentialStatus::Revoked;
                    }
                    WorkerCredentialStatus::Active => {
                        existing.status = WorkerCredentialStatus::Retiring;
                        existing.expires_at = Some(retire_expires_at);
                    }
                    WorkerCredentialStatus::Revoked => {}
                }
            }
        }

        let (key_id, raw_cred, secret_hash) = generate_worker_credential();
        let record = WorkerCredentialRecord {
            key_id: key_id.clone(),
            worker_id: worker_id.to_owned(),
            secret_hash,
            status: WorkerCredentialStatus::Active,
            expires_at: None,
            created_at: now,
            last_used_at: None,
        };
        state.credentials.insert(key_id, record.clone());
        Ok(IssuedWorkerCredential {
            credential: stravia_worker_contract::RedactedSecret::new(raw_cred),
            record,
        })
    }

    async fn confirm_worker_credential_rotation(
        &self,
        worker_id: &str,
        active_key_id: &str,
    ) -> anyhow::Result<bool> {
        let mut state = self.worker_state.write().await;
        let active_matches = state.credentials.get(active_key_id).is_some_and(|c| {
            c.worker_id == worker_id && c.status == WorkerCredentialStatus::Active
        });
        if !active_matches {
            return Ok(false);
        }
        for existing in state.credentials.values_mut() {
            if existing.worker_id == worker_id
                && existing.status == WorkerCredentialStatus::Retiring
            {
                existing.status = WorkerCredentialStatus::Revoked;
            }
        }
        Ok(true)
    }

    async fn revoke_all_worker_credentials(&self, worker_id: &str) -> anyhow::Result<u64> {
        let mut state = self.worker_state.write().await;
        let mut count = 0u64;
        for existing in state.credentials.values_mut() {
            if existing.worker_id == worker_id && existing.status != WorkerCredentialStatus::Revoked
            {
                existing.status = WorkerCredentialStatus::Revoked;
                count += 1;
            }
        }
        Ok(count)
    }

    async fn sync_worker_models(
        &self,
        worker_id: &str,
        reported: &[ReportedWorkerModel],
        now: i64,
    ) -> anyhow::Result<Vec<WorkerModelRecord>> {
        let mut seen = HashSet::with_capacity(reported.len());
        for item in reported {
            let eid = normalize_non_empty(&item.engine_id, "engine_id")?;
            let mid = normalize_non_empty(&item.model_id, "model_id")?;
            anyhow::ensure!(
                seen.insert((eid, mid)),
                "duplicate reported worker model for ({}, {})",
                item.engine_id,
                item.model_id
            );
        }
        let mut state = self.worker_state.write().await;
        anyhow::ensure!(
            state.workers.contains_key(worker_id),
            "worker not found: {worker_id}"
        );

        let mut reported_keys = HashSet::with_capacity(reported.len());
        for item in reported {
            let engine_id = normalize_non_empty(&item.engine_id, "engine_id")?;
            let model_id = normalize_non_empty(&item.model_id, "model_id")?;
            let key = (worker_id.to_owned(), engine_id.clone(), model_id.clone());
            reported_keys.insert(key.clone());
            match state.models.get_mut(&key) {
                Some(existing) => {
                    existing.install_state = item.install_state;
                    existing.capabilities = item.capabilities.clone();
                    existing.source = item.source.clone();
                    existing.disk_bytes = item.disk_bytes;
                    existing.last_reported_at = item.last_reported_at;
                    existing.updated_at = now;
                }
                None => {
                    state.models.insert(
                        key,
                        WorkerModelRecord {
                            worker_id: worker_id.to_owned(),
                            engine_id,
                            model_id,
                            install_state: item.install_state,
                            capabilities: item.capabilities.clone(),
                            source: item.source.clone(),
                            disk_bytes: item.disk_bytes,
                            last_reported_at: item.last_reported_at,
                            selection_policy: WorkerModelSelectionPolicy::Auto,
                            display_name: None,
                            defaults_json: serde_json::json!({}),
                            cost_config_json: None,
                            updated_at: now,
                        },
                    );
                }
            }
        }

        for (key, model) in state.models.iter_mut() {
            if key.0 == worker_id && !reported_keys.contains(key) {
                model.install_state = ModelInstallState::Unavailable;
                model.updated_at = now;
            }
        }

        let rows = state
            .models
            .iter()
            .filter(|((wid, _, _), _)| wid == worker_id)
            .map(|(_, m)| m.clone())
            .collect();
        Ok(rows)
    }

    async fn list_worker_models(
        &self,
        worker_id: Option<&str>,
        engine_id: Option<&str>,
    ) -> anyhow::Result<Vec<WorkerModelRecord>> {
        let state = self.worker_state.read().await;
        Ok(state
            .models
            .values()
            .filter(|m| {
                worker_id.is_none_or(|wid| m.worker_id == wid)
                    && engine_id.is_none_or(|eid| m.engine_id == eid)
            })
            .cloned()
            .collect())
    }

    async fn get_worker_model(
        &self,
        worker_id: &str,
        engine_id: &str,
        model_id: &str,
    ) -> anyhow::Result<Option<WorkerModelRecord>> {
        let state = self.worker_state.read().await;
        Ok(state
            .models
            .get(&(
                worker_id.to_owned(),
                engine_id.to_owned(),
                model_id.to_owned(),
            ))
            .cloned())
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
        let mut state = self.worker_state.write().await;
        let Some(model) = state.models.get_mut(&(
            worker_id.to_owned(),
            engine_id.to_owned(),
            model_id.to_owned(),
        )) else {
            return Ok(None);
        };
        if let Some(policy) = patch.selection_policy {
            model.selection_policy = policy;
        }
        if let Some(display_name) = display_name_patch {
            model.display_name = display_name;
        }
        if let Some(defaults) = patch.defaults_json {
            model.defaults_json = defaults;
        }
        if let Some(cost) = patch.cost_config_json {
            model.cost_config_json = cost;
        }
        model.updated_at = now;
        Ok(Some(model.clone()))
    }

    async fn find_worker_model_delete_blockers(
        &self,
        worker_id: &str,
        engine_id: &str,
        model_id: &str,
    ) -> anyhow::Result<Vec<ResourceBlocker>> {
        let models = self.models.read().await;
        let state = self.worker_state.read().await;
        let mut blockers = state.model_blockers(worker_id, engine_id, model_id);
        let mut seen: std::collections::HashSet<String> =
            blockers.iter().map(|b| b.id.clone()).collect();
        for route in models.iter() {
            for target in &route.targets {
                if let Some((wid, eid, mid)) = target.destination.as_worker()
                    && wid.as_str() == worker_id
                    && eid.as_str() == engine_id
                    && mid.as_str() == model_id
                {
                    let route_id = route.model_id.to_string();
                    if seen.insert(route_id.clone()) {
                        blockers.push(ResourceBlocker {
                            kind: "route".to_owned(),
                            id: route_id.clone(),
                            label: route_id,
                            detail: Some(format!("worker={worker_id}, engine={engine_id}")),
                        });
                    }
                }
            }
        }
        Ok(blockers)
    }

    async fn issue_transfer_grant(
        &self,
        input: IssueTransferGrant,
        now: i64,
    ) -> anyhow::Result<IssuedTransferGrant> {
        let expires_at = validate_issue_transfer_grant(&input, now)?;
        let raw_token = generate_transfer_token();
        let token_hash = sha256_hex(raw_token.as_bytes());
        let record = match input {
            IssueTransferGrant::Download {
                worker_id,
                task_id,
                principal,
                source,
                ..
            } => WorkerTransferGrantRecord {
                token_hash: token_hash.clone(),
                direction: TransferDirection::Download,
                worker_id: normalize_non_empty(&worker_id, "worker_id")?,
                task_id: normalize_non_empty(&task_id, "task_id")?,
                principal: principal
                    .map(|p| normalize_non_empty(&p, "principal"))
                    .transpose()?,
                source: Some(source),
                max_bytes: None,
                allowed_mime_prefixes: None,
                status: TransferGrantStatus::Active,
                upload_receipt: None,
                result_artifact_id: None,
                expires_at,
                created_at: now,
                consumed_at: None,
            },
            IssueTransferGrant::Upload {
                worker_id,
                task_id,
                principal,
                max_bytes,
                allowed_mime_prefixes,
                ..
            } => WorkerTransferGrantRecord {
                token_hash: token_hash.clone(),
                direction: TransferDirection::Upload,
                worker_id: normalize_non_empty(&worker_id, "worker_id")?,
                task_id: normalize_non_empty(&task_id, "task_id")?,
                principal: Some(normalize_non_empty(&principal, "principal")?),
                source: None,
                max_bytes: Some(max_bytes),
                allowed_mime_prefixes: Some(allowed_mime_prefixes),
                status: TransferGrantStatus::Active,
                upload_receipt: None,
                result_artifact_id: None,
                expires_at,
                created_at: now,
                consumed_at: None,
            },
        };
        let mut state = self.worker_state.write().await;
        anyhow::ensure!(
            state.workers.contains_key(&record.worker_id),
            "worker not found: {}",
            record.worker_id
        );
        state.transfer_grants.insert(token_hash, record.clone());
        Ok(IssuedTransferGrant {
            token: stravia_worker_contract::RedactedSecret::new(raw_token),
            record,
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
        let state = self.worker_state.read().await;
        Ok(state.transfer_grants.get(token_hash).cloned())
    }

    async fn get_transfer_grant_by_upload_receipt(
        &self,
        upload_receipt: &str,
    ) -> anyhow::Result<Option<WorkerTransferGrantRecord>> {
        let state = self.worker_state.read().await;
        Ok(state
            .transfer_grants
            .values()
            .find(|g| g.upload_receipt.as_deref() == Some(upload_receipt))
            .cloned())
    }

    async fn mark_download_transfer_grant_consumed(
        &self,
        token_hash: &str,
        worker_id: &str,
        now: i64,
    ) -> anyhow::Result<Option<WorkerTransferGrantRecord>> {
        let mut state = self.worker_state.write().await;
        let Some(grant) = state.transfer_grants.get_mut(token_hash) else {
            return Ok(None);
        };
        if grant.worker_id != worker_id
            || grant.direction != TransferDirection::Download
            || grant.status != TransferGrantStatus::Active
            || grant.expires_at <= now
        {
            return Ok(None);
        }
        grant.status = TransferGrantStatus::Consumed;
        grant.consumed_at = Some(now);
        Ok(Some(grant.clone()))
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
        let mut state = self.worker_state.write().await;
        if state
            .transfer_grants
            .values()
            .any(|g| g.upload_receipt.as_deref() == Some(upload_receipt.as_str()))
        {
            anyhow::bail!("duplicate upload_receipt");
        }
        let Some(grant) = state.transfer_grants.get_mut(token_hash) else {
            return Ok(None);
        };
        if grant.worker_id != worker_id
            || grant.direction != TransferDirection::Upload
            || grant.status != TransferGrantStatus::Active
            || grant.expires_at <= now
        {
            return Ok(None);
        }
        grant.status = TransferGrantStatus::Consumed;
        grant.upload_receipt = Some(upload_receipt);
        grant.result_artifact_id = result_artifact_id.map(str::to_owned);
        grant.consumed_at = Some(now);
        Ok(Some(grant.clone()))
    }

    async fn revoke_transfer_grants_for_task(
        &self,
        worker_id: &str,
        task_id: &str,
    ) -> anyhow::Result<TransferGrantSweepResult> {
        let mut state = self.worker_state.write().await;
        let mut deleted_count = 0u64;
        let mut ephemeral_keys = Vec::new();
        for grant in state.transfer_grants.values_mut() {
            if grant.worker_id == worker_id
                && grant.task_id == task_id
                && grant.status == TransferGrantStatus::Active
            {
                grant.status = TransferGrantStatus::Revoked;
                deleted_count += 1;
                if let Some(DownloadTransferSource::EphemeralFile { ephemeral_key }) = &grant.source
                {
                    ephemeral_keys.push(ephemeral_key.clone());
                }
            }
        }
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
        let record = WorkerEngineSpecCacheRecord {
            engine_id: engine_id.clone(),
            engine_tag: engine_tag.clone(),
            specs_json: input.specs_json,
            licenses_json: input.licenses_json,
            etag,
            source_kind: input.source_kind,
            fetched_at: input.fetched_at,
        };
        let mut state = self.worker_state.write().await;
        state
            .engine_spec_caches
            .insert((engine_id, engine_tag), record.clone());
        Ok(record)
    }

    async fn get_engine_spec_cache(
        &self,
        engine_id: &str,
        engine_tag: &str,
    ) -> anyhow::Result<Option<WorkerEngineSpecCacheRecord>> {
        let state = self.worker_state.read().await;
        Ok(state
            .engine_spec_caches
            .get(&(engine_id.to_owned(), engine_tag.to_owned()))
            .cloned())
    }

    async fn get_latest_engine_spec_cache(
        &self,
        engine_id: &str,
    ) -> anyhow::Result<Option<WorkerEngineSpecCacheRecord>> {
        let state = self.worker_state.read().await;
        Ok(state
            .engine_spec_caches
            .values()
            .filter(|c| c.engine_id == engine_id)
            .max_by(|a, b| {
                a.fetched_at
                    .cmp(&b.fetched_at)
                    .then(a.engine_tag.cmp(&b.engine_tag))
            })
            .cloned())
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
        let record = WorkerModelLicenseAcceptanceRecord {
            model_source_key: model_source_key.clone(),
            license_id: license_id.clone(),
            accepted_by,
            accepted_at: now,
        };
        let mut state = self.worker_state.write().await;
        state
            .license_acceptances
            .insert((model_source_key, license_id), record.clone());
        Ok(record)
    }

    async fn get_model_license_acceptance(
        &self,
        model_source_key: &str,
        license_id: &str,
    ) -> anyhow::Result<Option<WorkerModelLicenseAcceptanceRecord>> {
        let state = self.worker_state.read().await;
        Ok(state
            .license_acceptances
            .get(&(model_source_key.to_owned(), license_id.to_owned()))
            .cloned())
    }

    async fn list_model_license_acceptances(
        &self,
        model_source_key: Option<&str>,
    ) -> anyhow::Result<Vec<WorkerModelLicenseAcceptanceRecord>> {
        let state = self.worker_state.read().await;
        Ok(state
            .license_acceptances
            .values()
            .filter(|row| model_source_key.is_none_or(|k| row.model_source_key == k))
            .cloned()
            .collect())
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
        let mut state = self.worker_state.write().await;
        anyhow::ensure!(
            state.workers.contains_key(&worker_id),
            "worker not found: {worker_id}"
        );
        state.ensure_download_slot(&worker_id, &engine_id, &worker_model_id)?;
        let id = new_uuid_v7();
        let record = WorkerModelDownloadJobRecord {
            id: id.clone(),
            worker_id,
            engine_id,
            worker_model_id,
            status: WorkerDownloadJobStatus::Queued,
            stage: Some(stravia_worker::WorkerDownloadJobStage::Preflight),
            request_spec_json: input.request_spec_json,
            total_bytes: input.total_bytes,
            downloaded_bytes: 0,
            selected_mirror,
            retry_count: 0,
            error_code: None,
            error_message: None,
            created_at: now,
            updated_at: now,
            finished_at: None,
        };
        state.download_jobs.insert(id, record.clone());
        Ok(record)
    }

    async fn get_download_job(
        &self,
        job_id: &str,
    ) -> anyhow::Result<Option<WorkerModelDownloadJobRecord>> {
        let state = self.worker_state.read().await;
        Ok(state.download_jobs.get(job_id).cloned())
    }

    async fn list_download_jobs(
        &self,
        worker_id: Option<&str>,
        statuses: Option<&[WorkerDownloadJobStatus]>,
    ) -> anyhow::Result<Vec<WorkerModelDownloadJobRecord>> {
        let state = self.worker_state.read().await;
        let mut rows: Vec<WorkerModelDownloadJobRecord> = state
            .download_jobs
            .values()
            .filter(|job| {
                worker_id.is_none_or(|wid| job.worker_id == wid)
                    && statuses.is_none_or(|set| set.contains(&job.status))
            })
            .cloned()
            .collect();
        rows.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        Ok(rows)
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
        let mut state = self.worker_state.write().await;
        let Some(job) = state.download_jobs.get_mut(job_id) else {
            return Ok(None);
        };
        if let Some(stage) = progress.stage {
            job.stage = Some(stage);
        }
        job.downloaded_bytes = progress.downloaded_bytes;
        if let Some(total) = progress.total_bytes {
            job.total_bytes = total;
        }
        if let Some(mirror) = mirror_patch {
            job.selected_mirror = mirror;
        }
        job.updated_at = now;
        Ok(Some(job.clone()))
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
        let mut state = self.worker_state.write().await;
        if transition
            .expected_statuses
            .contains(&WorkerDownloadJobStatus::Failed)
            && transition.next_status.is_active()
            && let Some(job) = state.download_jobs.get(job_id)
            && job.status == WorkerDownloadJobStatus::Failed
        {
            state.ensure_download_slot(&job.worker_id, &job.engine_id, &job.worker_model_id)?;
        }
        let Some(job) = state.download_jobs.get_mut(job_id) else {
            return Ok(None);
        };
        if transition.expected_statuses == [WorkerDownloadJobStatus::Failed]
            && job.status != WorkerDownloadJobStatus::Failed
        {
            return Ok(None);
        }
        anyhow::ensure!(
            transition.expected_statuses.contains(&job.status),
            "unexpected download job status {}; expected one of {:?}",
            job.status.as_str(),
            transition.expected_statuses
        );
        TransitionDownloadJob::validate_transition(job.status, transition.next_status)?;
        job.status = transition.next_status;
        if let Some(stage) = transition.stage {
            job.stage = stage;
        }
        if let Some(downloaded) = transition.downloaded_bytes {
            job.downloaded_bytes = downloaded;
        }
        if let Some(total) = transition.total_bytes {
            job.total_bytes = total;
        }
        if let Some(mirror) = mirror_patch {
            job.selected_mirror = mirror;
        }
        if transition.increment_retry_count {
            job.retry_count = job.retry_count.saturating_add(1);
        }
        if let Some(code) = error_code_patch {
            job.error_code = code;
        }
        if let Some(msg) = transition.error_message {
            job.error_message = msg;
        }
        job.finished_at = if transition.next_status.is_terminal() {
            Some(now)
        } else {
            None
        };
        job.updated_at = now;
        Ok(Some(job.clone()))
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
        let mut state = self.worker_state.write().await;
        let mut victims: Vec<(i64, String)> = state
            .enrollment_tokens
            .iter()
            .filter(|(_, t)| {
                t.expires_at <= now
                    || t.consumed_at.is_some_and(|c| c <= inactive_cutoff_ms)
                    || t.revoked_at.is_some_and(|r| r <= inactive_cutoff_ms)
            })
            .map(|(h, t)| (t.expires_at, h.clone()))
            .collect();
        victims.sort();
        victims.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        let count = victims.len() as u64;
        for (_, hash) in victims {
            state.enrollment_tokens.remove(&hash);
        }
        Ok(count)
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
        let mut state = self.worker_state.write().await;
        let mut victims: Vec<(i64, String)> = state
            .transfer_grants
            .iter()
            .filter(|(_, g)| {
                g.expires_at <= now
                    || (g.status != TransferGrantStatus::Active
                        && g.consumed_at.unwrap_or(g.created_at) <= inactive_cutoff_ms)
            })
            .map(|(h, g)| (g.expires_at, h.clone()))
            .collect();
        victims.sort();
        victims.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        let mut deleted_count = 0u64;
        let mut candidate_ephemeral_keys = Vec::new();
        for (_, hash) in victims {
            if let Some(removed) = state.transfer_grants.remove(&hash) {
                deleted_count += 1;
                if let Some(DownloadTransferSource::EphemeralFile { ephemeral_key }) =
                    removed.source
                {
                    candidate_ephemeral_keys.push(ephemeral_key);
                }
            }
        }
        let surviving_keys: HashSet<&str> = state
            .transfer_grants
            .values()
            .filter_map(|g| match &g.source {
                Some(DownloadTransferSource::EphemeralFile { ephemeral_key }) => {
                    Some(ephemeral_key.as_str())
                }
                _ => None,
            })
            .collect();
        let mut ephemeral_keys = Vec::new();
        let mut seen = HashSet::new();
        for key in candidate_ephemeral_keys {
            if !surviving_keys.contains(key.as_str()) && seen.insert(key.clone()) {
                ephemeral_keys.push(key);
            }
        }
        Ok(TransferGrantSweepResult {
            deleted_count,
            ephemeral_keys,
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
        let mut state = self.worker_state.write().await;
        let mut victims: Vec<(i64, String)> = state
            .credentials
            .iter()
            .filter(|(_, c)| match c.status {
                WorkerCredentialStatus::Active => false,
                WorkerCredentialStatus::Retiring => c.expires_at.is_some_and(|e| e <= now),
                WorkerCredentialStatus::Revoked => {
                    c.expires_at.is_none_or(|e| e <= now)
                        && c.last_used_at.unwrap_or(c.created_at) <= revoked_cutoff_ms
                }
            })
            .map(|(k, c)| (c.expires_at.unwrap_or(c.created_at), k.clone()))
            .collect();
        victims.sort();
        victims.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        let count = victims.len() as u64;
        for (_, key_id) in victims {
            state.credentials.remove(&key_id);
        }
        Ok(count)
    }

    async fn sweep_terminal_download_jobs(
        &self,
        finished_before_ms: i64,
        limit: u64,
    ) -> anyhow::Result<u64> {
        if limit == 0 {
            return Ok(0);
        }
        let mut state = self.worker_state.write().await;
        let mut victims: Vec<(i64, String)> = state
            .download_jobs
            .iter()
            .filter_map(|(id, job)| {
                if job.status.is_terminal() {
                    job.finished_at
                        .filter(|finished| *finished <= finished_before_ms)
                        .map(|finished| (finished, id.clone()))
                } else {
                    None
                }
            })
            .collect();
        victims.sort();
        victims.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        let count = victims.len() as u64;
        for (_, id) in victims {
            state.download_jobs.remove(&id);
        }
        Ok(count)
    }

    async fn upsert_worker_telemetry_bucket(
        &self,
        bucket: &WorkerTelemetryBucketRecord,
    ) -> anyhow::Result<()> {
        bucket.validate()?;
        let mut state = self.worker_state.write().await;
        anyhow::ensure!(
            state.workers.contains_key(&bucket.worker_id),
            "worker not found: {}",
            bucket.worker_id
        );
        let key = (bucket.worker_id.clone(), bucket.bucket_start_ms);
        state
            .telemetry_buckets
            .entry(key)
            .and_modify(|existing| existing.merge_from(bucket))
            .or_insert_with(|| bucket.clone());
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
        let state = self.worker_state.read().await;
        let rows = state
            .telemetry_buckets
            .range((worker_id.to_owned(), start_ms)..=(worker_id.to_owned(), end_ms))
            .map(|(_, record)| record.clone())
            .collect();
        Ok(rows)
    }

    async fn sweep_worker_telemetry_buckets(
        &self,
        before_ms: i64,
        limit: u64,
    ) -> anyhow::Result<u64> {
        if limit == 0 {
            return Ok(0);
        }
        let mut state = self.worker_state.write().await;
        let mut victims: Vec<(i64, String)> = state
            .telemetry_buckets
            .keys()
            .filter(|(_, ts)| *ts < before_ms)
            .map(|(wid, ts)| (*ts, wid.clone()))
            .collect();
        victims.sort();
        victims.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        let count = victims.len() as u64;
        for (ts, wid) in victims {
            state.telemetry_buckets.remove(&(wid, ts));
        }
        Ok(count)
    }
}

#[async_trait]
impl AudioTranscriptDerivativeStore for MemoryStorage {
    async fn find_derivative(
        &self,
        principal: &str,
        source_artifact_id: &str,
        stt_route_id: &str,
        params_hash: &str,
    ) -> anyhow::Result<Option<AudioTranscriptDerivativeRecord>> {
        let state = self.worker_state.read().await;
        Ok(state
            .audio_transcripts
            .get(&(
                source_artifact_id.to_owned(),
                stt_route_id.to_owned(),
                params_hash.to_owned(),
            ))
            .filter(|row| row.principal == principal)
            .cloned())
    }

    async fn find_latest_for_source(
        &self,
        principal: &str,
        source_artifact_id: &str,
    ) -> anyhow::Result<Option<AudioTranscriptDerivativeRecord>> {
        let state = self.worker_state.read().await;
        Ok(state
            .audio_transcripts
            .values()
            .filter(|row| {
                row.principal == principal && row.source_artifact_id == source_artifact_id
            })
            .max_by_key(|row| row.created_at)
            .cloned())
    }

    async fn insert_ignore(&self, input: UpsertAudioTranscriptDerivative) -> anyhow::Result<bool> {
        let source_artifact_id =
            normalize_non_empty(&input.source_artifact_id, "source_artifact_id")?;
        let stt_route_id = normalize_non_empty(&input.stt_route_id, "stt_route_id")?;
        let params_hash = normalize_non_empty(&input.params_hash, "params_hash")?;
        let principal = normalize_non_empty(&input.principal, "principal")?;
        let derivative_artifact_id =
            normalize_non_empty(&input.derivative_artifact_id, "derivative_artifact_id")?;
        let key = (
            source_artifact_id.clone(),
            stt_route_id.clone(),
            params_hash.clone(),
        );
        let mut state = self.worker_state.write().await;
        if state.audio_transcripts.contains_key(&key) {
            return Ok(false);
        }
        state.audio_transcripts.insert(
            key,
            AudioTranscriptDerivativeRecord {
                source_artifact_id,
                stt_route_id,
                params_hash,
                principal,
                derivative_artifact_id,
                audio_duration_ms: input.audio_duration_ms,
                created_at: input.created_at,
            },
        );
        Ok(true)
    }

    async fn delete_by_artifact(&self, artifact_id: &str) -> anyhow::Result<u64> {
        let mut state = self.worker_state.write().await;
        let before = state.audio_transcripts.len();
        state.audio_transcripts.retain(|_, row| {
            row.source_artifact_id != artifact_id && row.derivative_artifact_id != artifact_id
        });
        Ok((before - state.audio_transcripts.len()) as u64)
    }

    async fn purge_principal(&self, principal: &str) -> anyhow::Result<u64> {
        let mut state = self.worker_state.write().await;
        let before = state.audio_transcripts.len();
        state
            .audio_transcripts
            .retain(|_, row| row.principal != principal);
        Ok((before - state.audio_transcripts.len()) as u64)
    }
}
