use super::*;
use crate::{project::ProjectLifecycleHook, resource_lifecycle::ResourceLifecycleHook};
use stravia_runtime_contract::ResourceBlocker;
use stravia_worker::{MaintenanceSweepHook, WorkerDeleteGuard};

pub(super) struct Fanout<T: ?Sized>(pub(super) Vec<Arc<T>>);

impl<T: ?Sized + Sync> Fanout<T> {
    // 保持订阅顺序。逐项记录失败，全部执行后再把首个错误交还调用方；
    // 删除预检不能把查询失败视为无阻塞，历史清理也需要向调用方报告部分失败。
    async fn dispatch<'a, R>(
        &'a self,
        operation: &'static str,
        call: impl Fn(&'a T) -> futures::future::BoxFuture<'a, anyhow::Result<R>>,
    ) -> anyhow::Result<Vec<R>> {
        let mut results = Vec::with_capacity(self.0.len());
        let mut failure = None;
        for (index, hook) in self.0.iter().enumerate() {
            match call(hook).await {
                Ok(value) => results.push(value),
                Err(error) => {
                    tracing::warn!(operation, index, %error, "gateway extension hook failed");
                    failure.get_or_insert(error);
                }
            }
        }
        failure.map_or(Ok(results), Err)
    }
}

#[async_trait::async_trait]
impl ProjectLifecycleHook for Fanout<dyn ProjectLifecycleHook> {
    async fn before_delete_project(&self, id: &str) -> anyhow::Result<Vec<ResourceBlocker>> {
        self.dispatch("before_delete_project", |hook| {
            hook.before_delete_project(id)
        })
        .await
        .map(|groups| groups.into_iter().flatten().collect())
    }

    async fn on_project_deleted(&self, id: &str) -> anyhow::Result<()> {
        self.dispatch("on_project_deleted", |hook| hook.on_project_deleted(id))
            .await
            .map(drop)
    }
}

#[async_trait::async_trait]
impl WorkerDeleteGuard for Fanout<dyn WorkerDeleteGuard> {
    async fn check_delete(&self, id: &str) -> anyhow::Result<Vec<ResourceBlocker>> {
        self.dispatch("check_delete", |guard| guard.check_delete(id))
            .await
            .map(|groups| groups.into_iter().flatten().collect())
    }
}

#[async_trait::async_trait]
impl ResourceLifecycleHook for Fanout<dyn ResourceLifecycleHook> {
    async fn key_disabled(&self, id: &str) -> anyhow::Result<()> {
        self.dispatch("key_disabled", |hook| hook.key_disabled(id))
            .await
            .map(drop)
    }
    async fn key_deleted(&self, id: &str) -> anyhow::Result<()> {
        self.dispatch("key_deleted", |hook| hook.key_deleted(id))
            .await
            .map(drop)
    }
    async fn history_released(&self) -> anyhow::Result<()> {
        self.dispatch("history_released", |hook| hook.history_released())
            .await
            .map(drop)
    }
}

#[async_trait::async_trait]
impl MaintenanceSweepHook for Fanout<dyn MaintenanceSweepHook> {
    async fn sweep_short_lived(&self, now: i64) -> anyhow::Result<()> {
        self.dispatch("sweep_short_lived", |hook| hook.sweep_short_lived(now))
            .await
            .map(drop)
    }
    async fn sweep_retention(&self, now: i64, retention: Duration) -> anyhow::Result<()> {
        self.dispatch("sweep_retention", |hook| {
            hook.sweep_retention(now, retention)
        })
        .await
        .map(drop)
    }
}

#[cfg(test)]
mod tests;

/// 装配宿主叶工具、内置 Agent 和公开目录。先固定 Agent 工具版本，确保公开复合工具不能递归进入 Agent。
/// 注册冲突、无效定义和存储失败均阻止启动。
pub async fn configure_gateway_extensions(
    gateway: &mut Gateway,
    mut hooks: Vec<Arc<dyn Hook>>,
    mut tools: Vec<Arc<dyn PlatformTool>>,
    dynamic_tool_loaders: Vec<Arc<dyn crate::hook::DynamicPlatformToolLoader>>,
    mut public_tools: Vec<Arc<dyn PublicTool>>,
    mut agent_definitions: Vec<stravia_runtime_contract::agent::AgentDefinitionSpec>,
) -> anyhow::Result<()> {
    agent_definitions.push(stravia_media::media_definition());
    agent_definitions.push(stravia_media::audio_definition());
    gateway
        .agent_definitions
        .synchronize(agent_definitions)
        .await?;
    #[cfg(feature = "test-support")]
    if let Some(model_id) = &gateway.config.test_cli_accounting {
        gateway
            .agent_definitions
            .patch_config(
                &stravia_runtime_contract::agent::AgentDefinitionId::new("accounting"),
                stravia_runtime_contract::agent::AgentDefinitionConfig {
                    enabled: true,
                    model_id: Some(model_id.clone()),
                    thinking_level: None,
                },
            )
            .await?;
    }
    let web_platform_tools = web_access::internal_platform_tools(gateway);
    let mut runner_tools: Vec<Arc<dyn agent::AgentTool>> = tools
        .iter()
        .map(|tool| {
            Arc::new(agent::PlatformToolAgentAdapter::new(Arc::clone(tool), 1))
                as Arc<dyn agent::AgentTool>
        })
        .collect();
    for tool in &web_platform_tools {
        runner_tools.push(Arc::new(agent::PlatformToolAgentAdapter::with_id(
            Arc::clone(tool),
            stravia_runtime_contract::agent::VersionedToolId {
                id: tool.id().as_str().to_owned(),
                version: 1,
            },
        )));
    }
    for tool in &public_tools {
        if tool.supports_cli() && tool.name().starts_with("agent_") {
            anyhow::bail!("agent_ is reserved for public Agent Definitions");
        }
        runner_tools.push(Arc::new(agent::PublicToolAgentAdapter::new(
            Arc::clone(tool),
            1,
        )));
    }
    let model = Arc::clone(&gateway.model_turn);
    let mut runner = agent::AgentRunner::new(
        gateway.agent_definitions.clone(),
        model,
        runner_tools,
        Arc::clone(&gateway.turn_chains),
    )?
    .with_hook_runtime(gateway.hook_runtime.clone())
    .with_atomic_state_store(
        gateway.storage.vendor_plugins().clone(),
        gateway.storage.prompt_admissions(),
    )
    .with_tool_authorizer(Arc::new(GatewayAgentToolAuthorizer {
        storage: Arc::clone(&gateway.storage),
    }))
    .with_definition_config_resolver(Arc::new(
        crate::project_features::GatewayAgentDefinitionConfigResolver(gateway.background_clone()),
    ))
    .with_artifact_store(gateway.artifact_store.clone())
    .with_run_lifecycles(vec![Arc::new(WebAccessAgentRunLifecycle {
        service: gateway.web_access(),
    })])
    .with_capability_model_authorization(
        stravia_runtime_contract::agent::AgentDefinitionId::new(stravia_media::MEDIA_DEFINITION_ID),
        stravia_media::MEDIA_DEFINITION_REVISION,
        agent::CapabilityModelAuthorization::MediaUnderstanding,
    )
    .with_capability_model_authorization(
        stravia_runtime_contract::agent::AgentDefinitionId::new(stravia_media::AUDIO_DEFINITION_ID),
        stravia_media::AUDIO_DEFINITION_REVISION,
        agent::CapabilityModelAuthorization::MediaUnderstanding,
    );
    if let Some(store) = gateway.media_derivatives.as_ref() {
        runner = runner
            .with_output_validator(
                stravia_runtime_contract::agent::AgentDefinitionId::new(
                    stravia_media::MEDIA_DEFINITION_ID,
                ),
                stravia_media::MEDIA_DEFINITION_REVISION,
                Arc::new(stravia_media::MediaReportValidator::new(Arc::clone(store))),
            )
            .with_output_validator(
                stravia_runtime_contract::agent::AgentDefinitionId::new(
                    stravia_media::AUDIO_DEFINITION_ID,
                ),
                stravia_media::AUDIO_DEFINITION_REVISION,
                Arc::new(
                    stravia_media::MediaReportValidator::new(Arc::clone(store))
                        .with_audio_transcripts(Arc::new(
                            media::stt_bridge::GatewayAudioTranscriptEvidenceHost(
                                gateway.background_clone(),
                            ),
                        )),
                ),
            );
    }
    if let Some(store) = gateway.media_derivatives.as_ref() {
        *gateway.media_understanding.write().await = Some(
            stravia_media::MediaUnderstandingService::new(
                Arc::new(media::AgentHost(runner.clone())),
                Arc::clone(store),
            )
            .with_stt_bridge(Arc::new(media::stt_bridge::GatewayAudioSttBridgeHost(
                gateway.background_clone(),
            ))),
        );
    }
    let definitions = gateway.agent_definitions.list().await;
    for record in &definitions {
        runner.validate_definition_tools(&record.spec)?;
    }
    let public_definitions = gateway.agent_definitions.list_public().await;
    if !public_definitions.is_empty() {
        hooks.push(Arc::new(agent::AgentDefinitionHook::new(
            gateway.agent_definitions.clone(),
        )));
    }
    for record in public_definitions {
        tools.push(Arc::new(agent::AgentCallPlatformTool::new(
            record.spec.id.clone(),
            record.spec.slug.as_str(),
            record.spec.description.clone(),
            runner.clone(),
        )));
        public_tools.push(Arc::new(agent::AgentCallPublicTool::new(
            record.spec.id,
            record.spec.slug.as_str(),
            record.spec.description,
            runner.clone(),
            gateway.clone(),
        )));
    }
    let search_runner = stravia_web_search::WebSearchRunner::new(
        Arc::new(web_search::host::ProjectWebSearchConfigStore(
            gateway.background_clone(),
        )),
        Arc::clone(&gateway.turn_chains),
        Arc::new(stravia_web_search::ExternalSearchBackend::new(Arc::new(
            web_search::host::SearchHost(gateway.clone()),
        ))),
        Arc::new(GatewayWebSearchAuthorizer {
            gateway: gateway.clone(),
        }),
    );
    *gateway.web_search_runner_state.write().await = Some(search_runner);
    if tools
        .iter()
        .any(|tool| tool.external_name() == crate::media_generation::platform::TOOL_NAME)
    {
        anyhow::bail!("StraviaGenerate is reserved for the built-in media generation tool");
    }
    let generate = crate::media_generation::platform::GenerateTool::new(gateway);
    hooks.push(crate::media_generation::platform::hook(generate.clone()));
    tools.push(Arc::new(generate.clone()));
    public_tools.push(Arc::new(generate));
    let (hook_runtime, read_tool) =
        hook_runtime_with_web_search(gateway, hooks, tools, dynamic_tool_loaders)?;
    gateway.hook_runtime = hook_runtime;
    public_tools.push(Arc::new(read_tool));
    gateway.public_tool_registry = PublicToolRegistry::new(public_tools)?;
    Ok(())
}
struct GatewayWebSearchAuthorizer {
    gateway: Gateway,
}

fn web_search_authorization_error() -> stravia_web_search::WebSearchError {
    stravia_web_search::WebSearchError::new(
        "authorization_failed",
        "Web Search authorization failed",
    )
}

#[async_trait::async_trait]
impl stravia_web_search::SearchRunAuthorizer for GatewayWebSearchAuthorizer {
    async fn authorize(
        &self,
        principal: &stravia_runtime_contract::Principal,
        binding: &stravia_web_search::ResolvedWebSearchBackend,
    ) -> Result<(), stravia_web_search::WebSearchError> {
        self.gateway
            .authorize_capability(principal, crate::policy::PolicyCapability::WebSearch)
            .await
            .map_err(|_| web_search_authorization_error())?;
        let stravia_web_search::ResolvedWebSearchBackend::External { route_id } = binding;
        let route = self.gateway.storage.routes().get(route_id).await;
        // 能力准入由固定版本的 Vendor 操作负责；兼容更新后的能力变化不能撤销旧调用。
        // Principal 权限与 Route 启用状态仍在执行期间持续重验。
        route
            .map_err(|_| web_search_authorization_error())?
            .filter(|route| route.is_enabled)
            .ok_or_else(web_search_authorization_error)?;
        Ok(())
    }
}

struct GatewayAgentToolAuthorizer {
    storage: storage::DynStorage,
}

fn agent_tool_authorization_error() -> stravia_runtime_contract::agent::AgentRunError {
    stravia_runtime_contract::agent::AgentRunError::new(
        "tool_authorization_failed",
        "Agent Tool authorization failed",
    )
}

#[async_trait::async_trait]
impl agent::AgentToolAuthorizer for GatewayAgentToolAuthorizer {
    async fn authorize(
        &self,
        principal: &stravia_runtime_contract::Principal,
        definition_id: &stravia_runtime_contract::agent::AgentDefinitionId,
        model_id: &str,
    ) -> Result<(), stravia_runtime_contract::agent::AgentRunError> {
        let model = self
            .storage
            .routes()
            .list_active()
            .await
            .map_err(|_| agent_tool_authorization_error())?
            .into_iter()
            .find(|route| route.id == model_id)
            .ok_or_else(agent_tool_authorization_error)?;
        let security = crate::proxy::security::Security::new(self.storage.auth());
        let capability_owned = definition_id.as_str() == stravia_media::MEDIA_DEFINITION_ID
            || definition_id.as_str() == stravia_media::AUDIO_DEFINITION_ID;
        if capability_owned {
            security.authorize_principal_capability(principal).await
        } else {
            security.authorize_principal_model(principal, &model).await
        }
        .map_err(|_| agent_tool_authorization_error())?;
        Ok(())
    }
}

struct WebAccessAgentRunLifecycle {
    service: web_access::WebAccessService,
}

struct WebAccessAgentRunGuard {
    service: web_access::WebAccessService,
    run_id: String,
}

impl agent::AgentRunGuard for WebAccessAgentRunGuard {}

impl Drop for WebAccessAgentRunGuard {
    fn drop(&mut self) {
        self.service.release_run_snapshot(&self.run_id);
    }
}

#[async_trait::async_trait]
impl agent::AgentRunLifecycle for WebAccessAgentRunLifecycle {
    async fn start(
        &self,
        principal: &stravia_runtime_contract::Principal,
        run_id: &stravia_runtime_contract::agent::AgentTurnId,
    ) -> Result<Box<dyn agent::AgentRunGuard>, stravia_runtime_contract::agent::AgentRunError> {
        // Key 专属的 Web Provider 快照不会授予 CLI；CLI 工具使用其项目能力。
        if let Some(key) = principal.api_key_id() {
            self.service
                .capture_run_snapshot(run_id.as_str(), key)
                .await
                .map_err(|error| {
                    stravia_runtime_contract::agent::AgentRunError::new(
                        "web_access_unavailable",
                        error.to_string(),
                    )
                })?;
        }
        Ok(Box::new(WebAccessAgentRunGuard {
            service: self.service.clone(),
            run_id: run_id.as_str().to_owned(),
        }))
    }
}

fn hook_runtime_with_web_search(
    gateway: &Gateway,
    mut hooks: Vec<Arc<dyn Hook>>,
    mut tools: Vec<Arc<dyn PlatformTool>>,
    dynamic_tool_loaders: Vec<Arc<dyn crate::hook::DynamicPlatformToolLoader>>,
) -> anyhow::Result<(HookRuntime, crate::public_tools::read::ReadTool)> {
    if tools
        .iter()
        .any(|tool| tool.external_name() == crate::public_tools::read::TOOL_NAME)
    {
        anyhow::bail!("StraviaRead is reserved for the built-in read tool");
    }
    hooks.push(stravia_web_search::web_search_hook(Arc::new(
        web_search::host::SearchHost(gateway.clone()),
    )));
    hooks.push(media::planning_hook(gateway));
    let read_tool = crate::public_tools::read::ReadTool::new(gateway);
    tools.push(Arc::new(read_tool.clone()));
    hooks.push(Arc::new(crate::public_tools::read::ReadPlanningHook {
        tool: read_tool.clone(),
    }));

    let mut hook_ids = std::collections::HashSet::new();
    for hook in &hooks {
        let descriptor = hook.descriptor();
        if descriptor.id.as_str().trim().is_empty() {
            anyhow::bail!("hook id cannot be empty");
        }
        if !hook_ids.insert(descriptor.id.as_str().to_string()) {
            anyhow::bail!("duplicate hook id: {}", descriptor.id);
        }
    }
    let tool_registry = PlatformToolRegistry::new(tools).map_err(anyhow::Error::new)?;
    let runtime = HookRuntime::with_tools(hooks, tool_registry)
        .with_dynamic_tool_loaders(dynamic_tool_loaders);
    Ok((runtime, read_tool))
}
