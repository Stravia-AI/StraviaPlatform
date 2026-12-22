mod agent_call;
mod hooks;
mod remote_mcp;

pub(crate) use agent_call::{AgentCallPlatformTool, AgentCallPublicTool};
pub(crate) use hooks::AgentDefinitionHook;
pub use remote_mcp::{RemoteMcpToolSource, discover_remote_mcp_tools};

use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use rmcp::ServiceExt;
use rmcp::model::CallToolRequestParams;

use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde_json::Value;

use super::{
    AgentDefinitionId, AgentDefinitionRegistry, AgentEvent, AgentInput, AgentRunError, AgentRunner,
    AgentTool, AgentToolContext, AgentToolError, AgentToolOutput, AgentTurnId, ArtifactId,
    VersionedToolId,
};
use crate::Gateway;
use crate::hook::tool::blocks_to_value;
use crate::proxy::security::Security;
use crate::public_tools::{PublicTool, ToolContext, ToolError, ToolOutput};
use stravia_runtime_contract::CancellationToken;
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::hook::ActionBatch;
use stravia_runtime_contract::hook::EventKind;
use stravia_runtime_contract::hook::Hook;
use stravia_runtime_contract::hook::HookAction;
use stravia_runtime_contract::hook::HookDescriptor;
use stravia_runtime_contract::hook::HookEvent;
use stravia_runtime_contract::hook::HookSession;
use stravia_runtime_contract::hook::PlatformTool;
use stravia_runtime_contract::hook::PlatformToolError;
use stravia_runtime_contract::hook::ResponsePatch;
use stravia_runtime_contract::hook::SessionContext;
use stravia_runtime_contract::hook::ToolExecutionContext;
use stravia_runtime_contract::hook::ToolId;
use stravia_runtime_contract::protocol::ir::ToolResultContentKind;

tokio::task_local! {
    // 仅在单次 Agent 工具执行期间绑定，避免并行调用共用 turn_id 或改变 AgentTool 的公开契约。
    pub(super) static MODEL_TOOL_CALL_ID: String;
}

pub struct PlatformToolAgentAdapter {
    tool: Arc<dyn PlatformTool>,
    id: VersionedToolId,
    description: String,
}

impl PlatformToolAgentAdapter {
    pub fn new(tool: Arc<dyn PlatformTool>, version: u32) -> Self {
        let description = tool
            .description()
            .unwrap_or(tool.external_name())
            .to_owned();
        Self {
            id: VersionedToolId {
                id: tool.external_name().to_owned(),
                version,
            },
            tool,
            description,
        }
    }

    pub(crate) fn with_id(tool: Arc<dyn PlatformTool>, id: VersionedToolId) -> Self {
        let description = tool
            .description()
            .unwrap_or(tool.external_name())
            .to_owned();
        Self {
            tool,
            id,
            description,
        }
    }
}

#[async_trait]
impl AgentTool for PlatformToolAgentAdapter {
    fn id(&self) -> VersionedToolId {
        self.id.clone()
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn input_schema(&self) -> Value {
        self.tool.parameters()
    }
    fn strict_schema(&self) -> bool {
        self.tool.strict_schema()
    }
    fn parallel_safe(&self) -> bool {
        self.tool.parallel_safe()
    }

    async fn execute(
        &self,
        context: AgentToolContext,
        input: Value,
    ) -> Result<AgentToolOutput, AgentToolError> {
        let output = self
            .tool
            .execute(
                input,
                ToolExecutionContext {
                    request_id: context.turn_id.to_string(),
                    run_id: context.turn_id.to_string(),
                    tool_call_id: MODEL_TOOL_CALL_ID.try_with(Clone::clone).ok(),
                    interaction_id: None,
                    principal: context.principal,
                    read_scope: stravia_runtime_contract::hook::ReadExposureScope::new(true, true),
                    generate_scope: stravia_runtime_contract::hook::GenerateExposureScope::FULL,
                    cancellation: context.cancellation,
                    progress: None,
                },
            )
            .await
            .map_err(|error| AgentToolError::new("platform_tool_failed", error.message))?;
        let (content, content_kind) = blocks_to_value(output.content)
            .map_err(|error| AgentToolError::new("platform_tool_failed", error.message))?;
        Ok(AgentToolOutput {
            content,
            content_kind,
            is_error: output.is_error,
        })
    }
}

/// 将宿主公开的叶工具绑定到指定 Agent 工具版本，不引入整个公开目录。
pub struct PublicToolAgentAdapter {
    tool: Arc<dyn PublicTool>,
    id: VersionedToolId,
    description: String,
}

impl PublicToolAgentAdapter {
    /// 使用工具注册名和给定的版本号；执行时重新核对调用主体是否可用。
    pub fn new(tool: Arc<dyn PublicTool>, version: u32) -> Self {
        Self {
            id: VersionedToolId {
                id: tool.name().to_owned(),
                version,
            },
            description: tool.description().unwrap_or(tool.name()).to_owned(),
            tool,
        }
    }
}

#[async_trait]
impl AgentTool for PublicToolAgentAdapter {
    fn id(&self) -> VersionedToolId {
        self.id.clone()
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn input_schema(&self) -> Value {
        self.tool.input_schema()
    }

    async fn execute(
        &self,
        context: AgentToolContext,
        input: Value,
    ) -> Result<AgentToolOutput, AgentToolError> {
        let mut tool_context = match context.principal.cli_identity() {
            Some((user, project)) => ToolContext::cli(user.to_owned(), project.to_owned())
                .for_call(context.cancellation.clone(), context.deadline),
            None => ToolContext::with_execution(
                context
                    .principal
                    .api_key_id()
                    .expect("non-CLI principal")
                    .to_owned(),
                context.cancellation.clone(),
                context.deadline,
            ),
        };
        tool_context.tool_call_id = MODEL_TOOL_CALL_ID.try_with(Clone::clone).ok();
        if !self
            .tool
            .available(&tool_context)
            .await
            .map_err(|error| AgentToolError::new(error.code, error.message))?
        {
            return Err(AgentToolError::new(
                "mcp_tool_unavailable",
                "Public Agent Tool is unavailable for this principal",
            ));
        }
        let output = self
            .tool
            .call(input, &tool_context)
            .await
            .map_err(|error| AgentToolError::new(error.code, error.message))?;
        Ok(AgentToolOutput {
            content: output.structured_content,
            content_kind: ToolResultContentKind::Json,
            is_error: output.is_error,
        })
    }
}
