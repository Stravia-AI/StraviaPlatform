//! 只在 OAuth 目录的新执行入口检查额度。工具、Agent 轮次及后台交接继承同一个 Run。
use super::{AuthorizedTools, ToolContext, ToolError, ToolFile, ToolOutput, bridge, read};
use crate::{
    error::GatewayError,
    interaction_observation::{
        AdmissionFacts, IngressStart, RejectedOutcome, RunEvent, RunOutcome, RunStart, scope,
    },
    storage::traits::ProjectAccessRecord,
};
use serde_json::Value;
use std::{sync::Arc, time::Instant};
use stravia_runtime_contract::{
    artifact::{ArtifactByteStream, ArtifactId, ArtifactRef},
    identifier::{new_type_id, prefix},
};
use stravia_web_access_contract::read_path::{ReadTarget, decode_read_input_ref, parse_read_input};

enum Action {
    Execute,
    Retrieve,
    MissingFile,
}

async fn classify(
    tools: &AuthorizedTools,
    name: &str,
    arguments: &Value,
) -> Result<Action, ToolError> {
    if name != read::TOOL_NAME {
        return Ok(Action::Execute);
    }
    let target = decode_read_input_ref(arguments)
        .and_then(|input| parse_read_input(&input))
        .map_err(|_| ToolError::new("invalid_input", "Invalid read request"))?;
    Ok(match target {
        ReadTarget::ToolExecution(_) => Action::Retrieve,
        ReadTarget::Resource(resource) => {
            let Ok(id) = ArtifactId::from_reference(&resource.url) else {
                return Ok(Action::Execute);
            };
            if resource.options.download {
                return Ok(Action::Retrieve);
            }
            if resource.options.question.is_some() {
                return Ok(Action::Execute);
            }
            // 省略 question 的图片和音频仍会启动模型。只信归属检查后的不可变 MIME，
            // 取不到元数据时不得把可能收费的执行判作免费取回。
            let store = tools
                .gateway
                .artifact_store()
                .ok_or_else(|| unavailable(anyhow::anyhow!("missing artifact store")))?;
            match store
                .inspect_metadata(&tools.context.execution_principal(), &id)
                .await
            {
                Ok(Some(file))
                    if !crate::media::image_mime(&file.mime_type)
                        && !crate::media::audio_mime(&file.mime_type) =>
                {
                    Action::Retrieve
                }
                // 未命中时直接结束，既不扣 RPM，也不允许重传同一 ID 后无准入地进入理解。
                Err(stravia_runtime_contract::artifact::ArtifactError::NotFound) => {
                    Action::MissingFile
                }
                Ok(_) => Action::Execute,
                Err(error) => return Err(unavailable(error.into())),
            }
        }
        ReadTarget::History(_)
        | ReadTarget::Search(_)
        | ReadTarget::Continuation(_)
        | ReadTarget::SearchSource(_) => Action::Execute,
    })
}

fn unavailable(error: anyhow::Error) -> ToolError {
    tracing::warn!(%error, "CLI admission unavailable");
    ToolError::new("configuration_unavailable", "Tool admission unavailable")
}

impl AuthorizedTools {
    async fn admit_cli(
        &self,
        user: &str,
        project: &ProjectAccessRecord,
    ) -> Result<(), GatewayError> {
        self.gateway
            .check_project_spend_limit(&project.id, project.spend_limit_nanos)
            .await?;
        self.gateway.check_user_spend_limit(user).await?;
        let Some(store) = self.gateway.storage.api_keys() else {
            return Err(GatewayError::internal(anyhow::anyhow!(
                "User quotas unavailable"
            )));
        };
        let limit = store
            .user_rpm_limit(user)
            .await
            .map_err(GatewayError::internal)?;
        self.gateway.acquire_root_rpm(
            Some(user),
            limit,
            &project.id,
            project.rpm_limit,
            &self.context.execution_principal(),
            None,
        )
    }

    pub(super) async fn call_cli(
        &self,
        user: &str,
        name: &str,
        arguments: Value,
        context: &ToolContext,
        files: Option<(Vec<ToolFile>, ArtifactByteStream)>,
    ) -> Result<(ToolOutput, Vec<ArtifactRef>), ToolError> {
        let denied = || ToolError::new("authorization_failed", "Tool access denied");
        let Some(auth) = self.gateway.storage.auth() else {
            return Err(denied());
        };
        let project = auth
            .find_project_by_id(&context.project_id)
            .await
            .map_err(unavailable)?
            .ok_or_else(denied)?;

        if files.is_none() {
            match classify(self, name, &arguments).await? {
                Action::MissingFile => return Ok((read::file_error(), Vec::new())),
                Action::Retrieve => {
                    // 仍经目录和工具复验权限与数据归属；不生成新的执行或用量记录。
                    let mut query = context.clone();
                    query.result_gateway = Some(Arc::new(self.gateway.background_clone()));
                    return self
                        .gateway
                        .tool_catalog_provider
                        .call_visible_tool(&self.gateway, name, arguments, &query, &self.scope)
                        .await
                        .map(|output| (output, Vec::new()));
                }
                Action::Execute => {}
            }
        }
        if !project.is_enabled {
            return Err(denied());
        }
        let id = new_type_id(prefix::RUN);
        let mut ingress = self.gateway.observation.observe_ingress(IngressStart {
            id: id.clone(),
            method: "POST".into(),
            path: format!("tools/call/{name}"),
            protocol: "cli".into(),
        });
        ingress.set_authenticated_project(&project.id, &project.name);
        ingress.set_authenticated_cli(user);
        if let Err(error) = self.admit_cli(user, &project).await {
            let code = match error {
                GatewayError::ProjectSpendLimitReached => "project_spend_limit",
                GatewayError::UserSpendLimitReached => "user_spend_limit",
                GatewayError::ProjectRpmExceeded { .. } => "project_rpm_limit",
                GatewayError::UserRpmExceeded { .. } => "user_rpm_limit",
                _ => "configuration_unavailable",
            };
            ingress.reject(RejectedOutcome {
                stage: "admission".into(),
                code: code.into(),
                status_code: error.http_status().as_u16(),
                failure: None,
            });
            if code == "configuration_unavailable" {
                return Err(unavailable(error.into()));
            }
            return Err(ToolError::new(code, "Tool quota exceeded"));
        }
        let (arguments, mut artifacts) = if let Some((files, source)) = files {
            self.attach_cli_files(name, arguments, files, source)
                .await?
        } else {
            (arguments, Vec::new())
        };
        let observer = ingress.admit(
            RunStart {
                id: id.clone(),
                principal: context.execution_principal().continuation_key(),
                api_key_id: None,
                api_key_name: None,
                route_id: name.into(),
                model_display_name: Some(name.into()),
                ingress_protocol: "cli".into(),
            },
            AdmissionFacts {
                client_request: Arc::new(read::ReadTool::observation_request(name, &arguments)),
                has_new_user: true,
                has_matching_pending_tool_result: false,
                generation_root_id: None,
                generation_parent_id: None,
            },
        );
        observer.record(RunEvent::PlatformToolStarted {
            model_turn_id: id.clone(),
            tool_id: id.clone(),
            name: name.into(),
            input: Some(arguments.clone()),
        });
        let started = Instant::now();
        let invoke = async {
            if super::catalog::is_catalog_call(name) {
                return self.call_catalog(name, arguments, context).await;
            }
            self.gateway
                .tool_catalog_provider
                .call_visible_tool(&self.gateway, name, arguments, context, &self.scope)
                .await
        };
        let observed = scope::scope(Some(observer.clone()), invoke);
        let (result, diagnostics) = bridge::INGRESS_PROTOCOL
            .scope(
                "cli",
                crate::tool_execution::capture_platform_tool_diagnostics(observed),
            )
            .await;
        let (status, reason) = match &result {
            Ok(output) if !output.is_error => ("completed", None),
            Err(error) if error.code == "cancelled" => ("cancelled", Some(error.code.into())),
            Err(error) => ("failed", Some(error.code.into())),
            Ok(output) => (
                "failed",
                Some(
                    output.structured_content["error"]["code"]
                        .as_str()
                        .unwrap_or("tool_execution_failed")
                        .into(),
                ),
            ),
        };
        observer.record(RunEvent::PlatformToolFinished {
            model_turn_id: id.clone(),
            tool_id: id,
            status: status.into(),
            duration_ms: started.elapsed().as_millis().min(i64::MAX as u128) as i64,
            content: result
                .as_ref()
                .ok()
                .map(|output| output.structured_content.clone()),
            diagnostics,
        });
        observer.finish(RunOutcome {
            client_output_committed: false,
            delivery: None,
            delivery_completed_at: None,
            status: status.into(),
            terminal_reason: reason,
            generation_node_id: None,
            generation_root_id: None,
        });
        result.map(|output| {
            if output.is_error {
                artifacts.clear();
            }
            (output, artifacts)
        })
    }
}
