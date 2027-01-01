//! CLI 工具根请求准入。工具、Agent 轮次及后台交接继承同一个 Run。
use super::{AuthorizedTools, ToolContext, ToolError, ToolFile, ToolOutput, bridge, read};
use crate::{
    error::GatewayError,
    interaction_observation::{
        AdmissionFacts, IngressObserver, IngressStart, RejectedOutcome, RunEvent, RunOutcome,
        RunStart, scope,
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

use crate::proxy::{
    ingress::admission::{Admission, QuotaError},
    security::{AuthenticatedPrincipal, ClientCredential, Security},
};

/// 绑定一次项目 Key 验证结果，目录和上传结束复验不消耗调用额度。
pub struct CliToolKey<'a> {
    gateway: &'a crate::Gateway,
    auth: AuthenticatedPrincipal,
}

impl crate::Gateway {
    pub async fn authenticate_tool_key(
        &self,
        credential: &ClientCredential,
    ) -> Result<CliToolKey<'_>, GatewayError> {
        let auth = Security::new(self.storage.auth())
            .authenticated_principal(credential)
            .await?;
        Ok(CliToolKey {
            gateway: self,
            auth,
        })
    }
}

impl CliToolKey<'_> {
    pub fn context(&self) -> ToolContext {
        ToolContext::new(
            self.auth
                .principal
                .api_key_id()
                .expect("authenticated API key")
                .to_owned(),
        )
        .with_project_id(self.auth.project_id.clone())
    }

    /// 仅在作用域校验成功后执行一次；具体能力策略仍由各工具按 Key 校验。
    pub async fn admit(self) -> Result<(), ToolError> {
        let admission = Admission::new(self.auth, Default::default(), Default::default());
        admission
            .admit_http(self.gateway)
            .await
            .map_err(|error| match error {
                QuotaError::Window(error) => {
                    ToolError::new(error.code(), "Instance window unavailable")
                }
                QuotaError::Access(error) => quota_error(error),
            })
    }
}

fn quota_error(error: GatewayError) -> ToolError {
    let code = match error {
        GatewayError::ProjectSpendLimitReached => "project_spend_limit",
        GatewayError::UserSpendLimitReached => "user_spend_limit",
        GatewayError::ApiKeySpendLimitReached => "api_key_spend_limit",
        GatewayError::ProjectRpmExceeded { .. } => "project_rpm_limit",
        GatewayError::UserRpmExceeded { .. } => "user_rpm_limit",
        GatewayError::PrincipalRpmExceeded { .. } => "api_key_rpm_limit",
        _ => return unavailable(error.into()),
    };
    ToolError::new(code, error.message())
}

enum Action {
    Execute,
    ExistingRead,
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
    Ok(match &target {
        // 候选续页仍须经 cli_history 校验签发主体和完整位置；失败不得回退为新检索。
        ReadTarget::History(path) if path.cursor.is_some() => Action::Retrieve,
        ReadTarget::Skills(_) => Action::ExistingRead,
        ReadTarget::History(path) if path.question.is_none() => Action::ExistingRead,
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

/// 注册工具早于入口策略装配。目录与内置工具共享这份只能消费一次的待准入请求。
pub(super) struct CliAdmission {
    id: String,
    name: String,
    ingress: IngressObserver,
    window: Option<Arc<crate::instance_window::Window>>,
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
        context: &mut ToolContext,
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

        let mut new_execution = true;
        if files.is_none() {
            match classify(self, name, &arguments).await? {
                Action::ExistingRead => new_execution = false,
                Action::MissingFile => return Ok((read::file_error(), Vec::new())),
                Action::Retrieve => {
                    // 仍经目录和工具复验权限与数据归属；不生成新的执行或用量记录。
                    context.result_gateway = Some(Arc::new(self.gateway.background_clone()));
                    return self
                        .gateway
                        .tool_catalog_provider
                        .call_visible_tool(&self.gateway, name, arguments, context, &self.scope)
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
            let error = quota_error(error);
            ingress.reject(RejectedOutcome {
                stage: "admission".into(),
                code: error.code.into(),
                status_code: error.cli_status().as_u16(),
                failure: None,
            });
            return Err(error);
        }
        let (arguments, mut artifacts) = if let Some((files, source)) = files {
            self.attach_cli_files(name, arguments, files, source)
                .await?
        } else {
            (arguments, Vec::new())
        };
        let admission = Arc::new(parking_lot::Mutex::new(Some(CliAdmission {
            id,
            name: name.into(),
            ingress,
            window: new_execution.then(|| Arc::clone(&self.gateway.instance_window)),
        })));
        context.cli_admission = Some(Arc::clone(&admission));
        let result = if super::catalog::is_catalog_call(name) {
            context
                .run_cli_execution(arguments, |arguments| {
                    self.call_catalog(name, arguments, context)
                })
                .await
        } else {
            self.gateway
                .tool_catalog_provider
                .call_visible_tool(&self.gateway, name, arguments, context, &self.scope)
                .await
        };
        // 目录解析、分支权限或输入校验先行返回时，还没有真正执行工具。
        if let Some(pending) = admission.lock().take() {
            let (code, status) = match &result {
                Err(error) => (error.code, error.cli_status().as_u16()),
                Ok(output) => (
                    output.structured_content["error"]["code"]
                        .as_str()
                        .unwrap_or("read_failed"),
                    200,
                ),
            };
            pending.ingress.reject(RejectedOutcome {
                stage: "admission".into(),
                code: code.into(),
                status_code: status,
                failure: result.as_ref().err().and_then(|error| {
                    let message = match error.code {
                        "configuration_unavailable" => "Tool configuration is unavailable",
                        "turn_lookup_failed" | "cancelled" => &error.message,
                        _ => return None,
                    };
                    Some(crate::interaction_observation::FailureDiagnostic::platform(
                        code, message, status,
                    ))
                }),
            });
        }
        result.map(|output| {
            if output.is_error {
                artifacts.clear();
            }
            (output, artifacts)
        })
    }
}

impl ToolContext {
    pub(super) async fn run_cli_execution<F>(
        &self,
        arguments: Value,
        invoke: impl FnOnce(Value) -> F,
    ) -> Result<ToolOutput, ToolError>
    where
        F: Future<Output = Result<ToolOutput, ToolError>>,
    {
        let Some(admission) = &self.cli_admission else {
            // 非 CLI 根或已交付结果取回；沿用原来的执行上下文和权限。
            return invoke(arguments).await;
        };
        let CliAdmission {
            id,
            name,
            ingress,
            window,
        } = admission
            .lock()
            .take()
            .ok_or_else(|| ToolError::new("authorization_failed", "Tool admission already used"))?;
        if let Some(window) = window
            && let Err(error) = window.admit_http().await
        {
            ingress.reject(RejectedOutcome {
                stage: "admission".into(),
                code: error.code().into(),
                status_code: error.status(),
                failure: Some(error.diagnostic()),
            });
            return Err(ToolError::new(error.code(), error.to_string()));
        }
        let observer = ingress.admit(
            RunStart {
                id: id.clone(),
                principal: self.execution_principal().continuation_key(),
                api_key_id: None,
                api_key_name: None,
                route_id: name.clone(),
                model_display_name: Some(name.clone()),
                ingress_protocol: "cli".into(),
            },
            AdmissionFacts {
                client_request: Arc::new(read::ReadTool::observation_request(&name, &arguments)),
                has_new_user: true,
                has_matching_pending_tool_result: false,
                generation_root_id: None,
                generation_parent_id: None,
            },
        );
        observer.record(RunEvent::PlatformToolStarted {
            model_turn_id: id.clone(),
            tool_id: id.clone(),
            name,
            input: Some(arguments.clone()),
        });
        let started = Instant::now();
        let observed = scope::scope(Some(observer.clone()), invoke(arguments));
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
        result
    }
}
