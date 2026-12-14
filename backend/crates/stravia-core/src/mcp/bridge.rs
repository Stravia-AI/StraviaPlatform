use std::{
    future::Future,
    sync::Arc,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use stravia_runtime_contract::{
    Principal,
    hook::{PlatformTool, ReadExposureScope, ToolExecutionContext},
    protocol::ir::AiRequest,
};

use super::{McpContext, McpToolError, McpToolOutput};
use crate::{
    Gateway,
    interaction_observation::{AdmissionFacts, IngressStart, RunOutcome, RunStart},
};

/// 检查指定 API Key 是否有效（启用且未过期），以决定内置 MCP 工具是否可用。
pub(crate) async fn api_key_allows_mcp(
    gateway: &Gateway,
    api_key_id: &str,
) -> Result<bool, McpToolError> {
    Ok(
        crate::proxy::security::Security::new(gateway.storage.auth())
            .authorize_principal_capability(&Principal::new(api_key_id.to_owned()))
            .await
            .is_ok(),
    )
}

/// 通过 ADR-0082 有界同步等待与后台交接管线执行平台工具，并统一映射 MCP 输出与取消错误码。
pub(crate) async fn call_platform_tool<T: PlatformTool + Clone>(
    gateway: &Gateway,
    tool: &T,
    arguments: Value,
    context: &McpContext,
    default_deadline: Duration,
    failure_code: &'static str,
) -> Result<McpToolOutput, McpToolError> {
    let (cancellation, deadline) = context.execution().unwrap_or_else(|| {
        (
            context.request_cancellation().unwrap_or_default(),
            Instant::now() + default_deadline,
        )
    });
    let caller_cancellation = cancellation.clone();
    let run_id = stravia_runtime_contract::identifier::new_type_id(
        stravia_runtime_contract::identifier::prefix::RUN,
    );
    let execution_context = ToolExecutionContext {
        request_id: run_id.clone(),
        run_id,
        interaction_id: None,
        principal: Principal::new(context.api_key_id.clone()),
        read_scope: ReadExposureScope::FULL,
        generate_scope: stravia_runtime_contract::hook::GenerateExposureScope::FULL,
        cancellation,
        progress: None,
    };
    let result = crate::tool_execution::scope_request(
        deadline,
        gateway.dispatch_platform_tool(
            Arc::new(tool.clone()),
            arguments,
            execution_context,
            crate::tool_execution::ExecutionSource::Mcp,
        ),
    )
    .await;
    match result {
        Ok(delivery) => {
            let result = delivery.output;
            let (value, _) = crate::hook::tool::blocks_to_value(result.content)
                .map_err(|error| McpToolError::new("result_encoding_failed", error.to_string()))?;
            Ok(if result.is_error {
                McpToolOutput::execution_error(value)
            } else {
                McpToolOutput::success(value)
            })
        }
        Err(error) => {
            let code = if caller_cancellation.is_cancelled() {
                "cancelled"
            } else {
                failure_code
            };
            Ok(McpToolOutput::execution_error(json!({
                "error": {
                    "code": code,
                    "message": error.to_string(),
                }
            })))
        }
    }
}

pub(crate) struct StandaloneMcpObservation {
    pub(crate) run_id: String,
    pub(crate) principal_id: String,
    pub(crate) tool_name: String,
    pub(crate) route_id: String,
    pub(crate) model_display_name: Option<String>,
    pub(crate) client_request: AiRequest,
}

/// 独立 MCP 调用的观测作用域：存在外层推理观测时直接复用，否则为本次调用建立并收尾独立 Run。
pub(crate) struct StandaloneMcpObservationScope {
    observer: crate::interaction_observation::RunObserver,
    standalone: bool,
}

impl StandaloneMcpObservationScope {
    pub(crate) async fn enter(
        gateway: &Gateway,
        build_meta: impl FnOnce() -> StandaloneMcpObservation,
    ) -> Self {
        let inherited = crate::interaction_observation::scope::current();
        let standalone = inherited.is_none();
        let observer = match inherited {
            Some(observer) => observer,
            None => {
                let meta = build_meta();
                let mut ingress = gateway.observation.observe_ingress(IngressStart {
                    id: meta.run_id.clone(),
                    method: "MCP".into(),
                    path: format!("tools/call/{}", meta.tool_name),
                    protocol: "mcp".into(),
                });
                let auth_snapshot =
                    resolve_standalone_auth_snapshot(gateway, &meta.principal_id).await;
                let api_key_name = if let Some((key_name, project_id, project_name)) = auth_snapshot
                {
                    ingress.set_authenticated_source(&meta.principal_id, &key_name);
                    ingress.set_authenticated_project(&project_id, &project_name);
                    Some(key_name)
                } else {
                    None
                };
                ingress.admit(
                    RunStart {
                        id: meta.run_id,
                        principal: meta.principal_id.clone(),
                        api_key_id: Some(meta.principal_id),
                        api_key_name,
                        route_id: meta.route_id,
                        model_display_name: meta.model_display_name,
                        ingress_protocol: "mcp".into(),
                    },
                    AdmissionFacts {
                        client_request: Arc::new(meta.client_request),
                        has_new_user: true,
                        has_matching_pending_tool_result: false,
                        generation_root_id: None,
                        generation_parent_id: None,
                    },
                )
            }
        };
        Self {
            observer,
            standalone,
        }
    }

    pub(crate) fn observer(&self) -> crate::interaction_observation::RunObserver {
        self.observer.clone()
    }

    pub(crate) fn is_standalone(&self) -> bool {
        self.standalone
    }

    pub(crate) async fn run<T, E, Fut, Classify>(
        self,
        work: Fut,
        classify: Classify,
    ) -> Result<T, E>
    where
        Fut: Future<Output = Result<T, E>>,
        Classify: FnOnce(&Result<T, E>) -> (&'static str, Option<String>),
    {
        let result =
            crate::interaction_observation::scope::scope(Some(self.observer.clone()), work).await;
        if self.standalone {
            let (status, terminal_reason) = classify(&result);
            self.observer.finish(RunOutcome {
                client_output_committed: false,
                delivery: None,
                delivery_completed_at: None,
                status: status.into(),
                terminal_reason,
                generation_node_id: None,
                generation_root_id: None,
            });
        }
        result
    }
}

async fn resolve_standalone_auth_snapshot(
    gateway: &Gateway,
    api_key_id: &str,
) -> Option<(String, String, String)> {
    let auth = gateway.storage.auth()?;
    let key = match auth.find_api_key_by_id(api_key_id).await {
        Ok(Some(key)) => key,
        Ok(None) => return None,
        Err(error) => {
            tracing::warn!(
                api_key_id,
                %error,
                "failed to load API key metadata for standalone MCP observation"
            );
            return None;
        }
    };
    let project_id = if key.project_id.trim().is_empty() {
        crate::db::models::DEFAULT_PROJECT_ID.to_owned()
    } else {
        key.project_id
    };
    let project_name = match auth.find_project_by_id(&project_id).await {
        Ok(Some(project)) => project.name,
        Ok(None) => String::new(),
        Err(error) => {
            tracing::warn!(
                api_key_id,
                project_id = %project_id,
                %error,
                "failed to load project metadata for standalone MCP observation"
            );
            String::new()
        }
    };
    Some((key.name, project_id, project_name))
}
