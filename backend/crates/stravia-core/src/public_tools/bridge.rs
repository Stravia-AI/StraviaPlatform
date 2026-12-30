use std::{future::Future, sync::Arc, time::Duration};

use serde_json::{Value, json};
use stravia_runtime_contract::{Principal, hook::PlatformTool, protocol::ir::AiRequest};

use super::{ToolContext, ToolError, ToolOutput};
use crate::{
    Gateway,
    interaction_observation::{AdmissionFacts, IngressStart, RunOutcome, RunStart},
};

tokio::task_local! {
    pub(crate) static INGRESS_PROTOCOL: &'static str;
}

pub(crate) fn ingress_protocol() -> &'static str {
    INGRESS_PROTOCOL
        .try_with(|protocol| *protocol)
        .unwrap_or("tool")
}

/// 拒绝失效的 Key 或项目，不依赖透明注入开关。
pub(crate) async fn principal_available(
    gateway: &Gateway,
    principal: &Principal,
) -> Result<bool, ToolError> {
    Ok(
        crate::proxy::security::Security::new(gateway.storage.auth())
            .authorize_principal_capability(principal)
            .await
            .is_ok(),
    )
}

/// 内置工具与宿主工具复用同一个有界执行入口，在此把领域失败映射为公开业务错误。
pub(crate) async fn call_platform_tool<T: PlatformTool + Clone>(
    gateway: &Gateway,
    tool: &T,
    arguments: Value,
    context: &ToolContext,
    default_deadline: Duration,
    failure_code: &'static str,
) -> Result<ToolOutput, ToolError> {
    context
        .run_cli_execution(arguments, |arguments| {
            dispatch_platform_tool(
                gateway,
                tool,
                arguments,
                context,
                default_deadline,
                failure_code,
            )
        })
        .await
}

async fn dispatch_platform_tool<T: PlatformTool + Clone>(
    gateway: &Gateway,
    tool: &T,
    arguments: Value,
    context: &ToolContext,
    default_deadline: Duration,
    failure_code: &'static str,
) -> Result<ToolOutput, ToolError> {
    match gateway
        .dispatch_public_platform_tool(Arc::new(tool.clone()), arguments, context, default_deadline)
        .await
    {
        Ok(result) => {
            let (value, _) = crate::hook::tool::blocks_to_value(result.content)
                .map_err(|error| ToolError::new("result_encoding_failed", error.to_string()))?;
            Ok(if result.is_error {
                ToolOutput::execution_error(value)
            } else {
                ToolOutput::success(value)
            })
        }
        Err(error) => {
            let code = if error.code == "cancelled" {
                "cancelled"
            } else {
                failure_code
            };
            Ok(ToolOutput::execution_error(json!({
                "error": {
                    "code": code,
                    "message": error.to_string(),
                }
            })))
        }
    }
}

pub(crate) struct StandaloneToolObservation {
    pub(crate) run_id: String,
    pub(crate) principal: Principal,
    pub(crate) tool_name: String,
    pub(crate) route_id: String,
    pub(crate) model_display_name: Option<String>,
    pub(crate) client_request: AiRequest,
}

/// 已有推理观测时复用，否则为独立工具请求建立并收尾 Run。
pub(crate) struct StandaloneToolObservationScope {
    observer: crate::interaction_observation::RunObserver,
    standalone: bool,
}

impl StandaloneToolObservationScope {
    pub(crate) async fn enter(
        gateway: &Gateway,
        build_meta: impl FnOnce() -> StandaloneToolObservation,
    ) -> Self {
        let inherited = crate::interaction_observation::scope::current();
        let standalone = inherited.is_none();
        let observer = match inherited {
            Some(observer) => observer,
            None => {
                let meta = build_meta();
                let protocol = ingress_protocol();
                let mut ingress = gateway.observation.observe_ingress(IngressStart {
                    id: meta.run_id.clone(),
                    method: protocol.to_ascii_uppercase(),
                    path: format!("tools/call/{}", meta.tool_name),
                    protocol: protocol.into(),
                });
                let key_id = meta.principal.api_key_id();
                let auth_snapshot = match key_id {
                    Some(id) => resolve_standalone_auth_snapshot(gateway, id)
                        .await
                        .map(|snapshot| (id, snapshot)),
                    None => None,
                };
                let api_key_name =
                    if let Some((key_id, (key_name, project_id, project_name, owner))) =
                        auth_snapshot
                    {
                        ingress.set_authenticated_key_owner(owner.as_deref());
                        ingress.set_authenticated_source(key_id, &key_name);
                        ingress.set_authenticated_project(&project_id, &project_name);
                        Some(key_name)
                    } else {
                        None
                    };
                ingress.admit(
                    RunStart {
                        id: meta.run_id,
                        principal: key_id
                            .map(str::to_owned)
                            .unwrap_or_else(|| meta.principal.continuation_key()),
                        api_key_id: key_id.map(str::to_owned),
                        api_key_name,
                        route_id: meta.route_id,
                        model_display_name: meta.model_display_name,
                        ingress_protocol: protocol.into(),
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
) -> Option<(String, String, String, Option<String>)> {
    let auth = gateway.storage.auth()?;
    let key = match auth.find_api_key_by_id(api_key_id).await {
        Ok(Some(key)) => key,
        Ok(None) => return None,
        Err(error) => {
            tracing::warn!(
                api_key_id,
                %error,
                "failed to load API key metadata for standalone tool observation"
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
                "failed to load project metadata for standalone tool observation"
            );
            String::new()
        }
    };
    Some((key.name, project_id, project_name, key.owner_user_id))
}
