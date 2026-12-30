use axum::Json;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use stravia_admin::GatewayAdminExt;
use stravia_core::Gateway;

use super::{cli::catalog::DiagnosticAccess, observations::schema};
use crate::operations::OperationRegistry;
use stravia_api_contract::{Action, ErrorEnvelope, Guard, Idempotency, OperationMeta, Permission};
use utoipa_axum::routes;

pub(super) fn operations() -> OperationRegistry {
    let mut registry = OperationRegistry::default();
    macro_rules! diagnostic {
        ($handler:ident,$id:literal,$command:literal,$action:ident,$guard:ident,$idem:ident,$secret:literal) => {{
            registry = registry
                .routes(routes!($handler))
                .expect("invalid diagnostic route");
            registry.operations.push(OperationMeta {
                operation_id: $id,
                command: &["performance", $command],
                permissions: &[Permission {
                    resource: "performance",
                    action: Action::$action,
                }],
                guard: Guard::$guard,
                secret_output: $secret,
                idempotency: Idempotency::$idem,
                timeout_hint_secs: None,
                response_mode: None,
                dry_run: false,
                sources: &[],
            });
        }};
    }
    diagnostic!(
        recording_state,
        "performance_recording",
        "recording",
        Read,
        Direct,
        Idempotent,
        false
    );
    diagnostic!(
        update_recording_state,
        "performance_recording_update",
        "set-recording",
        ManageSecurity,
        Confirm,
        None,
        false
    );
    diagnostic!(
        metrics,
        "performance_snapshot",
        "snapshot",
        Read,
        Direct,
        Idempotent,
        false
    );
    diagnostic!(
        timeline,
        "performance_timeline",
        "timeline",
        Read,
        Direct,
        Idempotent,
        false
    );
    diagnostic!(
        export,
        "performance_export",
        "export",
        Read,
        Direct,
        Idempotent,
        false
    );
    registry
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct PerformanceRecordingUpdate {
    enabled: bool,
    #[serde(default)]
    duration_secs: Option<u64>,
}

/// 查询按需性能录制状态（独立于常驻飞行记录器）。
#[utoipa::path(get,path="/performance/recording",operation_id="performance_recording",
    extensions(("x-stravia-domain-errors" = json!(super::diagnostic_errors(axum::http::Method::GET, &[])))),
    tag="performance",
responses((status=200,description="recording",body=schema::ObservationResult<schema::PerformanceRecordingState>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn recording_state(_access: DiagnosticAccess, State(gateway): State<Gateway>) -> Response {
    Json(serde_json::json!({ "data": gateway.admin().performance_recording_state() }))
        .into_response()
}

/// 开启或停止按需性能录制，最长 15 分钟自动停止。
#[utoipa::path(put,path="/performance/recording",operation_id="performance_recording_update",
    extensions(("x-stravia-domain-errors" = json!(super::diagnostic_errors(axum::http::Method::PUT, &[])))),
    tag="performance",
request_body=PerformanceRecordingUpdate,
responses((status=200,description="set-recording",body=schema::ObservationResult<schema::PerformanceRecordingState>),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn update_recording_state(
    _access: DiagnosticAccess,
    State(gateway): State<Gateway>,
    Json(update): Json<PerformanceRecordingUpdate>,
) -> Response {
    let state = gateway
        .admin()
        .set_performance_recording(update.enabled, update.duration_secs);
    Json(serde_json::json!({ "data": state })).into_response()
}

/// Authenticated admin export: Prometheus text exposition format version 0.0.4.
#[utoipa::path(get,path="/performance/snapshot",operation_id="performance_snapshot",
    extensions(("x-stravia-domain-errors" = json!(super::diagnostic_errors(axum::http::Method::GET, &[])))),
    tag="performance",
responses((status=200,description="snapshot",body=String,content_type="text/plain"),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn metrics(_access: DiagnosticAccess, State(gateway): State<Gateway>) -> Response {
    let mut response = match gateway.admin().performance_metrics() {
        Some(body) => (StatusCode::OK, body).into_response(),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            "performance recorder unavailable",
        )
            .into_response(),
    };
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        "text/plain; version=0.0.4; charset=utf-8"
            .parse()
            .expect("static MIME"),
    );
    attachment(response, "stravia-performance.prom")
}

/// 管理员导出本轮 Chrome Trace；磁盘历史读取不占用异步执行线程。
#[utoipa::path(get,path="/performance/timeline",operation_id="performance_timeline",
    extensions(("x-stravia-domain-errors" = json!(super::diagnostic_errors(axum::http::Method::GET, &[])))),
    tag="performance",
responses((status=200,description="timeline",body=schema::PerformanceTimeline),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn timeline(_access: DiagnosticAccess, State(gateway): State<Gateway>) -> Response {
    let snapshot =
        tokio::task::spawn_blocking(move || gateway.admin().performance_timeline()).await;
    let response = match snapshot {
        Ok(snapshot) => axum::Json(snapshot).into_response(),
        Err(error) => {
            tracing::warn!(%error, "performance timeline export task failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "performance timeline unavailable",
            )
                .into_response()
        }
    };
    attachment(response, "stravia-performance-trace.json")
}

/// 管理员一次下载指标与时间线的 zip；读取磁盘历史、序列化与压缩均在阻塞线程完成。
#[utoipa::path(get,path="/performance/export",operation_id="performance_export",
    extensions(("x-stravia-domain-errors" = json!(super::diagnostic_errors(axum::http::Method::GET, &[])))),
    tag="performance",
responses((status=200,description="export",body=inline(super::BinaryBody),content_type="application/zip"),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn export(_access: DiagnosticAccess, State(gateway): State<Gateway>) -> Response {
    let archive = tokio::task::spawn_blocking(move || gateway.admin().performance_archive()).await;
    let response = match archive {
        Ok(Ok(Some(bytes))) => (
            [
                (header::CONTENT_TYPE.as_str(), "application/zip".to_owned()),
                (
                    "x-stravia-archive-entries",
                    stravia_admin::PERFORMANCE_ARCHIVE_ENTRIES.join(","),
                ),
            ],
            bytes,
        )
            .into_response(),
        Ok(Ok(None)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "performance recorder unavailable",
        )
            .into_response(),
        Ok(Err(error)) => {
            tracing::warn!(%error, "performance archive export failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "performance archive export failed",
            )
                .into_response()
        }
        Err(error) => {
            tracing::warn!(%error, "performance archive export task failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "performance archive unavailable",
            )
                .into_response()
        }
    };
    attachment(response, "stravia-performance.zip")
}

/// 性能导出一律作为不可缓存、不可嗅探的附件返回，失败响应也不例外。
fn attachment(mut response: Response, filename: &'static str) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_DISPOSITION,
        format!("attachment; filename=\"{filename}\"")
            .parse()
            .expect("static filename"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        "no-store".parse().expect("static policy"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        "nosniff".parse().expect("static policy"),
    );
    response
}
