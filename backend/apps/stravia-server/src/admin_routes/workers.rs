use std::collections::HashMap;
use std::convert::Infallible;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures::stream;
use serde::Deserialize;
use stravia_core::Gateway;
use stravia_core::admin::workers::{
    CreateWorkerRequest, DrainWorkerRequest, IssueEnrollmentTokenRequest, PutHubCredentialRequest,
    UpdateWorkerRequest, WorkerAdminError,
};
use stravia_core::worker::{WorkerDownloadSettings, WorkerEvent};
use stravia_worker_contract::ModelDownloadStage;
use tokio::sync::broadcast;

use super::status::{err, resource_in_use_response};

const TELEMETRY_THROTTLE_INTERVAL: Duration = Duration::from_secs(2);
const MODEL_DOWNLOAD_THROTTLE_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Debug, Deserialize)]
pub(super) struct WorkerTasksQuery {
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub(super) struct WorkerEventsQuery {
    #[serde(default)]
    worker_id: Option<String>,
}

fn worker_err(error: anyhow::Error) -> Response {
    if let Some(in_use) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<stravia_core::ResourceInUseError>())
    {
        return resource_in_use_response(in_use);
    }
    if let Some(admin_err) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<WorkerAdminError>())
    {
        return match admin_err {
            WorkerAdminError::NotFound { code, message } => (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({
                    "code": code,
                    "error": message,
                })),
            )
                .into_response(),
            WorkerAdminError::QuotaExceeded {
                message,
                current_online_worker,
                max_online_workers,
            } => (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "code": admin_err.code(),
                    "error": message,
                    "params": {
                        "current_online_worker": current_online_worker,
                        "max_online_workers": max_online_workers,
                    },
                })),
            )
                .into_response(),
            WorkerAdminError::Conflict { code, message } => (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "code": code,
                    "error": message,
                })),
            )
                .into_response(),
            WorkerAdminError::InvalidInput(message) => (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "code": admin_err.code(),
                    "error": message,
                })),
            )
                .into_response(),
        };
    }
    err(error)
}

// ── Worker Node Governance ──

pub(super) async fn list_workers_handler(State(gw): State<Gateway>) -> Response {
    match gw.admin().list_workers().await {
        Ok(workers) => Json(serde_json::json!({ "data": workers })).into_response(),
        Err(e) => worker_err(e),
    }
}

pub(super) async fn create_worker_handler(
    State(gw): State<Gateway>,
    Json(req): Json<CreateWorkerRequest>,
) -> Response {
    match gw.admin().create_worker(req).await {
        Ok(created) => (
            StatusCode::CREATED,
            Json(serde_json::json!({ "data": created })),
        )
            .into_response(),
        Err(e) => worker_err(e),
    }
}

pub(super) async fn get_worker_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> Response {
    match gw.admin().get_worker(&id).await {
        Ok(worker) => Json(serde_json::json!({ "data": worker })).into_response(),
        Err(e) => worker_err(e),
    }
}

pub(super) async fn update_worker_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(req): Json<UpdateWorkerRequest>,
) -> Response {
    match gw.admin().update_worker(&id, req).await {
        Ok(worker) => Json(serde_json::json!({ "data": worker })).into_response(),
        Err(e) => worker_err(e),
    }
}

pub(super) async fn delete_worker_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> Response {
    match gw.admin().delete_worker(&id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => worker_err(e),
    }
}

// ── Admin State Transitions ──

pub(super) async fn drain_worker_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    body: Option<Json<DrainWorkerRequest>>,
) -> Response {
    let reason = body.and_then(|Json(req)| req.reason);
    match gw.admin().drain_worker(&id, reason).await {
        Ok(worker) => Json(serde_json::json!({ "data": worker })).into_response(),
        Err(e) => worker_err(e),
    }
}

pub(super) async fn activate_worker_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> Response {
    match gw.admin().activate_worker(&id).await {
        Ok(worker) => Json(serde_json::json!({ "data": worker })).into_response(),
        Err(e) => worker_err(e),
    }
}

pub(super) async fn disable_worker_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> Response {
    match gw.admin().disable_worker(&id).await {
        Ok(worker) => Json(serde_json::json!({ "data": worker })).into_response(),
        Err(e) => worker_err(e),
    }
}

pub(super) async fn revoke_worker_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> Response {
    match gw.admin().revoke_worker(&id).await {
        Ok(worker) => Json(serde_json::json!({ "data": worker })).into_response(),
        Err(e) => worker_err(e),
    }
}

// ── Enrollment Tokens & Credential Rotation ──

pub(super) async fn list_enrollment_tokens_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> Response {
    match gw.admin().list_enrollment_tokens(&id).await {
        Ok(tokens) => Json(serde_json::json!({ "data": tokens })).into_response(),
        Err(e) => worker_err(e),
    }
}

pub(super) async fn issue_enrollment_token_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    body: Option<Json<IssueEnrollmentTokenRequest>>,
) -> Response {
    let req = body.map(|Json(req)| req).unwrap_or_default();
    match gw.admin().issue_enrollment_token(&id, req).await {
        Ok(issued) => (
            StatusCode::CREATED,
            Json(serde_json::json!({ "data": issued })),
        )
            .into_response(),
        Err(e) => worker_err(e),
    }
}

pub(super) async fn revoke_enrollment_token_handler(
    State(gw): State<Gateway>,
    Path((id, token_id)): Path<(String, String)>,
) -> Response {
    match gw.admin().revoke_enrollment_token(&id, &token_id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => worker_err(e),
    }
}

pub(super) async fn rotate_worker_credentials_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> Response {
    match gw.admin().rotate_worker_credentials(&id).await {
        Ok(rotated) => Json(serde_json::json!({ "data": rotated })).into_response(),
        Err(e) => worker_err(e),
    }
}

// ── Instance Download Settings & Hub Credentials ──

pub(super) async fn get_worker_download_settings_handler(State(gw): State<Gateway>) -> Response {
    match gw.admin().get_worker_download_settings().await {
        Ok(settings) => Json(serde_json::json!({ "data": settings })).into_response(),
        Err(e) => worker_err(e),
    }
}

pub(super) async fn update_worker_download_settings_handler(
    State(gw): State<Gateway>,
    Json(input): Json<WorkerDownloadSettings>,
) -> Response {
    match gw.admin().update_worker_download_settings(input).await {
        Ok(settings) => Json(serde_json::json!({ "data": settings })).into_response(),
        Err(e) => worker_err(e),
    }
}

pub(super) async fn get_worker_hub_credentials_handler(State(gw): State<Gateway>) -> Response {
    match gw.admin().get_worker_hub_credentials().await {
        Ok(summary) => Json(serde_json::json!({ "data": summary })).into_response(),
        Err(e) => worker_err(e),
    }
}

pub(super) async fn put_worker_hub_credential_handler(
    State(gw): State<Gateway>,
    Json(req): Json<PutHubCredentialRequest>,
) -> Response {
    match gw.admin().put_worker_hub_credential(req).await {
        Ok(summary) => Json(serde_json::json!({ "data": summary })).into_response(),
        Err(e) => worker_err(e),
    }
}

pub(super) async fn delete_worker_hub_credential_handler(
    State(gw): State<Gateway>,
    Path(hub): Path<String>,
) -> Response {
    match gw.admin().delete_worker_hub_credential(&hub).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => worker_err(e),
    }
}

// ── Read-Only Model Inventory & Paginated Tasks ──

pub(super) async fn list_worker_models_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> Response {
    match gw.admin().list_worker_models(&id).await {
        Ok(models) => Json(serde_json::json!({ "data": models })).into_response(),
        Err(e) => worker_err(e),
    }
}

pub(super) async fn list_worker_tasks_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Query(query): Query<WorkerTasksQuery>,
) -> Response {
    match gw
        .admin()
        .list_worker_tasks(&id, query.cursor.as_deref(), query.limit)
        .await
    {
        Ok(page) => Json(serde_json::json!({ "data": page })).into_response(),
        Err(e) => worker_err(e),
    }
}

// ── Single Admin SSE Stream (`GET /api/v1/workers/events`) ──

#[derive(Debug, Clone)]
struct DownloadThrottleEntry {
    at: Instant,
    downloaded_bytes: u64,
    total_bytes: u64,
    stage: ModelDownloadStage,
}

#[derive(Debug)]
struct WorkerEventThrottleState {
    telemetry_interval: Duration,
    download_interval: Duration,
    last_telemetry_emitted: HashMap<String, Instant>,
    last_download_emitted: HashMap<(String, String), DownloadThrottleEntry>,
}

impl Default for WorkerEventThrottleState {
    fn default() -> Self {
        Self::new(
            TELEMETRY_THROTTLE_INTERVAL,
            MODEL_DOWNLOAD_THROTTLE_INTERVAL,
        )
    }
}

impl WorkerEventThrottleState {
    fn new(telemetry_interval: Duration, download_interval: Duration) -> Self {
        Self {
            telemetry_interval,
            download_interval,
            last_telemetry_emitted: HashMap::new(),
            last_download_emitted: HashMap::new(),
        }
    }

    fn should_emit(&mut self, event: &WorkerEvent, now: Instant) -> bool {
        match event {
            WorkerEvent::WorkerState { .. }
            | WorkerEvent::ComponentJob { .. }
            | WorkerEvent::WorkerModelsChanged { .. }
            | WorkerEvent::WorkerTasksChanged { .. } => true,
            WorkerEvent::WorkerTelemetry { worker_id, .. } => {
                if let Some(last) = self.last_telemetry_emitted.get(worker_id)
                    && now.duration_since(*last) < self.telemetry_interval
                {
                    return false;
                }
                self.last_telemetry_emitted.insert(worker_id.clone(), now);
                true
            }
            WorkerEvent::ModelDownload {
                worker_id,
                job_id,
                progress,
                finished,
                ..
            } => {
                let key = (worker_id.clone(), job_id.as_str().to_owned());
                if finished.is_some() {
                    // Always emit terminal states immediately and clear per-job throttle state.
                    self.last_download_emitted.remove(&key);
                    return true;
                }
                let Some(prog) = progress else {
                    return true;
                };
                if let Some(prev) = self.last_download_emitted.get(&key) {
                    let stage_changed = prog.stage != prev.stage;
                    let interval_elapsed = now.duration_since(prev.at) >= self.download_interval;
                    let percent_delta_met = prog.total_bytes > 0
                        && (prog
                            .downloaded_bytes
                            .saturating_sub(prev.downloaded_bytes)
                            .saturating_mul(100)
                            >= prog.total_bytes
                            || (prog.downloaded_bytes >= prog.total_bytes
                                && prev.downloaded_bytes < prev.total_bytes));
                    if !stage_changed && !interval_elapsed && !percent_delta_met {
                        return false;
                    }
                }
                self.last_download_emitted.insert(
                    key,
                    DownloadThrottleEntry {
                        at: now,
                        downloaded_bytes: prog.downloaded_bytes,
                        total_bytes: prog.total_bytes,
                        stage: prog.stage,
                    },
                );
                true
            }
        }
    }
}

fn event_worker_id(event: &WorkerEvent) -> &str {
    match event {
        WorkerEvent::WorkerState { worker_id, .. }
        | WorkerEvent::WorkerTelemetry { worker_id, .. }
        | WorkerEvent::ComponentJob { worker_id, .. }
        | WorkerEvent::ModelDownload { worker_id, .. }
        | WorkerEvent::WorkerModelsChanged { worker_id, .. }
        | WorkerEvent::WorkerTasksChanged { worker_id, .. } => worker_id,
    }
}

fn encode_worker_sse_event(event: WorkerEvent) -> Event {
    match event {
        WorkerEvent::WorkerState {
            worker_id,
            connection_state,
            admin_state,
            runtime_id,
            timestamp_ms,
        } => Event::default().event("worker_state").data(
            serde_json::json!({
                "worker_id": worker_id,
                "connection_state": connection_state,
                "admin_state": admin_state,
                "runtime_id": runtime_id,
                "timestamp_ms": timestamp_ms,
            })
            .to_string(),
        ),
        WorkerEvent::WorkerTelemetry {
            worker_id,
            telemetry,
            capability_slots,
            timestamp_ms,
        } => Event::default().event("worker_telemetry").data(
            serde_json::json!({
                "worker_id": worker_id,
                "telemetry": telemetry,
                "capability_slots": capability_slots,
                "timestamp_ms": timestamp_ms,
            })
            .to_string(),
        ),
        WorkerEvent::ComponentJob {
            worker_id,
            job_id,
            component_id,
            progress,
            finished,
            timestamp_ms,
        } => Event::default().event("component_job").data(
            serde_json::json!({
                "worker_id": worker_id,
                "job_id": job_id,
                "component_id": component_id,
                "progress": progress,
                "finished": finished,
                "timestamp_ms": timestamp_ms,
            })
            .to_string(),
        ),
        WorkerEvent::ModelDownload {
            worker_id,
            job_id,
            progress,
            finished,
            timestamp_ms,
        } => Event::default().event("model_download").data(
            serde_json::json!({
                "worker_id": worker_id,
                "job_id": job_id,
                "progress": progress,
                "finished": finished,
                "timestamp_ms": timestamp_ms,
            })
            .to_string(),
        ),
        WorkerEvent::WorkerModelsChanged {
            worker_id,
            models,
            timestamp_ms,
        } => Event::default().event("worker_models_changed").data(
            serde_json::json!({
                "worker_id": worker_id,
                "models": models,
                "timestamp_ms": timestamp_ms,
            })
            .to_string(),
        ),
        WorkerEvent::WorkerTasksChanged {
            worker_id,
            active_task_ids,
            timestamp_ms,
        } => Event::default().event("worker_tasks_changed").data(
            serde_json::json!({
                "worker_id": worker_id,
                "active_task_ids": active_task_ids,
                "timestamp_ms": timestamp_ms,
            })
            .to_string(),
        ),
    }
}

pub(super) async fn worker_events_handler(
    State(gw): State<Gateway>,
    Query(query): Query<WorkerEventsQuery>,
) -> Response {
    let filter_worker_id = query
        .worker_id
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let rx = gw.worker_connection_registry().subscribe_events();
    let throttle = WorkerEventThrottleState::default();

    let sse_stream = stream::unfold(
        (rx, filter_worker_id, throttle),
        |(mut rx, filter_worker_id, mut throttle)| async move {
            loop {
                match rx.recv().await {
                    Ok(event) => {
                        if let Some(target_id) = &filter_worker_id
                            && event_worker_id(&event) != target_id.as_str()
                        {
                            continue;
                        }
                        if !throttle.should_emit(&event, Instant::now()) {
                            continue;
                        }
                        let sse_event = encode_worker_sse_event(event);
                        return Some((
                            Ok::<Event, Infallible>(sse_event),
                            (rx, filter_worker_id, throttle),
                        ));
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(
                            skipped,
                            "worker events SSE subscriber lagged; continuing stream"
                        );
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        return None;
                    }
                }
            }
        },
    );

    Sse::new(sse_stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use async_trait::async_trait;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use futures::StreamExt;
    use stravia_core::Gateway;
    use stravia_core::admin::identity::AdminAuth;
    use stravia_core::config::GatewayConfig;
    use stravia_core::db::identity::RouteId;
    use stravia_core::db::models::{CreateTarget, PutRoute, RoutePurpose, TargetConfigMode};
    use stravia_core::error::ResourceBlocker;
    use stravia_core::worker::{
        ControlFrame, CreateWorkerModelDownloadJob, WorkerControlStream, WorkerDeleteGuard,
        WorkerEvent, WorkerRuntimeConnectionState,
    };
    use stravia_worker_contract::{
        AcceleratorBackend, CapabilitySlot, ComponentId, DeviceId, GpuDeviceSnapshot,
        HardwareSnapshot, Hello, InstalledComponentSnapshot, JobId, ModelCapabilityMetadata,
        ModelDownloadFinished, ModelDownloadOutcome, ModelDownloadProgress, ModelDownloadStage,
        ModelInstallState, ModelLicenseClass, ModelSourceKind, ModelSourceMetadata, NodeSnapshot,
        PlatformToWorkerMessage, ProtocolVersion, RuntimeId, RuntimeSnapshot, StorageSnapshot,
        WorkerAdminState, WorkerCapability, WorkerEngineId, WorkerModelId, WorkerModelSnapshot,
        WorkerToPlatformMessage,
    };
    use tower::ServiceExt;

    use super::*;
    use crate::AdminMode;
    use crate::admin_routes::{AdminHttpState, create_router};

    struct MockDeleteGuard {
        blockers: Vec<ResourceBlocker>,
    }

    #[async_trait]
    impl WorkerDeleteGuard for MockDeleteGuard {
        async fn check_delete(&self, _worker_id: &str) -> anyhow::Result<Vec<ResourceBlocker>> {
            Ok(self.blockers.clone())
        }
    }

    async fn http_fixture(
        dir: &std::path::Path,
        guard: Option<Arc<dyn WorkerDeleteGuard>>,
    ) -> anyhow::Result<(Gateway, axum::Router, String)> {
        stravia_core::test_support::enable_shared_test_cache();
        let mut builder = Gateway::builder(GatewayConfig {
            data_dir: dir.to_path_buf(),
            ..Default::default()
        });
        if let Some(g) = guard {
            builder = builder.worker_delete_guard(g);
        }
        let gateway = builder.build().await?;
        let auth = AdminAuth::new(gateway.storage.clone());
        auth.ensure_native_admin().await?;
        let tokens = auth.login_native().await?;
        let app = create_router(
            gateway.clone(),
            AdminHttpState::single_admin(auth, AdminMode::Desktop),
            Arc::new(crate::CeCapabilityProvider),
            None,
            None,
        );
        Ok((gateway, app, tokens.access_token))
    }

    async fn send_json(
        app: &axum::Router,
        token: &str,
        method: &str,
        uri: &str,
        payload: Option<serde_json::Value>,
    ) -> anyhow::Result<(StatusCode, serde_json::Value)> {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {token}"));
        let body = if let Some(val) = payload {
            req = req.header("content-type", "application/json");
            Body::from(serde_json::to_vec(&val)?)
        } else {
            Body::empty()
        };
        let resp = app.clone().oneshot(req.body(body)?).await?;
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), usize::MAX).await?;
        let json = if bytes.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(&bytes)?
        };
        Ok((status, json))
    }

    async fn enroll_and_connect(
        gw: &Gateway,
        raw_enrollment_token: &str,
        runtime_id: &str,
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
        let registry = gw.worker_connection_registry().clone();
        let handle =
            tokio::spawn(async move { registry.serve_connection(auth, server_stream).await });

        let hello = WorkerToPlatformMessage::Hello(Box::new(Hello {
            runtime_id: RuntimeId::new(runtime_id),
            protocol_version: ProtocolVersion::new(1, 0),
            worker_software_version: "0.2.0-test".to_owned(),
            supported_features: vec![],
            snapshot: NodeSnapshot {
                hardware: HardwareSnapshot {
                    os: "linux".to_owned(),
                    arch: "x86_64".to_owned(),
                    hostname: Some("node-http".to_owned()),
                    cpu_model: "Ryzen".to_owned(),
                    cpu_cores: 8,
                    total_memory_bytes: 32 * 1024 * 1024 * 1024,
                    available_memory_bytes: 24 * 1024 * 1024 * 1024,
                    gpu_devices: vec![GpuDeviceSnapshot {
                        device_id: DeviceId::new("gpu-0"),
                        vendor: "NVIDIA".to_owned(),
                        name: "RTX 4080".to_owned(),
                        backend: AcceleratorBackend::Cuda,
                        total_vram_bytes: 16 * 1024 * 1024 * 1024,
                        free_vram_bytes: 12 * 1024 * 1024 * 1024,
                        driver_version: Some("550.1".to_owned()),
                        unified_memory: false,
                    }],
                    storage: StorageSnapshot {
                        runtime_root_total_bytes: 500_000_000_000,
                        runtime_root_available_bytes: 400_000_000_000,
                        state_dir_available_bytes: None,
                    },
                },
                runtime: RuntimeSnapshot {
                    worker_software_version: "0.2.0-test".to_owned(),
                    protocol_version: ProtocolVersion::new(1, 0),
                    supported_features: vec![],
                    installed_components: vec![InstalledComponentSnapshot {
                        component_id: ComponentId::new("engine-audio"),
                        version: "1.0.0".to_owned(),
                        variant: Some("cuda".to_owned()),
                        active: true,
                        disk_bytes: Some(40_000_000),
                    }],
                    installed_engines: vec![],
                },
                models: vec![WorkerModelSnapshot {
                    engine_id: WorkerEngineId::new("audio.cpp"),
                    model_id: WorkerModelId::new("kokoro-82m"),
                    install_state: ModelInstallState::Ready,
                    capabilities: ModelCapabilityMetadata::default(),
                    disk_bytes: 320_000_000,
                    shared_blob_bytes: Some(32_000_000),
                    source: Some(ModelSourceMetadata {
                        source_kind: ModelSourceKind::HuggingFace,
                        source_repo: Some("hexgrad/Kokoro-82M".to_owned()),
                        source_revision: Some("main".to_owned()),
                        license_id: Some("Apache-2.0".to_owned()),
                        license_class: Some(ModelLicenseClass::CommercialAllowed),
                        gated: false,
                        manifest_digest: None,
                    }),
                }],
                capability_slots: vec![CapabilitySlot {
                    capability: WorkerCapability::Tts,
                    engine_id: Some(WorkerEngineId::new("audio.cpp")),
                    total_slots: 2,
                    used_slots: 0,
                    available_slots: 2,
                    loaded_models: vec![WorkerModelId::new("kokoro-82m")],
                }],
                available_capabilities: vec![WorkerCapability::Tts],
            },
            active_task_ids: vec![],
            completed_unacked_task_ids: vec![],
            active_ext_sessions: vec![],
            active_download_jobs: vec![],
        }));

        client_stream
            .sink
            .send(ControlFrame::Text(serde_json::to_string(&hello)?))
            .await?;
        let ack = tokio::time::timeout(Duration::from_secs(3), client_stream.source.recv())
            .await??
            .expect("expected HelloAck");
        let ControlFrame::Text(ack_txt) = ack else {
            panic!("expected HelloAck text frame");
        };
        let msg: PlatformToWorkerMessage = serde_json::from_str(&ack_txt)?;
        assert!(matches!(msg, PlatformToWorkerMessage::HelloAck(_)));

        Ok((client_stream, handle))
    }

    #[tokio::test]
    async fn http_full_worker_lifecycle_and_ce_quota_conflict() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (gw, app, token) = http_fixture(dir.path(), None).await?;

        // 1. Pre-register worker 1
        let (status, created1) = send_json(
            &app,
            &token,
            "POST",
            "/api/v1/workers",
            Some(serde_json::json!({
                "name": "worker-alpha",
                "notes": "primary gpu",
                "tags": ["gpu", "tts"]
            })),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED);
        let worker1_id = created1["data"]["worker"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let raw_token = created1["data"]["enrollment_token"]["token"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(raw_token.starts_with("swe_"));
        assert_eq!(created1["data"]["worker"]["admin_state"], "pending");

        // Enrollment token listing MUST NEVER leak plaintext token
        let (status, tokens_resp) = send_json(
            &app,
            &token,
            "GET",
            &format!("/api/v1/workers/{worker1_id}/enrollment-tokens"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert!(!tokens_resp.to_string().contains(&raw_token));
        assert_eq!(tokens_resp["data"].as_array().unwrap().len(), 1);
        assert_eq!(tokens_resp["data"][0]["status"], "active");

        // 2. Enroll & connect WS
        let (_stream1, _h1) = enroll_and_connect(&gw, &raw_token, "rt-alpha").await?;

        // 3. GET /api/v1/workers merged view & GET /api/v1/workers/{id} detail
        let (status, list_resp) = send_json(&app, &token, "GET", "/api/v1/workers", None).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list_resp["data"].as_array().unwrap().len(), 1);
        assert_eq!(list_resp["data"][0]["connection_state"], "online");
        assert_eq!(list_resp["data"][0]["installed_model_count"], 1);
        assert_eq!(
            list_resp["data"][0]["gpu_summary"]["primary_name"],
            "RTX 4080"
        );

        let (status, detail_resp) = send_json(
            &app,
            &token,
            "GET",
            &format!("/api/v1/workers/{worker1_id}"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(detail_resp["data"]["connection_state"], "online");
        assert!(
            detail_resp["data"]["credentials"][0]
                .get("secret_hash")
                .is_none()
        );

        // 4. CE quota conflict on activate of worker 2
        let (status, created2) = send_json(
            &app,
            &token,
            "POST",
            "/api/v1/workers",
            Some(serde_json::json!({ "name": "worker-beta" })),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(
            created2["data"]["quota_warning"]["active_online_worker"]["id"],
            worker1_id
        );
        let worker2_id = created2["data"]["worker"]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        let (status, conflict_resp) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{worker2_id}/activate"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(conflict_resp["code"], "worker_quota_exceeded");
        assert_eq!(
            conflict_resp["params"]["current_online_worker"]["id"],
            worker1_id
        );
        assert_eq!(conflict_resp["params"]["max_online_workers"], 1);

        // 5. Rotate credentials -> Drain -> Activate -> Disable -> Revoke
        let (status, rot_resp) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{worker1_id}/credentials/rotate"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(rot_resp["data"]["credential"]["status"], "active");
        assert!(rot_resp["data"]["credential"].get("secret_hash").is_none());

        let (status, drain_resp) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{worker1_id}/drain"),
            Some(serde_json::json!({ "reason": "upgrade" })),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(drain_resp["data"]["admin_state"], "draining");

        let (status, act_resp) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{worker1_id}/activate"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(act_resp["data"]["admin_state"], "active");

        let (status, dis_resp) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{worker1_id}/disable"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(dis_resp["data"]["admin_state"], "disabled");
        assert_eq!(dis_resp["data"]["connection_state"], "offline");

        let (status, rev_resp) = send_json(
            &app,
            &token,
            "POST",
            &format!("/api/v1/workers/{worker1_id}/revoke"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(rev_resp["data"]["admin_state"], "revoked");
        assert!(
            rev_resp["data"]["credentials"]
                .as_array()
                .unwrap()
                .iter()
                .all(|c| c["status"] == "revoked")
        );

        Ok(())
    }

    #[tokio::test]
    async fn http_delete_worker_returns_409_merged_blockers_then_204() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let guard = Arc::new(MockDeleteGuard {
            blockers: vec![ResourceBlocker {
                kind: "extension_profile".to_owned(),
                id: "prof-99".to_owned(),
                label: "named-profile".to_owned(),
                detail: Some("Pinned to worker".to_owned()),
            }],
        });
        let (gw, app, token) = http_fixture(dir.path(), Some(guard)).await?;

        let (status, created) = send_json(
            &app,
            &token,
            "POST",
            "/api/v1/workers",
            Some(serde_json::json!({ "name": "guarded-worker" })),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED);
        let worker_id = created["data"]["worker"]["id"].as_str().unwrap().to_owned();

        let (_, other_created) = send_json(
            &app,
            &token,
            "POST",
            "/api/v1/workers",
            Some(serde_json::json!({ "name": "backup-worker" })),
        )
        .await?;
        let other_worker_id = other_created["data"]["worker"]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        // Bind a DISABLED worker target to this worker (alongside an enabled target on backup-worker)
        gw.storage
            .routes()
            .put(PutRoute {
                id: None,
                model_id: RouteId::from("tts-route"),
                display_name: None,
                purpose: Some(RoutePurpose::AudioSpeech),
                default_thinking_level: None,
                billing: None,
                selection_strategy: "traffic_equalization".to_owned(),
                is_enabled: true,
                targets: Some(vec![
                    CreateTarget {
                        provider_id: String::new(),
                        worker_id: Some(other_worker_id),
                        worker_engine_id: Some("audio.cpp".to_owned()),
                        model: "kokoro-82m".to_owned(),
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
                        worker_id: Some(worker_id.clone()),
                        worker_engine_id: Some("audio.cpp".to_owned()),
                        model: "kokoro-82m".to_owned(),
                        enabled: false,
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

        let (status, conflict) = send_json(
            &app,
            &token,
            "DELETE",
            &format!("/api/v1/workers/{worker_id}"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(conflict["code"], "resource_in_use");
        let blockers = conflict["params"]["blockers"].as_array().unwrap();
        assert_eq!(blockers.len(), 2);
        assert!(blockers.iter().any(|b| b["kind"] == "route"));
        assert!(
            blockers
                .iter()
                .any(|b| b["kind"] == "extension_profile" && b["id"] == "prof-99")
        );

        // Now test deletion on a clean gateway without blockers -> 204
        let dir2 = tempfile::tempdir()?;
        let (_gw2, app2, token2) = http_fixture(dir2.path(), None).await?;
        let (_, created2) = send_json(
            &app2,
            &token2,
            "POST",
            "/api/v1/workers",
            Some(serde_json::json!({ "name": "clean-worker" })),
        )
        .await?;
        let wid2 = created2["data"]["worker"]["id"].as_str().unwrap();
        let (status, _) = send_json(
            &app2,
            &token2,
            "DELETE",
            &format!("/api/v1/workers/{wid2}"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::NO_CONTENT);

        Ok(())
    }

    #[tokio::test]
    async fn http_hub_credentials_models_and_tasks_pagination() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (gw, app, token) = http_fixture(dir.path(), None).await?;

        // Hub credentials write-only redaction
        let (status, put_resp) = send_json(
            &app,
            &token,
            "PUT",
            "/api/v1/workers/hub-credentials",
            Some(serde_json::json!({
                "hub": "huggingface",
                "token": "hf_secret_never_leak_999"
            })),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(put_resp["data"]["configured"], true);
        assert!(!put_resp.to_string().contains("hf_secret_never_leak_999"));

        let (status, get_resp) =
            send_json(&app, &token, "GET", "/api/v1/workers/hub-credentials", None).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(get_resp["data"]["huggingface"]["configured"], true);
        assert!(!get_resp.to_string().contains("hf_secret_never_leak_999"));

        let (status, _) = send_json(
            &app,
            &token,
            "DELETE",
            "/api/v1/workers/hub-credentials/huggingface",
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (_, after_del) =
            send_json(&app, &token, "GET", "/api/v1/workers/hub-credentials", None).await?;
        assert_eq!(after_del["data"]["huggingface"]["configured"], false);

        // Models + route_count + loaded/idle & Tasks pagination
        let (_, created) = send_json(
            &app,
            &token,
            "POST",
            "/api/v1/workers",
            Some(serde_json::json!({ "name": "models-worker" })),
        )
        .await?;
        let wid = created["data"]["worker"]["id"].as_str().unwrap().to_owned();
        let raw_tok = created["data"]["enrollment_token"]["token"]
            .as_str()
            .unwrap()
            .to_owned();
        let (_stream, _h) = enroll_and_connect(&gw, &raw_tok, "rt-models").await?;

        gw.storage
            .routes()
            .put(PutRoute {
                id: None,
                model_id: RouteId::from("tts-kokoro"),
                display_name: None,
                purpose: Some(RoutePurpose::AudioSpeech),
                default_thinking_level: None,
                billing: None,
                selection_strategy: "traffic_equalization".to_owned(),
                is_enabled: true,
                targets: Some(vec![CreateTarget {
                    provider_id: String::new(),
                    worker_id: Some(wid.clone()),
                    worker_engine_id: Some("audio.cpp".to_owned()),
                    model: "kokoro-82m".to_owned(),
                    enabled: true,
                    priority: Some(1),
                    first_token_timeout_ms: Some(30_000),
                    target_retry_budget: Some(0),
                    target_cooldown_ms: Some(0),
                    max_queue_wait_ms: None,
                    config_mode: Some(TargetConfigMode::Shared),
                    thinking_level_map: vec![],
                }]),
            })
            .await?;

        let (status, models_resp) = send_json(
            &app,
            &token,
            "GET",
            &format!("/api/v1/workers/{wid}/models"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(models_resp["data"][0]["model_id"], "kokoro-82m");
        assert_eq!(models_resp["data"][0]["vram_state"], "loaded");
        assert_eq!(models_resp["data"][0]["route_count"], 1);

        // Seed 3 download jobs and paginate with limit=2
        for idx in 0..3 {
            gw.storage
                .workers()
                .create_download_job(
                    CreateWorkerModelDownloadJob {
                        worker_id: wid.clone(),
                        engine_id: "audio.cpp".to_owned(),
                        worker_model_id: format!("m-{idx}"),
                        request_spec_json: serde_json::json!({ "repo": format!("org/m-{idx}") }),
                        total_bytes: 1000,
                        selected_mirror: None,
                    },
                    20_000 + idx,
                )
                .await?;
        }
        let (status, page1) = send_json(
            &app,
            &token,
            "GET",
            &format!("/api/v1/workers/{wid}/tasks?limit=2"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page1["data"]["items"].as_array().unwrap().len(), 2);
        assert_eq!(page1["data"]["has_more"], true);
        let cursor = page1["data"]["next_cursor"].as_str().unwrap();

        let (status, page2) = send_json(
            &app,
            &token,
            "GET",
            &format!("/api/v1/workers/{wid}/tasks?limit=2&cursor={cursor}"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page2["data"]["items"].as_array().unwrap().len(), 1);
        assert_eq!(page2["data"]["has_more"], false);

        Ok(())
    }

    #[test]
    fn sse_throttle_rules_for_telemetry_and_model_download() {
        let mut state = WorkerEventThrottleState::default();
        let t0 = Instant::now();

        // Telemetry: first passes, <2s dropped, >=2s passes, other worker passes independently
        let tel_a = WorkerEvent::WorkerTelemetry {
            worker_id: "w1".to_owned(),
            telemetry: None,
            capability_slots: vec![],
            timestamp_ms: 1,
        };
        let tel_b = WorkerEvent::WorkerTelemetry {
            worker_id: "w2".to_owned(),
            telemetry: None,
            capability_slots: vec![],
            timestamp_ms: 1,
        };
        assert!(state.should_emit(&tel_a, t0));
        assert!(!state.should_emit(&tel_a, t0 + Duration::from_millis(1500)));
        assert!(state.should_emit(&tel_b, t0 + Duration::from_millis(100)));
        assert!(state.should_emit(&tel_a, t0 + Duration::from_secs(2)));

        // Model download: 500ms OR >=1% delta; terminal always passes immediately
        let dl_event =
            |downloaded: u64, total: u64, stage: ModelDownloadStage| WorkerEvent::ModelDownload {
                worker_id: "w1".to_owned(),
                job_id: JobId::new("job-1"),
                progress: Some(ModelDownloadProgress {
                    job_id: JobId::new("job-1"),
                    stage,
                    downloaded_bytes: downloaded,
                    total_bytes: total,
                    bytes_per_sec: None,
                    selected_mirror: None,
                    completed_files: None,
                    total_files: None,
                    current_file: None,
                }),
                finished: None,
                timestamp_ms: 10,
            };
        // First progress passes
        assert!(state.should_emit(&dl_event(0, 1000, ModelDownloadStage::Downloading), t0));
        // +0.5% after 100ms -> throttled
        assert!(!state.should_emit(
            &dl_event(5, 1000, ModelDownloadStage::Downloading),
            t0 + Duration::from_millis(100)
        ));
        // +1% after 150ms -> passes immediately!
        assert!(state.should_emit(
            &dl_event(10, 1000, ModelDownloadStage::Downloading),
            t0 + Duration::from_millis(150)
        ));
        // +0% after 500ms -> passes!
        assert!(state.should_emit(
            &dl_event(10, 1000, ModelDownloadStage::Downloading),
            t0 + Duration::from_millis(650)
        ));
        // Terminal event after 10ms -> ALWAYS passes immediately!
        let terminal = WorkerEvent::ModelDownload {
            worker_id: "w1".to_owned(),
            job_id: JobId::new("job-1"),
            progress: None,
            finished: Some(ModelDownloadFinished {
                job_id: JobId::new("job-1"),
                outcome: ModelDownloadOutcome::Cancelled,
            }),
            timestamp_ms: 20,
        };
        assert!(state.should_emit(&terminal, t0 + Duration::from_millis(660)));

        // Non-throttled events always pass immediately
        let state_ev = WorkerEvent::WorkerState {
            worker_id: "w1".to_owned(),
            connection_state: WorkerRuntimeConnectionState::Online,
            admin_state: Some(WorkerAdminState::Active),
            runtime_id: None,
            timestamp_ms: 30,
        };
        assert!(state.should_emit(&state_ev, t0));
    }

    #[tokio::test]
    async fn http_worker_events_sse_filters_by_worker_id() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (gw, app, token) = http_fixture(dir.path(), None).await?;

        // Create two workers
        let (_, c1) = send_json(
            &app,
            &token,
            "POST",
            "/api/v1/workers",
            Some(serde_json::json!({ "name": "sse-w1" })),
        )
        .await?;
        let (_, c2) = send_json(
            &app,
            &token,
            "POST",
            "/api/v1/workers",
            Some(serde_json::json!({ "name": "sse-w2" })),
        )
        .await?;
        let w1_id = c1["data"]["worker"]["id"].as_str().unwrap().to_owned();
        let w2_id = c2["data"]["worker"]["id"].as_str().unwrap().to_owned();

        // Open SSE stream filtered to w1_id
        let resp = app
            .clone()
            .oneshot(
                Request::get(format!("/api/v1/workers/events?worker_id={w1_id}"))
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            resp.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.contains("text/event-stream"))
        );

        let mut body_stream = resp.into_body().into_data_stream();

        // Trigger state change on w2 (should be filtered out) then w1 (should be received)
        let _ = gw.admin().disable_worker(&w2_id).await?;
        let _ = gw.admin().disable_worker(&w1_id).await?;

        let chunk = tokio::time::timeout(Duration::from_secs(3), body_stream.next())
            .await?
            .expect("expected SSE chunk")?;
        let text = String::from_utf8_lossy(&chunk);
        assert!(text.contains("event: worker_state"), "chunk was: {text}");
        assert!(text.contains(&w1_id), "expected w1_id in chunk: {text}");
        assert!(
            !text.contains(&w2_id),
            "w2_id should be filtered out: {text}"
        );

        Ok(())
    }
}
