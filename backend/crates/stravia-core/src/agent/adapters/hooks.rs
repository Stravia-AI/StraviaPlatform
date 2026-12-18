use super::*;

pub(crate) struct AgentDefinitionHook {
    definitions: AgentDefinitionRegistry,
}

impl AgentDefinitionHook {
    pub(crate) fn new(definitions: AgentDefinitionRegistry) -> Self {
        Self { definitions }
    }
}

impl Hook for AgentDefinitionHook {
    fn descriptor(&self) -> HookDescriptor {
        HookDescriptor {
            id: stravia_runtime_contract::hook::HookId::new("agent-definitions"),
            event_kinds: vec![
                EventKind::Request,
                EventKind::ToolResult,
                EventKind::ClientOutput,
            ],
            requires_full_context: false,
            max_buffered_bytes: 0,
            max_delayed_events: 0,
        }
    }

    fn create_session(&self, context: &SessionContext) -> Box<dyn HookSession> {
        Box::new(AgentDefinitionHookSession {
            definitions: self.definitions.clone(),
            tools_fixed: context.tools_fixed,
            expose_turn_ids: context.ingress
                == stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24,
            turn_ids: Vec::new(),
        })
    }
}

struct AgentDefinitionHookSession {
    definitions: AgentDefinitionRegistry,
    tools_fixed: bool,
    expose_turn_ids: bool,
    turn_ids: Vec<String>,
}

#[async_trait]
impl HookSession for AgentDefinitionHookSession {
    async fn handle(&mut self, event: HookEvent<'_>) -> Result<ActionBatch, String> {
        match event {
            // Agent 子轮次的工具集由 Definition 固定，不再注入公开 Agent（包括自身）。
            HookEvent::Request { .. } if !self.tools_fixed => {
                let actions = self
                    .definitions
                    .list_public()
                    .await
                    .into_iter()
                    .filter(|record| record.config.enabled && record.config.model_id.is_some())
                    .map(|record| {
                        HookAction::ExposeTool(ToolId::new(format!(
                            "agent-definition:{}",
                            record.spec.id.as_str()
                        )))
                    })
                    .collect();
                Ok(ActionBatch { actions })
            }
            HookEvent::ToolResult { result, .. }
                if self.expose_turn_ids
                    && result.tool_id.as_str().starts_with("agent-definition:") =>
            {
                if let Some(turn_id) = result
                    .content
                    .get("path")
                    .and_then(Value::as_str)
                    .and_then(|path| AgentTurnId::from_reference(path).ok())
                {
                    self.turn_ids.push(turn_id.as_str().to_owned());
                }
                Ok(ActionBatch::default())
            }
            HookEvent::ClientOutput { response, .. } if !self.turn_ids.is_empty() => {
                let mut response = response.clone();
                response
                    .items
                    .extend(self.turn_ids.drain(..).map(|turn_id| {
                        let path = AgentTurnId::new(&turn_id).reference();
                        stravia_runtime_contract::protocol::ir::AiItem::unknown(serde_json::json!({
                            "id": turn_id,
                            "type": "stravia:agent_result",
                            "status": "completed",
                            "path": path,
                        }))
                    }));
                Ok(ActionBatch::one(HookAction::PatchResponse(
                    ResponsePatch::ReplaceCanonical(Box::new(response)),
                )))
            }
            _ => Ok(ActionBatch::default()),
        }
    }
}
