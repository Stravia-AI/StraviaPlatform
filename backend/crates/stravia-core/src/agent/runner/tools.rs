use super::*;
use crate::agent::AgentToolOutput;
use stravia_runtime_contract::protocol::ir::{
    AiItemAudience, AiItemProvenance, ToolResultContentKind,
};
use stravia_vendor_sdk::tool_feedback::{Feedback, RESULT_META};

enum ToolAction {
    Feedback(Feedback),
    Registered {
        tool: Arc<dyn AgentTool>,
        arguments: Value,
    },
}

fn tool_authorization_error() -> AgentRunError {
    AgentRunError::new(
        "tool_authorization_failed",
        "Agent Tool authorization failed",
    )
}

fn tool_cancelled_error() -> AgentRunError {
    AgentRunError::new("cancelled", "Agent Tool cancelled")
}

pub(super) struct ToolExecutionRequest<'a> {
    pub(super) hooks: Option<Arc<tokio::sync::Mutex<InferenceRun>>>,
    pub(super) allowlist: &'a [VersionedToolId],
    pub(super) principal: &'a Principal,
    pub(super) definition_id: &'a AgentDefinitionId,
    pub(super) model_id: &'a str,
    pub(super) turn_id: &'a AgentTurnId,
    pub(super) cancellation: &'a CancellationToken,
    pub(super) deadline: Instant,
    pub(super) calls: Vec<ToolCall>,
    pub(super) feedback_alias: Option<&'a str>,
    pub(super) parallelism: Option<u32>,
    pub(super) ordinal_offset: u32,
    pub(super) events: &'a mpsc::Sender<AgentEvent>,
}

impl AgentRunner {
    pub(super) async fn execute_tools(
        &self,
        request: ToolExecutionRequest<'_>,
    ) -> Result<Vec<AiItem>, AgentRunError> {
        let ToolExecutionRequest {
            hooks,
            allowlist,
            principal,
            definition_id,
            model_id,
            turn_id,
            cancellation,
            deadline,
            calls,
            feedback_alias,
            parallelism,
            ordinal_offset,
            events,
        } = request;
        let authorizer = self.tool_authorizer.as_ref();
        let hooks = hooks.as_ref();
        let is_feedback = |call: &ToolCall| feedback_alias == Some(call.name.as_str());
        let all_parallel_safe = calls.iter().all(|call| {
            is_feedback(call)
                || self
                    .tools
                    .resolve_model_name(allowlist, &call.name)
                    .is_some_and(|(_, tool)| tool.parallel_safe())
        });
        let parallelism = if all_parallel_safe {
            parallelism
                .map(|value| value as usize)
                .unwrap_or_else(|| calls.len().max(1))
        } else {
            1
        };
        let executions = calls.into_iter().enumerate().map(|(index, call)| {
            let ordinal = ordinal_offset + index as u32 + 1;
            async move {
                let invalid_arguments = |error| {
                    AgentRunError::new(
                        "invalid_tool_arguments",
                        format!("invalid arguments for {}: {error}", call.name),
                    )
                };
                let (tool_id, action) = if is_feedback(&call) {
                    let feedback =
                        serde_json::from_str(&call.arguments).map_err(invalid_arguments)?;
                    (None, ToolAction::Feedback(feedback))
                } else {
                    let (tool_id, tool) = self
                        .tools
                        .resolve_model_name(allowlist, &call.name)
                        .ok_or_else(|| {
                            AgentRunError::new(
                                "tool_not_allowed",
                                format!("Model requested unavailable Tool {}", call.name),
                            )
                        })?;
                    send_event(
                        events,
                        AgentEvent::ToolStarted {
                            tool: tool_id.clone(),
                            ordinal,
                        },
                    )
                    .await?;
                    let arguments =
                        serde_json::from_str(&call.arguments).map_err(invalid_arguments)?;
                    (Some(tool_id), ToolAction::Registered { tool, arguments })
                };
                if cancellation.is_cancelled() {
                    return Err(tool_cancelled_error());
                }
                let result = tokio::select! {
                    _ = events.closed() => {
                        cancellation.cancel();
                        Ok(Err(crate::agent::AgentToolError::new(
                            "cancelled",
                            "Agent Run consumer disconnected",
                        )))
                    }
                    _ = cancellation.cancelled() => {
                        Ok(Err(crate::agent::AgentToolError::new(
                            "cancelled",
                            "Agent Tool cancelled",
                        )))
                    }
                    _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                        Ok(Err(crate::agent::AgentToolError::new(
                            "deadline_exceeded",
                            "Agent Tool deadline exceeded",
                        )))
                    }
                    result = async {
                        let (tool, arguments) = match action {
                            ToolAction::Feedback(feedback) => {
                                return Ok(Ok(AgentToolOutput::error(
                                    feedback.error_content(),
                                    ToolResultContentKind::Json,
                                )));
                            }
                            ToolAction::Registered { tool, arguments } => (tool, arguments),
                        };
                        if let Some(authorizer) = authorizer
                            && authorizer
                                .authorize(principal, definition_id, model_id)
                                .await
                                .is_err()
                        {
                            cancellation.cancel();
                            return Err(tool_authorization_error());
                        }
                        use tracing::Instrument as _;
                        let span = tracing::info_span!(target: "stravia::perf", "agent.tool.execute", status = tracing::field::Empty);
                        let execution = tool.execute(
                            AgentToolContext {
                                principal: principal.clone(),
                                turn_id: turn_id.clone(),
                                cancellation: cancellation.clone(),
                                deadline,
                            },
                            arguments,
                        );
                        let output = crate::agent::adapters::MODEL_TOOL_CALL_ID
                            .scope(call.id.to_string(), execution)
                            .instrument(span.clone())
                            .await;
                        let succeeded = matches!(&output, Ok(out) if !out.is_error);
                        span.record("status", if succeeded { "completed" } else { "error" });
                        Ok(output)
                    } => result,
                };
                let output = result?.unwrap_or_else(|error| {
                    AgentToolOutput::error(
                        serde_json::json!({"code": error.code, "message": error.message}),
                        ToolResultContentKind::Json,
                    )
                });
                let mut result = PlatformToolResult {
                    tool_id: ToolId::new(
                        tool_id.as_ref().map_or(call.name.as_str(), |id| id.id.as_str()),
                    ),
                    call_id: call.id.to_string(),
                    content_kind: output.content_kind,
                    content: output.content,
                    is_error: output.is_error,
                    metadata: serde_json::Map::new(),
                };
                if let Some(hooks) = hooks {
                    let mut hooks = hooks.lock().await;
                    match hooks.on_tool_result(&mut result).await.map_err(|error| {
                        AgentRunError::new("hook_policy_error", error.to_string())
                    })? {
                        HookControl::Continue => {}
                        HookControl::Reject(rejection) => {
                            return Err(AgentRunError::new(rejection.code, rejection.message));
                        }
                        HookControl::Respond(_) | HookControl::StreamAbort { .. } => {
                            return Err(AgentRunError::new(
                                "agent_tool_policy_violation",
                                "Hook cannot replace or abort an Agent Tool result",
                            ));
                        }
                    }
                }
                let mut item = AiItem {
                    role: Role::Tool,
                    content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
                        tool_use_id: call.id.clone(),
                        content: result.content,
                        content_kind: Some(result.content_kind),
                        is_error: Some(result.is_error),
                        cache_control: None,
                    }]),
                    tool_calls: None,
                    tool_call_id: Some(call.id),
                    meta: None,
                };
                if let Some(tool_id) = tool_id {
                    send_event(
                        events,
                        AgentEvent::ToolFinished {
                            tool: tool_id,
                            ordinal,
                            is_error: result.is_error,
                        },
                    )
                    .await?;
                } else {
                    // Mark only the result; a shared assistant item may contain real calls too.
                    item.set_graph_metadata(
                        None,
                        None,
                        AiItemProvenance::Platform,
                        AiItemAudience::Internal,
                    );
                    item.meta
                        .as_mut()
                        .expect("graph metadata was just set")
                        .insert_extension(RESULT_META, Value::Bool(true))
                        .expect("tool feedback key is not reserved");
                }
                Ok::<_, AgentRunError>((ordinal, item))
            }
        });
        let outcomes = stream::iter(executions)
            .buffer_unordered(parallelism.max(1))
            .collect::<Vec<_>>()
            .await;
        let mut results = Vec::with_capacity(outcomes.len());
        let mut first_error = None;
        for outcome in outcomes {
            match outcome {
                Ok(result) => results.push(result),
                Err(error) if error.code == "tool_authorization_failed" => return Err(error),
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        results.sort_by_key(|(ordinal, _)| *ordinal);
        Ok(results.into_iter().map(|(_, message)| message).collect())
    }
}

pub(super) async fn send_event(
    events: &mpsc::Sender<AgentEvent>,
    event: AgentEvent,
) -> Result<(), AgentRunError> {
    events
        .send(event)
        .await
        .map_err(|_| AgentRunError::new("cancelled", "Agent Run consumer disconnected"))
}
