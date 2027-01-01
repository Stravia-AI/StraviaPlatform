//! 按当前项目投影读取能力，文件、报告、网页与任务结果仍须验证归属和原读取权。
mod history;
mod search;
use super::*;
use crate::{
    interaction_observation::PlatformToolDiagnostics, policy::PolicyCapability,
    storage::traits::ProjectAccessRecord, tool_execution::TaskOrigin,
    web_access::PublicReadFetchPolicyDecision,
};

pub(super) const DESCRIPTION: &str = "Read public HTTP(S) webpages as Markdown or text. Use path with optional :raw or line ranges (:N, :N-M, :N+K, :-K; comma-separated). Append / after bare host:port. Reuse read_path for ranges or pass next_path unchanged for the next page.";

fn denied() -> ToolError {
    ToolError::new("authorization_failed", "Reading is not allowed")
}

fn unavailable(error: anyhow::Error) -> ToolError {
    tracing::warn!(%error, "failed to resolve project read access");
    ToolError::new(
        "configuration_unavailable",
        "Project configuration is unavailable",
    )
}

fn lookup_failure(error: TurnLookupError) -> Result<ToolOutput, ToolError> {
    match error {
        TurnLookupError::Cancelled => Err(ToolError::new("cancelled", error.to_string())),
        TurnLookupError::Failed => Err(ToolError::new("turn_lookup_failed", error.to_string())),
        TurnLookupError::MediaDisabled => Err(denied()),
        TurnLookupError::Invalid | TurnLookupError::Unavailable | TurnLookupError::NotMedia => {
            Ok(ToolOutput::execution_error(json!({"error":{
                "code":"read_failed", "message":"Turn unavailable"
            }})))
        }
    }
}

fn page_error() -> Value {
    json!({"error":{"code":"read_failed", "message":"Webpage or saved page is unavailable"}})
}

fn invalid() -> ToolError {
    ToolError::new("invalid_input", "Invalid read request")
}

// 仅发起新搜索时需要检查模型路由；取回已交付内容只复验项目的能力开关。
enum WebAccess {
    Fetch,
    Search,
    Result,
}

impl ReadTool {
    async fn cli_policy_allows(
        &self,
        user: &str,
        project: &str,
        capability: PolicyCapability,
    ) -> Result<bool, ToolError> {
        match self
            .gateway
            .policy_resolver
            .resolve_cli(user, project, capability)
            .await
        {
            Ok(policy) => Ok(policy.allows_capability(capability)),
            Err(error) if error.status_code().is_server_error() => Err(unavailable(
                anyhow::anyhow!("CLI policy service unavailable"),
            )),
            Err(_) => Ok(false),
        }
    }

    async fn check_cli_media(
        &self,
        principal: &Principal,
        scope: ReadExposureScope,
        kind: MediaKind,
    ) -> Result<(), ToolError> {
        require_media_scope(scope, kind).map_err(|_| denied())?;
        let (user, id) = principal.cli_identity().ok_or_else(denied)?;
        let failed = || {
            unavailable(anyhow::anyhow!(
                "Media Understanding configuration unavailable"
            ))
        };
        let project = crate::proxy::security::Security::new(self.gateway.storage.auth())
            .cli_project(id)
            .await
            .map_err(|error| {
                if error.http_status().is_server_error() {
                    failed()
                } else {
                    denied()
                }
            })?;
        if !crate::media::cli_media_available(&self.gateway, &project, kind)
            .await
            .map_err(|_| failed())?
            || !self
                .cli_policy_allows(user, id, PolicyCapability::MediaUnderstanding)
                .await?
        {
            return Err(denied());
        }
        Ok(())
    }

    async fn cli_web_scope(
        &self,
        user_id: &str,
        project_id: &str,
        access: WebAccess,
    ) -> Result<(ProjectAccessRecord, ReadExposureScope), ToolError> {
        let project = self
            .gateway
            .storage
            .auth()
            .ok_or_else(denied)?
            .find_project_by_id(project_id)
            .await
            .map_err(unavailable)?
            .ok_or_else(denied)?;
        if !self
            .cli_policy_allows(user_id, project_id, PolicyCapability::WebSearch)
            .await?
        {
            return Ok((project, ReadExposureScope::NONE));
        }
        let (fetch, config) = self
            .gateway
            .effective_project_config()
            .cli_web_access(&project, !matches!(access, WebAccess::Fetch))
            .await
            .map_err(unavailable)?;
        let query = match config {
            Some(_) if matches!(access, WebAccess::Result) => true,
            Some(config) if project.is_enabled => self.cli_search_enabled(&config).await,
            _ => false,
        };
        Ok((
            project,
            ReadExposureScope::branches(query, fetch, false, false),
        ))
    }

    // 查询只验证结果读取权；项目停用、预算不足或模型暂时不可用不撤销已交付的结果。
    pub(super) async fn authorize_task_result(
        &self,
        principal: &Principal,
        origin: Option<TaskOrigin>,
        context: Option<&ToolContext>,
    ) -> Result<(), ToolError> {
        let Some(origin) = origin else { return Ok(()) };
        let (user, project) = principal.cli_identity().ok_or_else(denied)?;
        let capability = match origin {
            TaskOrigin::Catalog { scope, name } => {
                let context = context.ok_or_else(denied)?;
                let gateway = context.result_gateway.as_ref().ok_or_else(denied)?;
                let mut owner = context.clone();
                owner.result_only = true;
                let catalog = gateway
                    .authorize_tools(owner, &scope)
                    .await
                    .map_err(|error| match error {
                        crate::public_tools::ToolAccessError::Internal(_) => {
                            unavailable(anyhow::anyhow!("Host tool authorization unavailable"))
                        }
                        crate::public_tools::ToolAccessError::NotFound(_)
                        | crate::public_tools::ToolAccessError::Forbidden { .. } => denied(),
                    })?;
                return catalog
                    .list()
                    .await?
                    .iter()
                    .any(|tool| tool.exposed_name == name)
                    .then_some(())
                    .ok_or_else(denied);
            }
            TaskOrigin::Generate(kind) => {
                let config = self
                    .gateway
                    .effective_project_config()
                    .resolve_media_generation(project)
                    .await
                    .map_err(|error| unavailable(error.into()))?;
                if !config.enabled(kind) {
                    return Err(denied());
                }
                PolicyCapability::MediaGeneration
            }
            TaskOrigin::Read(text::Origin::Owned | text::Origin::Document) => return Ok(()),
            TaskOrigin::Read(
                origin @ (text::Origin::Fetch | text::Origin::Query | text::Origin::SearchSource),
            ) => {
                if !matches!(origin, text::Origin::Fetch)
                    && context.is_some_and(|ctx| !ctx.read_scope.query())
                {
                    return Err(denied());
                }
                let (_, scope) = self.cli_web_scope(user, project, WebAccess::Result).await?;
                return origin.allowed(scope).then_some(()).ok_or_else(denied);
            }
            TaskOrigin::Read(text::Origin::Media(kind)) => {
                let config = self
                    .gateway
                    .effective_project_config()
                    .resolve_media_understanding_for_principal(
                        principal,
                        &stravia_runtime_contract::agent::AgentDefinitionId::new(
                            kind.definition_id(),
                        ),
                    )
                    .await
                    .map_err(unavailable)?;
                if !config.is_some_and(|config| config.enabled) {
                    return Err(denied());
                }
                PolicyCapability::MediaUnderstanding
            }
        };
        if !self.cli_policy_allows(user, project, capability).await? {
            return Err(denied());
        }
        Ok(())
    }

    pub(super) async fn cli_available(&self, project_id: &str) -> Result<bool, ToolError> {
        Ok(self
            .gateway
            .storage
            .auth()
            .ok_or_else(denied)?
            .find_project_by_id(project_id)
            .await
            .map_err(unavailable)?
            .is_some())
    }

    pub(super) async fn cli_metadata(
        &self,
        context: &ToolContext,
    ) -> Result<crate::public_tools::ResolvedTool, ToolError> {
        let principal = context.execution_principal();
        let (user_id, project_id) = principal.cli_identity().ok_or_else(denied)?;
        let access = if context.read_scope.query() {
            WebAccess::Search
        } else {
            WebAccess::Fetch
        };
        let (project, scope) = self.cli_web_scope(user_id, project_id, access).await?;
        let mut scope = scope.intersection(context.read_scope);
        if context.cli_history && project.is_enabled {
            scope = scope.with_history();
        }
        let mut description = String::from(
            "Read private stravia://artifacts/<id> or send an explicit file in /path. Text and Office documents support line ranges (:N, :N-M, :N+K, :-K), read_path and next_path. Use :raw for text or :download for the original file without model calls.",
        );
        let image = self.media_available(&principal, MediaKind::Image).await;
        let audio = self.media_available(&principal, MediaKind::Audio).await;
        if image {
            description.push(' ');
            description.push_str(IMAGE_DESCRIPTION);
        }
        if audio {
            description.push(' ');
            description.push_str(AUDIO_DESCRIPTION);
        }
        if image || audio {
            description.push_str(" Use body.question for a question or follow up via stravia://turns/<id> with body.question and optional body.attachments of the same modality.");
        }
        for (visible, section) in [
            (scope.fetch(), DESCRIPTION),
            (scope.query(), QUERY_DESCRIPTION),
            (
                scope.query() && scope.fetch(),
                "Read a cited page with report.sources[].path (stravia://turns/<turn-id>/sources/<n>).",
            ),
            (scope.history(), HISTORY_DESCRIPTION),
            (
                context.read_scope.skills()
                    && project.is_enabled
                    && self
                        .skills_available(&principal, context.skill_access())
                        .await,
                SKILLS_DESCRIPTION,
            ),
            (!context.task_queries_disabled, tasks::DESCRIPTION),
        ] {
            if visible {
                description.push('\n');
                description.push_str(section);
            }
        }
        let mut schema = input_schema();
        // question 也用于媒体追问，不能用该字段或描述文案推断当前用户能否回看对话。
        if scope.history() {
            schema["properties"]["path"]["x-stravia-roots"]["history"] =
                json!(stravia_web_access_contract::read_path::HISTORY_ROOT);
        }
        let mut fields = json!({});
        if !context.task_queries_disabled {
            fields["wait"] = json!({"type":"integer","minimum":0,"description":"Seconds to wait for an existing tool execution only."});
        }
        if image || audio || scope.query() || scope.history() {
            fields["question"] = json!({"type":"string"});
        }
        if image || audio {
            fields["attachments"] = json!({"type":"array","items":{"type":"string"}});
        }
        if scope.query() {
            schema["properties"]["path"]["x-stravia-roots"]["search"] =
                json!(stravia_web_access_contract::read_path::SEARCH_PATH);
            fields["allowed_domains"] = json!({"type":"array", "items":{"type":"string"},
                "maxItems":stravia_web_access_contract::read_path::MAX_ALLOWED_DOMAINS});
        }
        schema["properties"]["body"] =
            json!({"type":["object", "null"], "properties":fields, "additionalProperties":false});
        Ok(crate::public_tools::ResolvedTool {
            timeout_hint_secs: None,
            exposed_name: TOOL_NAME.into(),
            description: Some(description),
            input_schema: schema,
            output_schema: None,
        })
    }

    pub(super) async fn call_cli(
        &self,
        user_id: &str,
        arguments: Value,
        context: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let input = decode_read_input_ref(&arguments).map_err(|_| invalid())?;
        let resource = match parse_read_input(&input).map_err(|_| invalid())? {
            ReadTarget::ToolExecution(_) if context.task_queries_disabled => return Err(denied()),
            ReadTarget::ToolExecution(task) => return self.query_cli_task(task, context).await,
            ReadTarget::Skills(_) => {
                let mut reader = self.clone();
                reader.oauth_skill_access = context.oauth_skill_access.clone();
                return reader.cli_platform_read(arguments, context).await;
            }
            ReadTarget::History(path) => {
                if !context.cli_history {
                    return Err(ToolError::new(
                        "authorization_failed",
                        "History access denied",
                    ));
                }
                return context
                    .run_cli_execution(arguments, |_| self.cli_history(context, path))
                    .await;
            }
            ReadTarget::Search(_) => return self.cli_search(arguments, context, None).await,
            ReadTarget::SearchSource(source) => {
                return self.cli_search(arguments, context, Some(source)).await;
            }
            ReadTarget::Resource(resource) => resource,
            ReadTarget::Continuation(continuation)
                if continuation.allowed_domains.is_none()
                    && continuation
                        .attachments
                        .iter()
                        .all(|path| ArtifactId::from_reference(path).is_ok()) =>
            {
                let cancellation = context
                    .execution()
                    .map(|(token, _)| token)
                    .or_else(|| context.request_cancellation())
                    .unwrap_or_default();
                let principal = context.execution_principal();
                match self
                    .continuation_kind(&continuation.turn_path, &principal, &cancellation)
                    .await
                {
                    Ok(TurnNodeKind::WebSearch) => {
                        if !continuation.attachments.is_empty() {
                            return Err(invalid());
                        }
                        return self.cli_search(arguments, context, None).await;
                    }
                    Ok(TurnNodeKind::Agent) => {
                        let kind = match self
                            .media_parent(&continuation.turn_path, &principal, &cancellation)
                            .await
                        {
                            Ok((_, kind)) => kind,
                            Err(error) => return lookup_failure(error),
                        };
                        match before_execution(
                            &cancellation,
                            self.check_cli_media(&principal, context.read_scope, kind),
                        )
                        .await
                        {
                            Ok(Ok(())) => return self.cli_platform_read(arguments, context).await,
                            Ok(Err(error)) => return Err(error),
                            Err(_) => return lookup_failure(TurnLookupError::Cancelled),
                        }
                    }
                    Ok(TurnNodeKind::Response) => {
                        return lookup_failure(TurnLookupError::Unavailable);
                    }
                    Err(error) => return lookup_failure(error),
                }
            }
            _ => return Err(invalid()),
        };
        if let Ok(id) = ArtifactId::from_reference(&resource.url) {
            let owner = context.execution_principal();
            let store = self.gateway.artifact_store().ok_or_else(denied)?;
            match store.inspect_metadata(&owner, &id).await {
                Ok(Some(file)) if file.mime_type == text::SNAPSHOT_MIME => {
                    return self
                        .cli_snapshot(context, &owner, id, resource.options)
                        .await;
                }
                Ok(_) => return self.cli_platform_read(arguments, context).await,
                Err(_) => return Ok(file_error()),
            }
        }
        if arguments.get("body").is_some() || resource.options.download {
            return Err(invalid());
        }
        let (project, scope) = self
            .cli_web_scope(user_id, &context.project_id, WebAccess::Fetch)
            .await?;
        if !project.is_enabled || !scope.fetch() {
            return Err(denied());
        }
        self.cli_fetch_policy(&resource.url, user_id, context)
            .await?;
        self.cli_platform_read(arguments, context).await
    }

    async fn cli_fetch_policy(
        &self,
        url: &str,
        user_id: &str,
        context: &ToolContext,
    ) -> Result<(), ToolError> {
        if !context.read_scope.fetch() {
            return Err(denied());
        }
        if let Some(hook) = self.gateway.public_read_fetch_policy_hook() {
            match hook.evaluate_cli(url, user_id, &context.project_id).await {
                PublicReadFetchPolicyDecision::Stage1Only { .. }
                | PublicReadFetchPolicyDecision::DefaultAutoEscalate { .. } => {}
                PublicReadFetchPolicyDecision::DirectStage2 { .. }
                | PublicReadFetchPolicyDecision::FailClosed { .. } => return Err(denied()),
            }
        }
        Ok(())
    }

    async fn cli_platform_read(
        &self,
        arguments: Value,
        context: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        crate::public_tools::bridge::call_platform_tool(
            &self.gateway,
            self,
            arguments,
            context,
            PUBLIC_BOUNDED_TOOL_EXECUTION_LIMIT,
            "read_failed",
        )
        .await
    }

    async fn cli_snapshot(
        &self,
        context: &ToolContext,
        owner: &Principal,
        id: ArtifactId,
        options: ReadOptions,
    ) -> Result<ToolOutput, ToolError> {
        if options.question.is_some() {
            return Err(invalid());
        }
        let store = self.gateway.artifact_store().ok_or_else(denied)?;
        let Ok(reader) = store.open(owner, &id).await else {
            return Ok(file_error());
        };
        let Ok(snapshot) = text::Snapshot::open(reader, ReadExposureScope::FULL).await else {
            return Ok(file_error());
        };
        let origin = snapshot.origin();
        if !origin.allowed(context.read_scope) {
            return Err(denied());
        }
        self.authorize_task_result(owner, Some(TaskOrigin::Read(origin)), Some(context))
            .await?;
        let ttl = self
            .gateway
            .load_retention_window()
            .await
            .map_err(unavailable)?;
        if store.extend_retention(owner, &id, ttl).await.is_err() {
            return Ok(file_error());
        }
        let cancellation = context
            .execution()
            .map(|(token, _)| token)
            .unwrap_or_default();
        let value = self
            .snapshot_output(snapshot, &options, owner, &cancellation)
            .await
            .and_then(|page| crate::hook::tool::blocks_to_value(page.content));
        Ok(match value {
            Ok((value, _)) => ToolOutput::success(value),
            Err(_) => file_error(),
        })
    }

    // 只处理公开入口已授权的网页，不把来源 URL 重新解析为私有快照。
    pub(super) async fn execute_cli_fetch(
        &self,
        url: String,
        origin: text::Origin,
        options: ReadOptions,
        context: ToolExecutionContext,
    ) -> Result<PlatformToolOutput, PlatformToolError> {
        require(
            origin.allowed(context.read_scope),
            "Webpage reading is not allowed",
        )?;
        Ok(match self.cli_fetch(url, origin, options, context).await {
            Ok(page) => PlatformToolOutput::ok(page).with_metadata(RESULT_ORIGIN, json!(origin)),
            Err(_) => PlatformToolOutput::error(page_error()),
        })
    }

    async fn cli_fetch(
        &self,
        url: String,
        origin: text::Origin,
        options: ReadOptions,
        context: ToolExecutionContext,
    ) -> Result<Value, PlatformToolError> {
        let store = self
            .gateway
            .artifact_store()
            .ok_or_else(|| PlatformToolError::new("Artifact storage is unavailable"))?;
        let proxy = self
            .gateway
            .web_access()
            .resolve_fetch_proxy()
            .await
            .map_err(PlatformToolError::new)?;
        let page = self
            .public_fetcher
            .fetch_stage1(&url, &context.cancellation, !options.raw, proxy.as_ref())
            .await
            .map_err(|error| PlatformToolError::new(error.to_string()))?;
        crate::tool_execution::record_platform_tool_diagnostics(PlatformToolDiagnostics {
            execution_location: Some("platform_local".into()),
            worker_id: None,
            web_provider_id: None,
            fetch_stage: Some("stage1_builtin_http".into()),
            fallback_reason: None,
            attempts: Some(page.attempts),
            transferred_bytes: Some(page.transferred_bytes),
            extension_metadata: None,
        });
        require((200..300).contains(&page.status), "Webpage unavailable")?;
        let base = url::Url::parse(&page.final_url).ok();
        let text = convert_read_bytes(&page.body, &page.content_type, base.as_ref(), options.raw)
            .map_err(|error| PlatformToolError::new(error.to_string()))?;
        text::create(
            store.as_ref(),
            &context.principal,
            retention(&self.gateway).await?,
            text,
            origin,
            Some(page.final_url),
            &options,
        )
        .await
    }
}
