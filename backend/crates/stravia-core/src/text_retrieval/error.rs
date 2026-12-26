use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Serialize;
use stravia_runtime_contract::model_turn::ModelTurnError;
use stravia_worker_contract::{TaskError, TaskErrorCategory, TaskErrorCode};

use crate::error::{GatewayError, project_media_gateway_error};
use crate::instance_window::{HttpSurface, WindowError};

/// 面向客户端的结构化错误。错误正文不含原始请求、节点诊断或连接信息。
#[derive(Debug, Serialize, thiserror::Error)]
#[error("{message}")]
pub struct TextRetrievalError {
    /// 对应的 HTTP 状态，不放入 JSON 错误详情。
    #[serde(skip)]
    pub status_code: u16,
    #[serde(skip)]
    window: Option<WindowError>,
    pub(super) code: &'static str,
    #[serde(rename = "type")]
    error_type: &'static str,
    param: Option<&'static str>,
    message: String,
}

impl TextRetrievalError {
    pub(super) fn new(status_code: u16, code: &'static str, message: impl Into<String>) -> Self {
        let error_type = match status_code {
            401 => "authentication_error",
            403 => "permission_error",
            429 => "rate_limit_error",
            400..=499 => "invalid_request_error",
            _ => "server_error",
        };
        Self {
            status_code,
            window: None,
            code,
            error_type,
            param: None,
            message: message.into(),
        }
    }

    pub(super) fn window(error: WindowError) -> Self {
        Self {
            window: Some(error),
            ..Self::new(error.status(), error.code(), error.to_string())
        }
    }

    /// 请求体超过内联上限时返回 413，调用方应缩短输入或拆批。
    pub fn too_large() -> Self {
        Self::new(
            413,
            "payload_too_large",
            "The request exceeds the 2 MiB limit. Shorten the text or split the batch.",
        )
    }

    /// 请求体读取失败时返回 400，不回显解析器的原始输入。
    pub fn invalid_body() -> Self {
        Self::new(
            400,
            "invalid_request_error",
            "Expected a JSON request body.",
        )
    }

    pub(super) fn invalid(param: &'static str, message: impl Into<String>) -> Self {
        Self {
            param: Some(param),
            ..Self::new(400, "invalid_request_error", message)
        }
    }

    pub(super) fn internal() -> Self {
        Self::new(500, "internal_error", "Could not process the request.")
    }

    pub(super) fn unavailable() -> Self {
        Self::new(
            503,
            "model_unavailable",
            "No compatible worker is available for this model.",
        )
    }

    pub(super) fn timeout() -> Self {
        Self::new(
            504,
            "deadline_exceeded",
            "The text retrieval request timed out.",
        )
    }

    pub(super) fn status(&self) -> &'static str {
        if self.status_code == 499 {
            "cancelled"
        } else {
            "failed"
        }
    }

    pub(super) fn selection(err: ModelTurnError) -> Self {
        match err.code.as_str() {
            "cancelled" => Self::new(499, "cancelled", "Request cancelled."),
            "deadline_exceeded" => Self::timeout(),
            "target_rpm_queue_full" => Self::new(503, "target_rpm_queue_full", err.message),
            "target_rpm_busy" | "target_rpm_exceeded" => Self::new(
                429,
                "target_rpm_exceeded",
                "The worker request rate limit was reached.",
            ),
            "worker_queue_full" => Self::new(429, "worker_queue_full", "The worker queue is full."),
            "worker_slot_busy" => Self::new(503, "worker_slot_busy", "All worker slots are busy."),
            "model_unavailable" | "no_eligible_target" => Self::unavailable(),
            _ => Self::internal(),
        }
    }

    pub(super) fn worker(err: &TaskError) -> Self {
        // Worker 的 message、details 可包含用户原文；只有结构化错误码进入响应和观测。
        let code = err.code.as_str();
        match err.code {
            TaskErrorCode::Cancelled => Self::new(499, code, "Request cancelled."),
            TaskErrorCode::PayloadTooLarge => Self::too_large(),
            TaskErrorCode::SlotBusy | TaskErrorCode::QueueTimeout => {
                Self::new(503, code, "All worker slots are busy.")
            }
            TaskErrorCode::InvalidInput => Self::new(
                400,
                code,
                "The model rejected the input. Shorten each text or query-document pair and check the model's token limit.",
            ),
            TaskErrorCode::Oom => Self::new(502, code, "The worker ran out of memory."),
            TaskErrorCode::EngineCrashed => {
                Self::new(502, code, "The worker engine stopped unexpectedly.")
            }
            _ => match err.effective_category() {
                TaskErrorCategory::CapacityOrState => {
                    Self::new(503, code, "The worker model is unavailable.")
                }
                TaskErrorCategory::CallerInvalidInput => Self::new(
                    400,
                    code,
                    "The model does not support the requested input or parameters.",
                ),
                TaskErrorCategory::AuthorizationOrCancelled => Self::new(
                    403,
                    code,
                    "This worker capability is not available to the caller.",
                ),
                TaskErrorCategory::ExecutionFailure => {
                    Self::new(502, code, "The worker failed to return a valid result.")
                }
            },
        }
    }
}

impl IntoResponse for TextRetrievalError {
    fn into_response(self) -> Response {
        if let Some(error) = self.window {
            return error.response(HttpSurface::OpenAi);
        }
        #[derive(Serialize)]
        struct ErrorEnvelope {
            error: TextRetrievalError,
        }
        let status =
            StatusCode::from_u16(self.status_code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (status, Json(ErrorEnvelope { error: self })).into_response()
    }
}

impl From<GatewayError> for TextRetrievalError {
    fn from(err: GatewayError) -> Self {
        let projected = project_media_gateway_error(err);
        if projected.status_code >= 500 {
            return Self::internal();
        }
        Self {
            status_code: projected.status_code,
            window: None,
            code: projected.code,
            error_type: projected.error_type,
            message: projected.message,
            param: None,
        }
    }
}
