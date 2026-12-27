//! 单次、非流式文本检索。只允许绑定到同一空间的 Worker 目标参与派发。

mod dispatch;
mod error;
mod request;
mod response;

use std::time::Duration;

use stravia_runtime_contract::identifier::{new_type_id, prefix};
use stravia_runtime_contract::{CancellationToken, Deadline};

use crate::Gateway;
use crate::db::models::{RouteConfig, RoutePurpose};
use crate::interaction_observation::{
    IngressObserver, IngressStart, RejectedOutcome, RunEvent, RunObserver, RunOutcome,
};
use crate::proxy::ingress::admission::{Admission, RouteError};
use crate::proxy::security::ClientCredential;

pub use error::TextRetrievalError;
use request::Request;
pub use response::TextResponse;

/// 协议入口决定输入格式和必需的路由用途，客户端不能通过请求字段切换用途。
#[derive(Clone, Copy)]
pub enum TextEndpoint {
    /// 文本向量化，固定原生维数和浮点输出。
    Embeddings,
    /// 文本重排，按原始文档索引返回分数。
    Rerank,
}

impl TextEndpoint {
    /// HTTP 挂载和入口观测共同使用的公开路径。
    pub const fn path(self) -> &'static str {
        match self {
            Self::Embeddings => "/v1/embeddings",
            Self::Rerank => "/v1/rerank",
        }
    }

    fn protocol(self) -> &'static str {
        match self {
            Self::Embeddings => "openai_embeddings_v1",
            Self::Rerank => "rerank_v1",
        }
    }

    fn purpose(self) -> RoutePurpose {
        match self {
            Self::Embeddings => RoutePurpose::Embedding,
            Self::Rerank => RoutePurpose::Rerank,
        }
    }
}

/// 借用网关的鉴权、调度与观测服务，不建立额外连接或后台队列。
pub struct TextRetrievalService<'a> {
    gateway: &'a Gateway,
}

impl<'a> TextRetrievalService<'a> {
    pub(crate) fn new(gateway: &'a Gateway) -> Self {
        Self { gateway }
    }

    fn ingress(&self, endpoint: TextEndpoint, id: String) -> IngressObserver {
        self.gateway.observation.observe_ingress(IngressStart {
            id,
            method: "POST".into(),
            path: endpoint.path().into(),
            protocol: endpoint.protocol().into(),
        })
    }

    /// HTTP 限长读取失败时，仅按端点和状态记录一次校验拒绝；不读取正文、凭据或底层错误。
    pub fn reject_body(
        &self,
        endpoint: TextEndpoint,
        status: axum::http::StatusCode,
    ) -> TextRetrievalError {
        let error = if status == axum::http::StatusCode::PAYLOAD_TOO_LARGE {
            TextRetrievalError::too_large()
        } else {
            TextRetrievalError::invalid_body()
        };
        let mut ingress = self.ingress(endpoint, new_type_id(prefix::REQ));
        reject(&mut ingress, "validation", &error);
        error
    }

    /// 使用客户端密钥和原始 JSON 执行一次请求。准入或任务失败返回结构化错误；
    /// 首次派发前按请求计入实例窗口，受理后失败或取消不退次。只有整批校验成功才交付并计费。
    /// 丢弃 future 会取消已提交的任务。
    pub async fn execute(
        &self,
        endpoint: TextEndpoint,
        key: Option<&str>,
        body: &[u8],
    ) -> Result<TextResponse, TextRetrievalError> {
        let id = new_type_id(prefix::REQ);
        let mut ingress = self.ingress(endpoint, id.clone());
        let mut request = Request::parse(endpoint, body)
            .inspect_err(|err| reject(&mut ingress, "validation", err))?;
        ingress.set_model(&request.model);
        let credential = ClientCredential::from_secret(key.map(str::to_owned));
        let (admission, route) = Admission::route(
            self.gateway,
            &mut ingress,
            &credential,
            &request.model,
            endpoint.purpose(),
        )
        .await
        .map_err(|error| {
            let stage = error.stage();
            let err = match error {
                RouteError::Access(err) => TextRetrievalError::from(err),
                RouteError::Policy { denial, code } => TextRetrievalError::new(
                    denial.status_code().as_u16(),
                    code,
                    if code == "policy_route_denied" {
                        "Route denied by execution policy."
                    } else {
                        "Request denied by execution policy."
                    },
                ),
                RouteError::Missing => {
                    TextRetrievalError::new(404, "model_not_found", "Model not found.")
                }
                RouteError::Purpose(_) => TextRetrievalError::invalid(
                    "model",
                    format!(
                        "This endpoint requires a {} route.",
                        endpoint.purpose().as_str()
                    ),
                ),
            };
            reject(&mut ingress, stage, &err);
            err
        })?;
        admission
            .check_spend(self.gateway)
            .await
            .map_err(TextRetrievalError::from)
            .inspect_err(|err| reject(&mut ingress, "admission", err))?;
        let observer = admission.start(ingress, id, &route, endpoint.protocol(), false);
        let mut run = Run::new(observer, &route);
        let deadline = Deadline::from_now(Duration::from_secs(120));
        let result = tokio::select! {
            biased;
            () = deadline.wait() => Err(TextRetrievalError::timeout()),
            result = self.dispatch(&admission, &route, &mut request, &run, &deadline) => result,
        };
        match &result {
            Ok(_) => run.finish("completed", None),
            Err(err) => run.finish(err.status(), Some(err.code)),
        }
        result
    }
}

fn reject(ingress: &mut IngressObserver, stage: &str, err: &TextRetrievalError) {
    ingress.reject_pending(RejectedOutcome {
        stage: stage.to_owned(),
        code: err.code.to_owned(),
        status_code: err.status_code,
        failure: None,
    });
}

struct Run {
    observer: RunObserver,
    turn_id: String,
    cancellation: CancellationToken,
    finished: bool,
}

impl Run {
    fn new(observer: RunObserver, route: &RouteConfig) -> Self {
        let turn_id = new_type_id(prefix::TRN);
        observer.record(RunEvent::ModelTurnStarted {
            retention_detached: false,
            model_turn_id: turn_id.clone(),
            route_id: route.id.clone().into(),
            model_display_name: route.display_name.clone(),
            route_purpose: route.purpose,
            estimated_input_tokens: None,
        });
        Self {
            observer,
            turn_id,
            cancellation: CancellationToken::new(),
            finished: false,
        }
    }

    fn finish(&mut self, status: &str, code: Option<&str>) {
        self.finished = true;
        let completed = status == "completed";
        if completed {
            self.observer.record(RunEvent::ClientOutputCommitted);
        }
        self.observer.record(RunEvent::ModelTurnFinished {
            retention_detached: false,
            model_turn_id: self.turn_id.clone(),
            status: status.into(),
        });
        self.observer.finish(RunOutcome {
            client_output_committed: completed,
            delivery: None,
            delivery_completed_at: completed.then(|| chrono::Utc::now().timestamp_millis()),
            status: status.into(),
            terminal_reason: code.map(str::to_owned),
            generation_node_id: None,
            generation_root_id: None,
        });
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        if !self.finished {
            self.cancellation.cancel();
            self.finish("cancelled", Some("caller_disconnected"));
        }
    }
}
