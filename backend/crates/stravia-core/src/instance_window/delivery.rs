use super::{Window, WindowError};
use axum::{
    Json,
    http::header,
    response::{IntoResponse, Response},
};
use serde_json::json;
use std::sync::OnceLock;
use stravia_runtime_contract::protocol::ids::Protocol;

/// 仅决定错误信封。协议状态码、恢复时间和窗口判定来自同一份准入结果。
#[derive(Clone, Copy)]
pub enum HttpSurface {
    OpenAi,
    Anthropic,
    Gemini,
    Cli,
}

impl From<Protocol> for HttpSurface {
    fn from(value: Protocol) -> Self {
        match value {
            Protocol::AnthropicMessages => Self::Anthropic,
            Protocol::GoogleGemini => Self::Gemini,
            _ => Self::OpenAi,
        }
    }
}

impl WindowError {
    pub(crate) fn diagnostic(self) -> crate::interaction_observation::FailureDiagnostic {
        crate::interaction_observation::FailureDiagnostic::platform(
            self.code(),
            self.to_string(),
            self.status(),
        )
    }

    pub(crate) fn response(self, surface: HttpSurface) -> Response {
        self.render(surface, None)
    }

    pub(crate) fn search_response(self, request_id: &str) -> Response {
        self.render(HttpSurface::OpenAi, Some(request_id))
    }

    fn render(self, surface: HttpSurface, search_request_id: Option<&str>) -> Response {
        let (code, status) = self.rejection();
        let message = self.to_string();
        let exhausted = matches!(self, Self::Exhausted { .. });
        let kind = if exhausted {
            "rate_limit_error"
        } else {
            "server_error"
        };
        let mut body = match surface {
            HttpSurface::Cli => json!({"error":code,"message":message}),
            HttpSurface::Gemini => json!({"error":{"code":status.as_u16(), "message":message,
                "status":if exhausted { "RESOURCE_EXHAUSTED" } else { "UNAVAILABLE" }, "reason":code}}),
            HttpSurface::Anthropic => {
                json!({"type":"error","error":{"type":kind,"code":code,"message":message}})
            }
            HttpSurface::OpenAi => match search_request_id {
                Some(request_id) => {
                    json!({"error":{"type":code,"code":status.as_u16(),"message":message,"request_id":request_id}})
                }
                None => json!({"error":{"type":kind,"code":code,"message":message,"param":null}}),
            },
        };
        if let Self::Exhausted { at_ms, retry_after } = self {
            let details = if matches!(surface, HttpSurface::Cli) {
                &mut body
            } else {
                &mut body["error"]
            };
            details["earliest_release_at_ms"] = at_ms.into();
            details["retry_after_seconds"] = retry_after.into();
        }
        let mut response = (status, Json(body)).into_response();
        // 已按入口投影；Responses 的二次通用错误归一化会丢失恢复信息。
        response.extensions_mut().insert(self);
        response.extensions_mut().insert(self.diagnostic());
        if let Self::Exhausted { retry_after, .. } = self {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, retry_after.into());
        }
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
        response
    }
}

// 媒体和 CLI 的领域返回值也是嵌入式 API，不能向其中塞 HTTP 回调或修改既有结构。
// 仅把已判定的准入错误传给外层，以保留跨协议的恢复字段与响应头。
tokio::task_local! {
    static HTTP: OnceLock<WindowError>;
}

/// 对一次媒体或 CLI 请求投影窗口错误；未发生窗口拒绝时原样返回业务响应。
pub async fn deliver_http(surface: HttpSurface, work: impl Future<Output = Response>) -> Response {
    HTTP.scope(OnceLock::new(), async {
        let response = work.await;
        HTTP.with(|slot| match slot.get() {
            Some(error) => error.response(surface),
            None => response,
        })
    })
    .await
}

impl Window {
    pub(crate) async fn admit_http(&self) -> Result<(), WindowError> {
        self.admit().await.inspect_err(|error| {
            if HTTP
                .try_with(|slot| slot.set(*error))
                .is_ok_and(|result| result.is_err())
            {
                tracing::warn!("multiple window outcomes for one transport");
            }
        })
    }
}
