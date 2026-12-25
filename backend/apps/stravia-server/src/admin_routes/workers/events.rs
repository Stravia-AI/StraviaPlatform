use std::convert::Infallible;

use axum::extract::{Query, State};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use serde::Deserialize;
use stravia_admin::GatewayAdminExt;
use stravia_admin::identity::AdminAction;
use stravia_api_contract::ErrorEnvelope;
use stravia_core::Gateway;
use stravia_worker::WorkerEvent;

use super::models::model_event;
use super::{Access, authorize_worker};
use crate::admin_routes::status::err;

// ── Single Admin SSE Stream (`GET /api/v1/workers/events`) ──

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkerEventsQuery {
    #[serde(default)]
    worker_id: Option<String>,
}

pub(super) fn encode_worker_sse_event(event: WorkerEvent) -> Event {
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
        } => model_event(
            "model_download",
            serde_json::json!({
                "worker_id": worker_id,
                "job_id": job_id,
                "progress": progress,
                "finished": finished,
                "timestamp_ms": timestamp_ms,
            }),
        ),
        WorkerEvent::WorkerModelsChanged {
            worker_id,
            models,
            timestamp_ms,
        } => model_event(
            "worker_models_changed",
            serde_json::json!({
                "worker_id": worker_id,
                "models": models,
                "timestamp_ms": timestamp_ms,
            }),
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

#[utoipa::path(get, path="/workers/events", operation_id="worker_events", summary="Stream live worker events (CLI: use --wait for the next event). No replay.",
params(("worker_id"=Option<String>,Query)),
responses((status=200, description="Stream live worker events (CLI: use --wait for the next event). No replay.", body=String, content_type="text/event-stream"),
(status=400,description="Invalid request",body=ErrorEnvelope),
(status=401,description="Authentication required",body=ErrorEnvelope),
(status=403,description="Worker permission required",body=ErrorEnvelope),
(status=404,description="Worker or component not found",body=ErrorEnvelope),
(status=500,description="Check commit_state before retrying",body=ErrorEnvelope),
(status=503,description="Service unavailable",body=ErrorEnvelope),
(status="default",description="Unexpected failure",body=ErrorEnvelope)))]
pub(super) async fn worker_events_handler(
    access: Access,
    State(gw): State<Gateway>,
    Query(query): Query<WorkerEventsQuery>,
) -> Response {
    let filter_worker_id = query
        .worker_id
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    if let Err(error) =
        authorize_worker(&access, AdminAction::Read, filter_worker_id.as_deref()).await
    {
        return err(error);
    }

    let sse_stream = gw
        .admin()
        .subscribe_worker_events(filter_worker_id)
        .map(|event| Ok::<Event, Infallible>(encode_worker_sse_event(event)));

    Sse::new(sse_stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}
