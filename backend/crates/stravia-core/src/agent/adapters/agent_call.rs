use super::*;

const MAX_AGENT_CALL_PROMPT_BYTES: usize = 1024 * 1024;
const MAX_AGENT_CALL_TURN_ID_BYTES: usize = 128;
const MAX_AGENT_CALL_ARTIFACT_ID_BYTES: usize = 128;
const MAX_AGENT_CALL_ARTIFACTS: usize = 16;
const MAX_AGENT_CALL_INPUT_BYTES: usize = MAX_AGENT_CALL_PROMPT_BYTES;

pub(crate) struct AgentCallPlatformTool {
    definition_id: AgentDefinitionId,
    internal_id: ToolId,
    external_name: String,
    description: String,
    runner: AgentRunner,
}

impl AgentCallPlatformTool {
    pub(crate) fn new(
        definition_id: AgentDefinitionId,
        slug: &str,
        description: String,
        runner: AgentRunner,
    ) -> Self {
        Self {
            internal_id: ToolId::new(format!("agent-definition:{}", definition_id.as_str())),
            external_name: format!("agent_{slug}"),
            definition_id,
            description,
            runner,
        }
    }
}

#[async_trait]
impl PlatformTool for AgentCallPlatformTool {
    fn id(&self) -> ToolId {
        self.internal_id.clone()
    }

    fn external_name(&self) -> &str {
        &self.external_name
    }

    fn description(&self) -> Option<&str> {
        Some(&self.description)
    }

    fn activity_label(&self) -> &str {
        "Calling built-in agent"
    }

    fn activity_title_fallback(&self, arguments: &Value) -> Option<String> {
        let prompt = arguments.get("prompt").and_then(Value::as_str)?.trim();
        (!prompt.is_empty()).then(|| format!("Agent: {prompt}"))
    }

    fn activity_result(
        &self,
        _arguments: &Value,
        result: &stravia_runtime_contract::hook::PlatformToolResult,
    ) -> Option<stravia_runtime_contract::protocol::ir::PlatformToolActivityResult> {
        use stravia_runtime_contract::protocol::ir::PlatformToolActivityResult;

        if result.is_error {
            let code = result
                .content
                .pointer("/error/code")
                .and_then(Value::as_str)
                .and_then(|value| crate::hook::activity::sanitize_progress_text(value, 64))
                .unwrap_or_else(|| "agent_failed".to_owned());
            Some(PlatformToolActivityResult::Summary { summary: code })
        } else {
            let summary = result
                .content
                .get("summary")
                .and_then(Value::as_str)
                .and_then(|value| crate::hook::activity::sanitize_progress_text(value, 120))?;
            Some(PlatformToolActivityResult::Summary { summary })
        }
    }

    fn parameters(&self) -> Value {
        agent_call_input_schema()
    }

    async fn execute(
        &self,
        arguments: Value,
        context: ToolExecutionContext,
    ) -> Result<stravia_runtime_contract::hook::PlatformToolOutput, PlatformToolError> {
        run_agent_call(
            &self.runner,
            self.definition_id.clone(),
            context.principal,
            context.cancellation,
            arguments,
        )
        .await
        .map(stravia_runtime_contract::hook::PlatformToolOutput::ok)
        .map_err(|error| PlatformToolError::new(error.message))
    }
}

pub(crate) struct AgentCallPublicTool {
    definition_id: AgentDefinitionId,
    name: String,
    description: String,
    runner: AgentRunner,
    gateway: Gateway,
}

impl AgentCallPublicTool {
    pub(crate) fn new(
        definition_id: AgentDefinitionId,
        slug: &str,
        description: String,
        runner: AgentRunner,
        gateway: Gateway,
    ) -> Self {
        Self {
            definition_id,
            name: format!("agent_{slug}"),
            description,
            runner,
            gateway,
        }
    }

    async fn resolve_project_id(&self, context: &ToolContext, principal: &Principal) -> String {
        let trimmed = context.project_id.trim();
        if !trimmed.is_empty() && trimmed != crate::db::models::DEFAULT_PROJECT_ID {
            return trimmed.to_owned();
        }
        self.gateway
            .effective_project_config()
            .resolve_project_id_for_principal(principal)
            .await
    }

    async fn effective_model_id(
        &self,
        project_id: &str,
        principal: Option<&Principal>,
    ) -> Option<String> {
        let def_id = self.definition_id.as_str();
        if def_id == stravia_media::MEDIA_DEFINITION_ID {
            return self
                .gateway
                .effective_project_config()
                .resolve_media_understanding_image(project_id)
                .await
                .ok()
                .filter(|cfg| cfg.enabled)
                .and_then(|cfg| cfg.model_id);
        }
        if def_id == stravia_media::AUDIO_DEFINITION_ID {
            return self
                .gateway
                .effective_project_config()
                .resolve_media_understanding_audio(project_id)
                .await
                .ok()
                .filter(|(cfg, _)| cfg.enabled)
                .and_then(|(cfg, _)| cfg.model_id);
        }
        if def_id == "web_search" {
            return self
                .gateway
                .effective_project_config()
                .resolve_web_search(project_id)
                .await
                .ok()
                .filter(|cfg| cfg.enabled)
                .and_then(|cfg| match cfg.backend {
                    Some(stravia_web_search::WebSearchBackendDraft::External { route_id }) => {
                        route_id
                    }
                    None => None,
                });
        }
        if let Some(principal) = principal {
            return self
                .runner
                .definition_model_for_principal(principal, &self.definition_id)
                .await;
        }
        self.runner.definition_model(&self.definition_id).await
    }

    fn is_capability_owned(&self) -> bool {
        let def_id = self.definition_id.as_str();
        def_id == stravia_media::MEDIA_DEFINITION_ID
            || def_id == stravia_media::AUDIO_DEFINITION_ID
            || def_id == "web_search"
    }
}
#[async_trait]
impl PublicTool for AgentCallPublicTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn supports_cli(&self) -> bool {
        // 仅从 AgentDefinitionRegistry::list_public 装配，不以名称前缀授予访问权。
        true
    }

    fn description(&self) -> Option<&str> {
        Some(&self.description)
    }

    fn input_schema(&self) -> Value {
        agent_call_input_schema()
    }

    async fn platform_capability_available(&self) -> bool {
        let Some(model_id) = self.runner.definition_model(&self.definition_id).await else {
            return false;
        };
        self.gateway
            .model_cache
            .read()
            .await
            .models
            .iter()
            .any(|model| model.id == model_id || model.model_id == model_id)
    }

    async fn platform_capability_available_for_project(&self, project_id: &str) -> bool {
        let Some(model_id) = self.effective_model_id(project_id, None).await else {
            return false;
        };
        self.gateway
            .model_cache
            .read()
            .await
            .models
            .iter()
            .any(|model| model.id == model_id || model.model_id == model_id)
    }

    async fn available(&self, context: &ToolContext) -> Result<bool, ToolError> {
        let principal = &context.execution_principal();
        if context.result_only {
            let Some(model_id) = self
                .runner
                .definition_model_for_principal(principal, &self.definition_id)
                .await
            else {
                return Ok(false);
            };
            return Ok(Security::new(self.gateway.storage.auth())
                .cli_result_models(&context.project_id)
                .await
                .is_ok_and(|models| models.allows(&model_id)));
        }
        if !crate::public_tools::bridge::principal_available(&self.gateway, principal).await? {
            return Ok(false);
        }
        let project_id = self.resolve_project_id(context, principal).await;
        let Some(model_id) = self.effective_model_id(&project_id, Some(principal)).await else {
            return Ok(false);
        };
        let model = self
            .gateway
            .model_cache
            .read()
            .await
            .models
            .iter()
            .find(|model| model.id == model_id || model.model_id == model_id)
            .cloned();
        let Some(model) = model else {
            return Ok(false);
        };
        let security = Security::new(self.gateway.storage.auth());
        if self.is_capability_owned() {
            Ok(security
                .authorize_principal_capability(principal)
                .await
                .is_ok())
        } else {
            Ok(security
                .authorize_principal_model(principal, &model)
                .await
                .is_ok())
        }
    }

    async fn call(&self, arguments: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        use stravia_runtime_contract::protocol::ir::{AiItem, AiRequest, MessageContent, Role};

        let principal = context.execution_principal();
        let principal_is_cli = principal.cli_identity().is_some();
        let cancellation = context
            .execution()
            .map(|(cancellation, _)| cancellation)
            .or_else(|| context.request_cancellation())
            .unwrap_or_default();
        // Standalone calls have no inference ingress of their own. Admit a
        // standalone Run so the Agent's model turns carry cost and billing
        // attribution; an inherited scope (Hook/Platform tool) is reused.
        let scope = crate::public_tools::bridge::StandaloneToolObservationScope::enter(
            &self.gateway,
            || crate::public_tools::bridge::StandaloneToolObservation {
                run_id: stravia_runtime_contract::identifier::new_type_id(
                    stravia_runtime_contract::identifier::prefix::RUN,
                ),
                principal: principal.clone(),
                tool_name: self.name.clone(),
                route_id: self.name.clone(),
                model_display_name: Some(self.definition_id.as_str().to_owned()),
                client_request: AiRequest::new(
                    self.definition_id.as_str(),
                    vec![AiItem {
                        role: Role::User,
                        content: MessageContent::Text(Arc::new(arguments.to_string())),
                        tool_calls: None,
                        tool_call_id: None,
                        meta: None,
                    }],
                ),
            },
        )
        .await;
        let result = scope
            .run(
                crate::rpm::runtime::scope_if_absent(
                    || context.tool_root(),
                    run_agent_call(
                        &self.runner,
                        self.definition_id.clone(),
                        principal,
                        cancellation,
                        arguments,
                    ),
                ),
                |result| {
                    if result.is_err() {
                        ("failed", Some("tool_execution_failed".into()))
                    } else {
                        ("completed", None)
                    }
                },
            )
            .await;
        match result {
            Ok(output) => Ok(ToolOutput::success(output)),
            Err(error) if principal_is_cli => match error.code.as_str() {
                "invalid_agent_input"
                | "artifact_limit"
                | "artifact_bytes_limit"
                | "artifact_mime_type_denied" => {
                    Err(ToolError::new("invalid_input", error.message))
                }
                "parent_turn_unavailable"
                | "parent_turn_definition_mismatch"
                | "artifact_unavailable" => {
                    // 不区分过期、不存在、异主体或不同定义，不公开存储错误。
                    Ok(ToolOutput::execution_error(serde_json::json!({
                        "error": {"code": "reference_unavailable", "message": "Agent reference unavailable"}
                    })))
                }
                "cancelled" => Err(ToolError::new("cancelled", error.message)),
                _ => Ok(ToolOutput::execution_error(serde_json::json!({
                    "error": {"code": "agent_call_failed", "message": "Agent execution failed"}
                }))),
            },
            Err(error) => Err(ToolError::new("agent_call_failed", error.message)),
        }
    }
}

async fn run_agent_call(
    runner: &AgentRunner,
    definition_id: AgentDefinitionId,
    principal: Principal,
    cancellation: CancellationToken,
    arguments: Value,
) -> Result<Value, super::AgentRunError> {
    let ParsedAgentCallInput {
        prompt,
        parent_turn_id,
        artifacts,
    } = parse_agent_call_input(arguments)?;
    let mut events = runner.run(AgentInput {
        principal,
        definition_id,
        parent_turn_id,
        prompt,
        artifacts,
        cancellation,
    });
    while let Some(event) = events.next().await {
        match event {
            AgentEvent::Completed(result) | AgentEvent::Partial(result) => {
                return Ok(serde_json::json!({
                    "path": result.turn_id.reference(),
                    "completion": result.completion,
                    "output": result.output,
                }));
            }
            AgentEvent::Failed { error } => return Err(error),
            _ => {}
        }
    }
    Err(super::AgentRunError::new(
        "agent_stream_incomplete",
        "Agent Run ended without a terminal event",
    ))
}

struct ParsedAgentCallInput {
    prompt: String,
    parent_turn_id: Option<AgentTurnId>,
    artifacts: Vec<super::ArtifactId>,
}

fn parse_agent_call_input(arguments: Value) -> Result<ParsedAgentCallInput, super::AgentRunError> {
    let object = arguments.as_object().ok_or_else(|| {
        super::AgentRunError::new("invalid_agent_input", "Agent input must be an object")
    })?;
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "prompt" | "previous_path" | "artifacts"))
    {
        return Err(super::AgentRunError::new(
            "invalid_agent_input",
            "Agent input contains an unsupported field",
        ));
    }

    let prompt = object
        .get("prompt")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            super::AgentRunError::new("invalid_agent_input", "prompt must be a non-empty string")
        })?;
    let previous_path = match object.get("previous_path") {
        None => None,
        Some(value) => Some(
            value
                .as_str()
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| {
                    super::AgentRunError::new(
                        "invalid_agent_input",
                        "previous_path must be a non-empty string",
                    )
                })?,
        ),
    };
    let artifact_values = object
        .get("artifacts")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            super::AgentRunError::new(
                "invalid_agent_input",
                "artifacts must be an array of artifact objects",
            )
        })?;
    if artifact_values.len() > MAX_AGENT_CALL_ARTIFACTS {
        return Err(super::AgentRunError::new(
            "invalid_agent_input",
            format!("artifacts must contain at most {MAX_AGENT_CALL_ARTIFACTS} items"),
        ));
    }

    let mut total_bytes = 0;
    validate_agent_call_string(
        &mut total_bytes,
        "prompt",
        prompt,
        MAX_AGENT_CALL_PROMPT_BYTES,
    )?;
    let parent_turn_id = if let Some(previous_path) = previous_path {
        validate_agent_call_string(
            &mut total_bytes,
            "previous_path",
            previous_path,
            MAX_AGENT_CALL_TURN_ID_BYTES,
        )?;
        Some(AgentTurnId::from_reference(previous_path).map_err(|_| {
            super::AgentRunError::new(
                "invalid_agent_input",
                "previous_path must be an exact Turn Reference",
            )
        })?)
    } else {
        None
    };

    let mut artifact_ids = Vec::with_capacity(artifact_values.len());
    for (index, artifact) in artifact_values.iter().enumerate() {
        let artifact = artifact.as_object().ok_or_else(|| {
            super::AgentRunError::new(
                "invalid_agent_input",
                format!("artifacts[{index}] must be an object"),
            )
        })?;
        if artifact.keys().any(|key| key.as_str() != "path") {
            return Err(super::AgentRunError::new(
                "invalid_agent_input",
                format!("artifacts[{index}] contains an unsupported field"),
            ));
        }
        let path = artifact
            .get("path")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                super::AgentRunError::new(
                    "invalid_agent_input",
                    format!("artifacts[{index}].path must be a non-empty string"),
                )
            })?;
        validate_agent_call_string(
            &mut total_bytes,
            &format!("artifacts[{index}].path"),
            path,
            MAX_AGENT_CALL_ARTIFACT_ID_BYTES,
        )?;
        if path.contains('?') || path.contains('#') {
            return Err(super::AgentRunError::new(
                "invalid_agent_input",
                format!("artifacts[{index}].path must be a plain Artifact Reference"),
            ));
        }
        artifact_ids.push(super::ArtifactId::from_reference(path).map_err(|_| {
            super::AgentRunError::new(
                "invalid_agent_input",
                format!("artifacts[{index}].path must be an exact Artifact Reference"),
            )
        })?);
    }

    Ok(ParsedAgentCallInput {
        prompt: prompt.to_owned(),
        parent_turn_id,
        artifacts: artifact_ids,
    })
}

fn validate_agent_call_string(
    total_bytes: &mut usize,
    field: &str,
    value: &str,
    max_bytes: usize,
) -> Result<(), super::AgentRunError> {
    if value.len() > max_bytes {
        return Err(super::AgentRunError::new(
            "invalid_agent_input",
            format!("{field} exceeds the {max_bytes}-byte limit"),
        ));
    }
    *total_bytes = total_bytes.checked_add(value.len()).ok_or_else(|| {
        super::AgentRunError::new("invalid_agent_input", "Agent input byte length overflow")
    })?;
    if *total_bytes > MAX_AGENT_CALL_INPUT_BYTES {
        return Err(super::AgentRunError::new(
            "invalid_agent_input",
            format!("Agent input strings exceed the {MAX_AGENT_CALL_INPUT_BYTES}-byte limit"),
        ));
    }
    Ok(())
}

fn agent_call_input_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "prompt": {
                "type": "string",
                "minLength": 1,
                "maxLength": MAX_AGENT_CALL_PROMPT_BYTES
            },
            "previous_path": {
                "type": "string",
                "pattern": "^stravia://turns/(([A-Z][a-z]{2,6}){7}|[a-z]{28})$",
                "maxLength": MAX_AGENT_CALL_TURN_ID_BYTES
            },
            "artifacts": {
                "type": "array",
                "maxItems": MAX_AGENT_CALL_ARTIFACTS,
                "items": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "pattern": "^stravia://artifacts/(([A-Z][a-z]{2,6}){7}|[a-z]{55})$",
                            "maxLength": MAX_AGENT_CALL_ARTIFACT_ID_BYTES
                        }
                    },
                    "required": ["path"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["prompt", "artifacts"],
        "additionalProperties": false
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(prompt: String, previous_path: Option<String>, artifacts: Vec<String>) -> Value {
        let mut value = serde_json::json!({
            "prompt": prompt,
            "artifacts": artifacts
                .into_iter()
                .map(|path| serde_json::json!({"path": path}))
                .collect::<Vec<_>>()
        });
        if let Some(previous_path) = previous_path {
            value["previous_path"] = Value::String(previous_path);
        }
        value
    }

    #[test]
    fn agent_call_schema_declares_input_limits() {
        let schema = agent_call_input_schema();
        let properties = &schema["properties"];
        assert_eq!(
            properties["prompt"]["maxLength"],
            MAX_AGENT_CALL_PROMPT_BYTES
        );
        assert_eq!(
            properties["previous_path"]["maxLength"],
            MAX_AGENT_CALL_TURN_ID_BYTES
        );
        assert_eq!(
            properties["artifacts"]["maxItems"],
            MAX_AGENT_CALL_ARTIFACTS
        );
        assert_eq!(
            properties["artifacts"]["items"]["properties"]["path"]["maxLength"],
            MAX_AGENT_CALL_ARTIFACT_ID_BYTES
        );
    }

    #[test]
    fn parse_accepts_exact_paths_and_rejects_legacy_identity_fields() {
        let artifact_id = "a".repeat(stravia_runtime_contract::identifier::DIGEST_ID_LEN);
        let turn_id = "b".repeat(stravia_runtime_contract::identifier::ID_LEN);
        let parsed = parse_agent_call_input(serde_json::json!({
            "prompt": "question",
            "previous_path": format!("stravia://turns/{turn_id}"),
            "artifacts": [{"path": format!("stravia://artifacts/{artifact_id}")}],
        }))
        .expect("exact resource paths");
        assert_eq!(parsed.parent_turn_id.unwrap().as_str(), turn_id);
        assert_eq!(parsed.artifacts[0].as_str(), artifact_id);

        for legacy in [
            serde_json::json!({"prompt":"q","previous_turn_id":turn_id,"artifacts":[]}),
            serde_json::json!({"prompt":"q","artifacts":[{"artifact_id":artifact_id}]}),
        ] {
            assert!(parse_agent_call_input(legacy).is_err());
        }
    }

    #[test]
    fn parse_rejects_oversized_prompt_before_materializing_agent_input() {
        let error = parse_agent_call_input(arguments(
            "x".repeat(MAX_AGENT_CALL_PROMPT_BYTES + 1),
            None,
            Vec::new(),
        ))
        .err()
        .expect("oversized prompt must be rejected");
        assert_eq!(error.code, "invalid_agent_input");
    }

    #[test]
    fn parse_rejects_oversized_previous_path() {
        let error = parse_agent_call_input(arguments(
            "question".into(),
            Some("t".repeat(MAX_AGENT_CALL_TURN_ID_BYTES + 1)),
            Vec::new(),
        ))
        .err()
        .expect("oversized previous turn ID must be rejected");
        assert_eq!(error.code, "invalid_agent_input");
    }

    #[test]
    fn parse_rejects_oversized_artifact_id() {
        let error = parse_agent_call_input(arguments(
            "question".into(),
            None,
            vec!["a".repeat(MAX_AGENT_CALL_ARTIFACT_ID_BYTES + 1)],
        ))
        .err()
        .expect("oversized artifact ID must be rejected");
        assert_eq!(error.code, "invalid_agent_input");
    }

    #[test]
    fn parse_rejects_excess_artifacts_before_materializing_agent_input() {
        let error = parse_agent_call_input(arguments(
            "question".into(),
            None,
            (0..=MAX_AGENT_CALL_ARTIFACTS)
                .map(|index| format!("artifact-{index}"))
                .collect(),
        ))
        .err()
        .expect("excess artifacts must be rejected");
        assert_eq!(error.code, "invalid_agent_input");
    }

    #[test]
    fn parse_rejects_prompt_and_ids_over_total_byte_limit() {
        let previous_path = format!(
            "stravia://turns/{}",
            "t".repeat(stravia_runtime_contract::identifier::ID_LEN)
        );
        let artifact_path = format!(
            "stravia://artifacts/{}",
            "a".repeat(stravia_runtime_contract::identifier::DIGEST_ID_LEN)
        );
        let error = parse_agent_call_input(arguments(
            "x".repeat(MAX_AGENT_CALL_INPUT_BYTES - previous_path.len()),
            Some(previous_path),
            vec![artifact_path],
        ))
        .err()
        .expect("input byte budget must be enforced");
        assert_eq!(error.code, "invalid_agent_input");
    }
}
