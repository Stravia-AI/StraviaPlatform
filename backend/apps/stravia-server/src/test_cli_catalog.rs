//! 仅 test-harness：由测试进程原子替换本地目录，不安装额外管理端点。
use std::{path::PathBuf, sync::Arc};

use serde::Deserialize;
use serde_json::{Value, json};
use stravia_core::{
    Gateway, GatewayExtension, GatewayExtensions,
    public_tools::{
        BuiltinToolCatalogProvider, ResolvedTool, ToolAccessError, ToolCatalogProvider,
        ToolContext, ToolError, ToolOutput, ToolSubject,
    },
};

/// 仅用于隔离 E2E：按需注册热更新工具目录与实际计量的公开 Agent。
pub struct Host {
    pub catalog: Option<PathBuf>,
    pub accounting: bool,
}

#[async_trait::async_trait]
impl GatewayExtension for Host {
    async fn install(&self, _: &Gateway, extensions: &mut GatewayExtensions) -> anyhow::Result<()> {
        if let Some(path) = &self.catalog {
            extensions.tool_catalog_provider = Some(Arc::new(Catalog(path.clone())));
        }
        if self.accounting {
            extensions
                .agent_definitions
                .push(stravia_core_test_support::accounting_agent());
        }
        Ok(())
    }
}

struct Catalog(PathBuf);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Counter {
    name: String,
    parameter: String,
    project_id: String,
    user_id: String,
    scope: Option<String>,
    barrier_port: Option<u16>,
    mcp_port: Option<u16>,
}

impl Catalog {
    async fn visible(&self, context: &ToolContext, scope: &str) -> Result<Vec<Counter>, ToolError> {
        let ToolSubject::Cli { user_id } = &context.subject else {
            return Ok(Vec::new());
        };
        let unavailable = || ToolError::new("configuration_unavailable", "Invalid test catalog");
        let bytes = tokio::fs::read(&self.0).await.map_err(|_| unavailable())?;
        let mut entries: Vec<Counter> =
            serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
        entries.retain(|entry| {
            entry.project_id == context.project_id
                && &entry.user_id == user_id
                && entry.scope.as_deref().unwrap_or("unified") == scope
                && self.exposes_cli_extension(&entry.name)
        });
        Ok(entries)
    }
}

#[async_trait::async_trait]
impl ToolCatalogProvider for Catalog {
    fn exposes_cli_extension(&self, name: &str) -> bool {
        name.starts_with("extension.")
    }

    async fn authorize_scope(
        &self,
        gateway: &Gateway,
        context: &ToolContext,
        scope: &str,
    ) -> Result<(), ToolAccessError> {
        if scope == "unified" || !matches!(context.subject, ToolSubject::Cli { .. }) {
            return BuiltinToolCatalogProvider
                .authorize_scope(gateway, context, scope)
                .await;
        }
        if self
            .visible(context, scope)
            .await
            .map_err(|e| ToolAccessError::Internal(e.message))?
            .is_empty()
        {
            return Err(ToolAccessError::NotFound("Unknown scope".into()));
        }
        Ok(())
    }

    async fn list_visible_tools(
        &self,
        gateway: &Gateway,
        context: &ToolContext,
        scope: &str,
    ) -> Result<Vec<ResolvedTool>, ToolError> {
        let mut tools = if scope == "unified" {
            BuiltinToolCatalogProvider
                .list_visible_tools(gateway, context, scope)
                .await?
        } else {
            Vec::new()
        };
        for entry in self.visible(context, scope).await? {
            tools.push(ResolvedTool {
                timeout_hint_secs: None,
                exposed_name: entry.name,
                description: None,
                input_schema: json!({
                    "type": "object", "properties": { (entry.parameter.as_str()): {"type": "string"} },
                    "required": [entry.parameter], "additionalProperties": false,
                }),
                output_schema: None,
            });
        }
        Ok(tools)
    }

    async fn call_visible_tool(
        &self,
        gateway: &Gateway,
        name: &str,
        arguments: Value,
        context: &ToolContext,
        scope: &str,
    ) -> Result<ToolOutput, ToolError> {
        if scope == "unified" && !self.exposes_cli_extension(name) {
            return BuiltinToolCatalogProvider
                .call_visible_tool(gateway, name, arguments, context, scope)
                .await;
        }
        let entry = self
            .visible(context, scope)
            .await?
            .into_iter()
            .find(|tool| tool.name == name)
            .ok_or_else(|| ToolError::new("tool_not_found", "Unknown tool"))?;
        let text = arguments
            .as_object()
            .filter(|args| args.len() == 1)
            .and_then(|args| args.get(&entry.parameter))
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::new("invalid_input", "Expected one string argument"))?;
        if let Some(port) = entry.mcp_port {
            use stravia_core::agent::{
                AgentToolContext, RemoteMcpToolSource, discover_remote_mcp_tools,
            };
            use stravia_runtime_contract::agent::AgentTurnId;

            // 地址只来自隔离宿主的测试配置，不接受调用者指定 URL。
            let tools = discover_remote_mcp_tools(RemoteMcpToolSource {
                namespace: "extension".into(),
                endpoint: format!("http://127.0.0.1:{port}/mcp"),
                bearer_token: None,
                version: 1,
            })
            .await
            .map_err(|error| ToolError::new("mcp_discovery_failed", error.message))?;
            let remote = tools
                .iter()
                .find(|tool| tool.id().id == name)
                .ok_or_else(|| ToolError::new("tool_not_found", "Unknown remote tool"))?;
            let output = remote
                .execute(
                    AgentToolContext {
                        principal: context.execution_principal(),
                        turn_id: AgentTurnId::agent(),
                        cancellation: context.request_cancellation().unwrap_or_default(),
                        deadline: std::time::Instant::now() + std::time::Duration::from_secs(10),
                    },
                    arguments,
                )
                .await
                .map_err(|error| ToolError::new("mcp_call_failed", error.message))?;
            return Ok(if output.is_error {
                ToolOutput::execution_error(output.content)
            } else {
                ToolOutput::success(output.content)
            });
        }
        if let Some(port) = entry.barrier_port {
            use tokio::io::AsyncReadExt;
            let unavailable = |_| ToolError::new("test_barrier_failed", "Catalog barrier failed");
            let mut stream = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))
                .await
                .map_err(unavailable)?;
            stream.read_u8().await.map_err(unavailable)?;
        }
        let count = text.chars().count();
        Ok(ToolOutput::success_with_content(
            json!({"characters": count}),
            vec![json!({"type":"text", "text":format!("{count} characters")})],
        ))
    }
}
